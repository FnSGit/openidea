//! MyBatis Navigator for OpenIDEA: a mapper interface (`com.acme.UserMapper`)
//! and the XML with `<mapper namespace="com.acme.UserMapper">` point at each
//! other: gutter arrows and Go to Definition on the namespace, methods and
//! statement ids, plus `resultMap` / `extends` / `<include refid>` targets,
//! completion of statement ids, `<sql>` ids and `#{parameters}`.
//!
//! A repository that names its statement in the method body
//! (`daoSupport.update(Entity.class.getName().concat(".updateByPkNo"), …)`)
//! is read too: the method and the calls on it jump to the XML holding the
//! statement, and the XML jumps back to the method.
//!
//! The XML may also live in a dependency jar: the host indexes the XML of the
//! jars the project resolved, and the plugin reads the entries it needs from
//! them, so a mapper of a library navigates like one of the project.

use openidea_plugin::providers::{CompletionItem, CompletionKind, Document, LineMarker, Providers};
use openidea_plugin::text::{offset, position};
use openidea_plugin::{
    Error, Invocation, Location, LogLevel, Plugin, Position, Project, Range, TextQuery, host, register_plugin,
};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub mod java_repository;
mod kotlin;

/// How long a namespace without an XML file is not looked up again.
const INDEX_TTL: Duration = Duration::from_secs(30);
/// How long an empty marker answer of one document version is reused: a
/// dependency jar index loads in the background, so the next ask may answer.
#[cfg(test)]
const EMPTY_TTL: Duration = Duration::ZERO;
#[cfg(not(test))]
const EMPTY_TTL: Duration = Duration::from_secs(3);
/// Lookups kept per project before the expired ones are dropped.
const MAX_INDEXED: usize = 1024;
/// Other mappers one file's references are looked up in (each is a search).
const MAX_OTHER_MAPPERS: usize = 32;
/// Files declaring one namespace that are tried (normally one).
const MAX_MAPPERS: u32 = 64;
/// Files of one simple name that are read (the right package is picked).
const MAX_TYPES: u32 = 16;
/// Matches one statement search may return: the host counts occurrences,
/// not files, so the limit is generous.
const MAX_STATEMENT_MATCHES: u32 = 512;
/// Matches the classpath index may return: the host counts occurrences,
/// not files, so the limit is generous.
const MAX_CLASSPATH_MATCHES: u32 = 512;
/// The entries of one jar that are read.
const MAX_CLASSPATH_ENTRIES: u32 = 10_000;
/// The entries of a jar that are mapper XMLs.
const ENTRY_GLOB: &str = "**/*.xml";
/// The parsed XMLs kept at once (the least used one is dropped).
const MAX_PARSED_XML: usize = 64;
/// The documents whose line markers are kept (the least asked one is
/// dropped).
const MAX_MARKER_DOCS: usize = 8;
/// How long a parsed XML is kept before the file is read again: the
/// statements of one mapper are looked up in a row, and a host round trip
/// for each of them is what an editor call's deadline cannot afford.
const PARSED_XML_TTL: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(2) };
const STATEMENTS: [&str; 4] = ["select", "insert", "update", "delete"];

/// The line markers of a document: the version they were computed for and
/// the markers themselves.
struct Markers {
    /// How often they were asked for (the least asked one is dropped).
    uses: u64,
    /// The document version they were computed for.
    version: u64,
    /// When they were computed: an empty answer of a class of a jar may be
    /// about an index that is still loading, so it does not live long.
    at: Instant,
    /// The markers.
    markers: Vec<LineMarker>,
}

/// The parsed XML of a file: the parse and when it was read.
struct ParsedXml {
    /// How often it was used (the least used one is dropped).
    uses: u64,
    /// The parsed XML.
    xml: MapperXml,
    /// When it was read: the parse is kept for [`PARSED_XML_TTL`].
    at: Instant,
}
/// A named thing and where its name is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub name: String,
    pub range: Range,
}

/// A mapper XML file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MapperXml {
    /// `<mapper namespace="…">` (the value's range).
    pub namespace: Option<Named>,
    /// `<select|insert|update|delete id="…">` (the id value's range).
    pub statements: Vec<Named>,
    /// `<resultMap id="…">` (the id value's range).
    pub result_maps: Vec<Named>,
    /// `<sql id="…">` (the id value's range).
    pub sql_fragments: Vec<Named>,
    /// `resultMap="…"` values (on statements, associations, collections…).
    pub result_map_refs: Vec<Named>,
    /// `extends="…"` values on `<resultMap>`.
    pub extends_refs: Vec<Named>,
    /// `<include refid="…">` values.
    pub include_refs: Vec<Named>,
}

/// A method parameter: its effective name (`@Param("…")` wins) and where that
/// name is written (the `@Param("…")` string, or the parameter itself).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    pub range: Range,
}

/// `#{…}` / `${…}` inside one method's `@Select`/`@Insert`/`@Update`/`@Delete`
/// SQL strings: `method` indexes `MapperInterface::methods`, `strings` covers the
/// SQL string literals, each `Named` in `params` covers one whole `#{…}` /
/// `${…}` match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationSql {
    pub method: usize,
    pub strings: Vec<Range>,
    pub params: Vec<Named>,
}

/// `@ResultMap("…")` on one method: `method` indexes `MapperInterface::methods`,
/// `name` covers the id string (quotes excluded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultMapRef {
    pub method: usize,
    pub name: Named,
}

/// A mapper interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MapperInterface {
    /// Fully qualified name.
    pub name: Option<String>,
    /// The interface's own name (for `<mapper namespace>` targets).
    pub decl: Option<Named>,
    pub methods: Vec<(Named, Vec<Param>)>,
    pub annotation_sql: Vec<AnnotationSql>,
    pub result_refs: Vec<ResultMapRef>,
    /// `@Results(id = "…")` definitions: method index and the id string.
    pub result_ids: Vec<(usize, Named)>,
}

/// Positions of many byte offsets in one text, asked in about increasing
/// order: each one scans only from the offset asked before it, so a file with
/// many names costs about one pass, not one pass per name.
struct Positions<'a> {
    text: &'a str,
    at: usize,
    pos: Position,
}

fn utf16_len(s: &str) -> u32 {
    s.chars().map(|c| c.len_utf16() as u32).sum()
}

impl<'a> Positions<'a> {
    fn new(text: &'a str) -> Self {
        Positions { text, at: 0, pos: Position::new(0, 0) }
    }

    fn of(&mut self, at: usize) -> Position {
        let at = at.min(self.text.len());
        if at >= self.at {
            for c in self.text[self.at..at].chars() {
                if c == '\n' {
                    self.pos = Position::new(self.pos.line + 1, 0);
                } else {
                    self.pos.character += c.len_utf16() as u32;
                }
            }
        } else {
            let back = &self.text[at..self.at];
            match back.matches('\n').count() as u32 {
                0 => self.pos.character -= utf16_len(back),
                lines => {
                    let line_start = self.text[..at].rfind('\n').map_or(0, |i| i + 1);
                    self.pos = Position::new(self.pos.line - lines, utf16_len(&self.text[line_start..at]));
                }
            }
        }
        self.at = at;
        self.pos
    }

    fn range(&mut self, start: usize, end: usize) -> Range {
        Range::new(self.of(start), self.of(end))
    }
}

/// Where a completion that replaces `typed` (just before `at`, on its line) starts.
fn replace_start(at: Position, typed: &str) -> Option<Position> {
    if typed.contains('\n') {
        return None;
    }
    Some(Position::new(at.line, at.character.checked_sub(utf16_len(typed))?))
}

pub fn parse_xml(text: &str) -> MapperXml {
    let mut out = MapperXml::default();
    let mut positions = Positions::new(text);
    let mut at = 0;
    while let Some(i) = text[at..].find('<') {
        let start = at + i + 1;
        at = start;
        let name: String = text[start..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        // `<` cannot appear inside an attribute value, so a tag without its
        // `>` ends at the next `<`: no tag is searched past the next one.
        let tag_end = text[start..].find(['<', '>']).map_or(text.len(), |i| start + i);
        let tag = &text[start..tag_end];
        let mut named = |attr_name: &str| -> Option<Named> {
            let i = tag.find(&format!("{attr_name}=\""))? + attr_name.len() + 2;
            let j = tag[i..].find('"')? + i;
            Some(Named { name: tag[i..j].to_owned(), range: positions.range(start + i, start + j) })
        };
        if name == "mapper" {
            out.namespace = named("namespace");
        } else if STATEMENTS.contains(&name.as_str()) {
            if let Some(id) = named("id") {
                out.statements.push(id);
            }
            if let Some(r) = named("resultMap") {
                out.result_map_refs.push(r);
            }
        } else if name == "resultMap" {
            if let Some(id) = named("id") {
                out.result_maps.push(id);
            }
            if let Some(r) = named("extends") {
                out.extends_refs.push(r);
            }
            if let Some(r) = named("resultMap") {
                // `<association resultMap="…">` and friends nest inside resultMaps.
                out.result_map_refs.push(r);
            }
        } else if name == "association" || name == "collection" || name == "case" {
            if let Some(r) = named("resultMap") {
                out.result_map_refs.push(r);
            }
        } else if name == "sql" {
            if let Some(id) = named("id") {
                out.sql_fragments.push(id);
            }
        } else if name == "include"
            && let Some(r) = named("refid")
        {
            out.include_refs.push(r);
        }
    }
    out
}

fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The index just past the string or char literal opening at `bytes[i]`.
fn skip_string(bytes: &[u8], mut i: usize) -> usize {
    let quote = bytes[i];
    i += 1;
    while i < bytes.len() {
        match bytes[i] {
            // Java string/char literals cannot span lines; an unterminated
            // quote ends at the newline so one broken line cannot swallow
            // the rest of the file (e.g. `@ResultMap("` while typing).
            b'\n' | b'\r' => return i,
            b'\\' => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    // A `\` as the last byte steps past the end.
    i.min(bytes.len())
}

/// The index just past the `//…` or `/*…*/` comment opening at `bytes[i]`.
fn skip_comment(bytes: &[u8], mut i: usize) -> usize {
    if bytes.get(i + 1) == Some(&b'/') {
        bytes[i + 2..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |n| i + 2 + n)
    } else {
        i += 2;
        while i + 1 < bytes.len() && (bytes[i] != b'*' || bytes[i + 1] != b'/') {
            i += 1;
        }
        (i + 2).min(bytes.len())
    }
}

/// A method declaration in a fragment of an interface's body: the name's byte
/// range and its parameter list's `(` and `)` (offsets in the fragment).
#[derive(Debug, PartialEq, Eq)]
struct Declaration {
    name: (usize, usize),
    parens: (usize, usize),
}

/// The method declaration in `stmt`, skipping comments, strings and annotations
/// on the way: an annotation's arguments nest parentheses and may hold strings
/// and comments, so the name is the identifier before the first `(` left over —
/// `@Select("…") User find(…)` names `find`, not `Select`. Anything past that
/// `(` (where `@Param(…)` lives) only matters for its matching `)`, so it never
/// confuses the scan.
fn scan_declaration(stmt: &str) -> Option<Declaration> {
    let bytes = stmt.as_bytes();
    let mut i = 0;
    let mut nested = 0usize; // paren depth inside an annotation's arguments
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if matches!(bytes.get(i + 1), Some(b'/' | b'*')) => i = skip_comment(bytes, i),
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'@' if nested == 0 => {
                // The annotation's qualified name, then (optionally) its arguments.
                i += 1;
                while i < bytes.len() && (ident(bytes[i] as char) || bytes[i] == b'.') {
                    i += 1;
                }
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes.get(j) == Some(&b'(') {
                    nested = 1;
                    i = j + 1;
                }
            }
            b'(' if nested > 0 => {
                nested += 1;
                i += 1;
            }
            b')' if nested > 0 => {
                nested -= 1;
                i += 1;
            }
            b'(' => {
                let before = stmt[..i].trim_end();
                let start = before.char_indices().rev().find(|&(_, c)| !ident(c)).map_or(0, |(p, c)| p + c.len_utf8());
                if start == before.len() {
                    return None;
                }
                // The matching `)`, minding strings and nested parens.
                let (mut close, mut depth) = (i + 1, 1usize);
                while close < bytes.len() {
                    match bytes[close] {
                        b'"' | b'\'' => close = skip_string(bytes, close),
                        b'/' if matches!(bytes.get(close + 1), Some(b'/' | b'*')) => close = skip_comment(bytes, close),
                        b'(' => {
                            depth += 1;
                            close += 1;
                        }
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(Declaration { name: (start, before.len()), parens: (i, close) });
                            }
                            close += 1;
                        }
                        _ => close += 1,
                    }
                }
                return None; // an unterminated parameter list is no declaration
            }
            _ => i += 1,
        }
    }
    None
}

/// The trailing identifier in `part` (byte offsets in `part`), or `None`.
/// Char-based so a multibyte identifier never splits a code point.
fn last_ident(part: &str) -> Option<(String, usize, usize)> {
    let chars: Vec<(usize, char)> = part.char_indices().collect();
    let mut end = chars.len();
    while end > 0 && !ident(chars[end - 1].1) {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let mut start = end;
    while start > 0 && ident(chars[start - 1].1) {
        start -= 1;
    }
    let (s, _) = chars[start];
    let (e, c) = chars[end - 1];
    Some((part[s..e + c.len_utf8()].to_owned(), s, e + c.len_utf8()))
}

/// The parameter names in a declaration's parameter list, with byte offsets in
/// `list`: `@Param("…")` wins (its string, quotes excluded), otherwise the
/// parameter's last identifier. Split at commas outside nested parens, braces,
/// brackets and strings, so `@Size(min = 1, max = 5) String n` stays one
/// parameter and a `@Param("a,b")` keeps its whole name.
fn params_of(list: &str) -> Vec<(String, usize, usize)> {
    let bytes = list.as_bytes();
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'/' if matches!(bytes.get(i + 1), Some(b'/' | b'*')) => i = skip_comment(bytes, i),
            b'(' | b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => {
                parts.push((start, i));
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    parts.push((start, list.len()));
    parts
        .into_iter()
        .filter_map(|(s, e)| {
            let p = &list[s..e];
            // `@Param("id") long id` → the @Param name wins.
            if let Some(q) = p.find("@Param(\"") {
                let name_start = q + 8;
                let name: String = p[name_start..].chars().take_while(|&c| c != '"').collect();
                if !name.is_empty() {
                    return Some((name.clone(), s + name_start, s + name_start + name.len()));
                }
                return None;
            }
            last_ident(p).map(|(name, ps, pe)| (name, s + ps, s + pe))
        })
        .collect()
}

/// `(name, match start, match end)` of each `#{…}` / `${…}` in SQL text
/// (offsets in `sql`); the name stops at `,`, `}` or whitespace, so
/// `#{id, jdbcType=INTEGER}` names `id`. The match covers the closing `}`
/// when present.
fn sql_params(sql: &str) -> Vec<(String, usize, usize)> {
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if (bytes[i] == b'#' || bytes[i] == b'$') && bytes[i + 1] == b'{' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j] != b'}' && bytes[j] != b',' && !bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j > i + 2 {
                let end = if bytes.get(j) == Some(&b'}') { j + 1 } else { j };
                out.push((sql[i + 2..j].to_owned(), i, end));
            }
            i = j.max(i + 2);
        } else {
            i += 1;
        }
    }
    out
}

const SQL_ANNOTATIONS: [&str; 4] = ["Select", "Insert", "Update", "Delete"];

/// A string literal's value with its byte offsets (quotes excluded).
type LitSpan = (String, usize, usize);

/// Each `@Name(…)` in `head`: the simple annotation name and its arguments'
/// byte range (offsets in `head`), minding nesting, strings and comments.
/// Annotations nested inside another annotation's arguments are only reported
/// when the outer one has no argument list scanned here.
fn annotations_of(head: &str) -> Vec<(String, usize, usize)> {
    let bytes = head.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'/' if matches!(bytes.get(i + 1), Some(b'/' | b'*')) => i = skip_comment(bytes, i),
            b'@' => {
                let mut j = i + 1;
                while j < bytes.len() && (ident(bytes[j] as char) || bytes[j] == b'.') {
                    j += 1;
                }
                while !head.is_char_boundary(j) {
                    j -= 1;
                }
                let simple = head[i + 1..j].rsplit('.').next().unwrap_or("").to_owned();
                let mut k = j;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if bytes.get(k) == Some(&b'(') {
                    // The annotation's arguments, minding nesting and strings.
                    let (mut close, mut depth) = (k + 1, 1usize);
                    while close < bytes.len() {
                        match bytes[close] {
                            b'"' | b'\'' => close = skip_string(bytes, close),
                            b'/' if matches!(bytes.get(close + 1), Some(b'/' | b'*')) => {
                                close = skip_comment(bytes, close)
                            }
                            b'(' | b'{' | b'[' => {
                                depth += 1;
                                close += 1;
                            }
                            b')' | b'}' | b']' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                                close += 1;
                            }
                            _ => close += 1,
                        }
                    }
                    if depth == 0 {
                        out.push((simple, k + 1, close));
                    }
                    i = close + 1;
                } else {
                    i = j;
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// The string literals in annotation `args`: `(value, value start, value end)`
/// with offsets in `args` (quotes excluded). Unterminated strings are skipped.
fn string_literals(args: &str) -> Vec<(String, usize, usize)> {
    let bytes = args.as_bytes();
    let mut out = Vec::new();
    let mut s = 0;
    while s < bytes.len() {
        if bytes[s] == b'"' {
            let e = skip_string(bytes, s);
            // Without the quotes; skip_string stops just past `"`.
            if e > s + 1 && bytes[e - 1] == b'"' {
                out.push((args[s + 1..e - 1].to_owned(), s + 1, e - 1));
                s = e;
            } else {
                s += 1; // unterminated: not a string
            }
        } else {
            s += 1;
        }
    }
    out
}

/// The value of `key = "…"`: the first string-valued `key` at nesting depth 0
/// in annotation `args`, with offsets in `args`. Strings are skipped while
/// looking, so `property="id"` never matches `key = "id"`.
fn annotation_string_arg(args: &str, key: &str) -> Option<(String, usize, usize)> {
    let bytes = args.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_string(bytes, i),
            b'/' if matches!(bytes.get(i + 1), Some(b'/' | b'*')) => i = skip_comment(bytes, i),
            b'(' | b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 && args.is_char_boundary(i) && args[i..].chars().next().is_some_and(ident) => {
                let j = args[i..].char_indices().find(|&(_, c)| !ident(c)).map_or(args.len(), |(n, _)| i + n);
                if &args[i..j] == key {
                    let mut k = j;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if bytes.get(k) == Some(&b'=') {
                        k += 1;
                        while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if bytes.get(k) == Some(&b'"') {
                            let e = skip_string(bytes, k);
                            if e > k + 1 && bytes[e - 1] == b'"' {
                                return Some((args[k + 1..e - 1].to_owned(), k + 1, e - 1));
                            }
                        }
                        i = k;
                        continue;
                    }
                }
                i = j;
            }
            _ => i += 1,
        }
    }
    None
}

/// The `#{…}` / `${…}` matches in one method's `@Select`/`@Insert`/`@Update`/
/// `@Delete` SQL string literals: `(string start, string end, params)` with
/// offsets in `head` (the declaration's annotations and signature). Array
/// values (`@Select({…})`) and nested annotations in other arguments are
/// skipped over, never read as SQL.
fn annotation_sql_of(head: &str) -> Vec<(usize, usize, Vec<LitSpan>)> {
    let mut out = Vec::new();
    for (simple, a, b) in annotations_of(head) {
        if !SQL_ANNOTATIONS.contains(&simple.as_str()) {
            continue;
        }
        let args = &head[a..b];
        for (value, cs, ce) in string_literals(args) {
            let params = sql_params(&value).into_iter().map(|(n, ps, pe)| (n, a + cs + ps, a + cs + pe)).collect();
            out.push((a + cs, a + ce, params));
        }
    }
    out
}

/// `@ResultMap("…")` references and `@Results(id = "…")` definitions in one
/// method's head: `(id, id start, id end)` with offsets in `head` (quotes
/// excluded). Every `@ResultMap` string counts, so `@ResultMap({"a", "b"})`
/// yields both.
fn result_map_of(head: &str) -> (Vec<LitSpan>, Vec<LitSpan>) {
    let mut refs = Vec::new();
    let mut defs = Vec::new();
    for (simple, a, b) in annotations_of(head) {
        let args = &head[a..b];
        if simple == "ResultMap" {
            refs.extend(string_literals(args).into_iter().map(|(v, s, e)| (v, a + s, a + e)));
        } else if simple == "Results"
            && let Some((v, s, e)) = annotation_string_arg(args, "id")
        {
            defs.push((v, a + s, a + e));
        }
    }
    (refs, defs)
}

/// The interface's name and methods (with their parameter names).
pub fn parse_java(text: &str) -> MapperInterface {
    let package =
        text.lines().find_map(|l| l.trim().strip_prefix("package ").map(|p| p.trim_end_matches(';').trim().to_owned()));
    let Some(i) = text.find("interface ") else { return MapperInterface::default() };
    let rest = &text[i + 10..];
    let indent = rest.len() - rest.trim_start().len();
    let simple: String = rest[indent..].chars().take_while(|c| ident(*c)).collect();
    let name = Some(match package {
        Some(p) => format!("{p}.{simple}"),
        None => simple.clone(),
    });
    let mut positions = Positions::new(text);
    let decl =
        Some(Named { name: simple.clone(), range: positions.range(i + 10 + indent, i + 10 + indent + simple.len()) });
    let body_start = text[i..].find('{').map_or(text.len(), |b| i + b + 1);
    let mut methods = Vec::new();
    let mut annotation_sql = Vec::new();
    let mut result_refs = Vec::new();
    let mut result_ids = Vec::new();
    let mut depth = 0;
    let mut paren = 0usize;
    let mut stmt_start = body_start;
    // Strings and comments may hold `{`, `}`, `(`, `)` or `;` (notably the
    // `#{…}` braces in annotation SQL), so skip them: braces inside
    // parentheses (annotation arguments) are not structural, and only
    // structural braces and semicolons split statements.
    let body = &text[body_start..];
    let body_bytes = body.as_bytes();
    let mut i = 0;
    while i < body.len() {
        let k = body_start + i;
        match body_bytes[i] {
            b'"' | b'\'' => i = skip_string(body_bytes, i),
            b'/' if matches!(body_bytes.get(i + 1), Some(b'/' | b'*')) => i = skip_comment(body_bytes, i),
            b'(' => {
                paren += 1;
                i += 1;
            }
            b')' => {
                paren = paren.saturating_sub(1);
                i += 1;
            }
            b'{' if paren == 0 => {
                depth += 1;
                i += 1;
            }
            b'}' if depth == 0 && paren == 0 => break,
            b'}' if paren == 0 => {
                depth -= 1;
                stmt_start = k + 1;
                i += 1;
            }
            // At interface level `;` always ends the statement: field and
            // method declarations cannot hold one inside parentheses, so an
            // unbalanced `(` from a broken line (e.g. `@ResultMap("` while
            // typing) resyncs here instead of swallowing the rest of the file.
            b';' if depth == 0 => {
                let stmt = &text[stmt_start..k];
                if let Some(decl) = scan_declaration(stmt)
                    && !stmt[..decl.parens.0].contains(" default ")
                {
                    let (s, e) = (stmt_start + decl.name.0, stmt_start + decl.name.1);
                    let list_base = stmt_start + decl.parens.0 + 1;
                    let method_name =
                        Named { name: stmt[decl.name.0..decl.name.1].to_owned(), range: positions.range(s, e) };
                    let params = params_of(&stmt[decl.parens.0 + 1..decl.parens.1])
                        .into_iter()
                        .map(|(name, ps, pe)| Param { name, range: positions.range(list_base + ps, list_base + pe) })
                        .collect();
                    let method = methods.len();
                    methods.push((method_name, params));
                    let mut strings = Vec::new();
                    let mut sql_params = Vec::new();
                    for (ss, se, ps) in annotation_sql_of(&stmt[..decl.parens.0]) {
                        strings.push(positions.range(stmt_start + ss, stmt_start + se));
                        sql_params.extend(ps.into_iter().map(|(n, ms, me)| Named {
                            name: n,
                            range: positions.range(stmt_start + ms, stmt_start + me),
                        }));
                    }
                    if !strings.is_empty() {
                        annotation_sql.push(AnnotationSql { method, strings, params: sql_params });
                    }
                    let (refs, defs) = result_map_of(&stmt[..decl.parens.0]);
                    result_refs.extend(refs.into_iter().map(|(v, rs, re)| ResultMapRef {
                        method,
                        name: Named { name: v, range: positions.range(stmt_start + rs, stmt_start + re) },
                    }));
                    result_ids.extend(defs.into_iter().map(|(v, ds, de)| {
                        (method, Named { name: v, range: positions.range(stmt_start + ds, stmt_start + de) })
                    }));
                }
                stmt_start = k + 1;
                paren = 0;
                i += 1;
            }
            _ => i += 1,
        }
    }
    MapperInterface { name, decl, methods, annotation_sql, result_refs, result_ids }
}

/// The pattern that matches `text` literally.
fn escape_pattern(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if r"\.+*?()|[]{}^$#&-~".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// `namespace="com.acme.UserMapper"` in an XML file, either quote.
fn namespace_query(namespace: &str) -> TextQuery {
    TextQuery {
        pattern: format!(r#"namespace\s*=\s*["']{}["']"#, escape_pattern(namespace)),
        regex: true,
        case_sensitive: true,
        include: vec!["**/*.xml".into()],
        ..Default::default()
    }
}

fn project_of(path: &str) -> Option<Project> {
    host::projects()
        .ok()?
        .into_iter()
        .filter(|p| p.root().is_ok_and(|r| is_under(path, &r)))
        .max_by_key(|p| p.root().map(|r| r.len()).unwrap_or(0))
}

/// Whether `path` is `root` or inside it (`/proj-x/a` is not inside `/proj`).
fn is_under(path: &str, root: &str) -> bool {
    path.strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || root.ends_with(['/', '\\']) || rest.starts_with(['/', '\\']))
}

/// The document path of an entry of a jar: the artifact and the entry's
/// path (`/m2/mapper.jar!/mapper/UserMapper.xml`).
fn jar_entry(path: &str) -> Option<(&str, &str)> {
    let (artifact, entry) = path.split_once("!/")?;
    (!artifact.is_empty() && !entry.is_empty()).then_some((artifact, entry))
}

/// Whether `namespace` names a standard mapper interface: its type is
/// named `…Mapper`. A repository or an entity namespace is not one: its
/// class is not the target of the statements it holds.
fn is_mapper_namespace(namespace: &str) -> bool {
    namespace.rsplit('.').next().and_then(|simple| simple.strip_suffix("Mapper")).is_some_and(|rest| !rest.is_empty())
}

/// The XML of one entry of a jar: the entry is read by its own path, so a
/// jar is not read entry by entry.
fn read_jar_entry(project: &Project, artifact: &str, entry: &str) -> Option<MapperXml> {
    // An entry path with a wildcard of its own is read with the XML glob.
    let glob = if entry.contains(['*', '?', '[', ']', '{', '}']) { ENTRY_GLOB } else { entry };
    let artifacts = [artifact.to_owned()];
    let entries = project.artifact_entries(&artifacts, glob, MAX_CLASSPATH_ENTRIES).ok()?;
    let entry = entries.into_iter().find(|e| e.entry_path == entry)?;
    Some(parse_xml(entry.text.as_deref()?))
}

/// The mapper class of `namespace` in the open projects' dependency jars:
/// `jar!/com/acme/UserMapper.class`.
///
/// The namespace is the mapper interface's name, so its class path is the
/// namespace's path. A repository or an entity namespace has no mapper
/// class: the statements it holds are not its methods.
fn class_targets(namespace: &str) -> Vec<Location> {
    // A Java name only: anything else would be read as a glob.
    if namespace.is_empty() || !namespace.chars().all(|c| ident(c) || c == '.') {
        return Vec::new();
    }
    if !is_mapper_namespace(namespace) {
        return Vec::new();
    }
    let glob = format!("**/{}.class", namespace.replace('.', "/"));
    let mut out = Vec::new();
    for project in host::projects().unwrap_or_default() {
        let Ok(artifacts) = project.dependency_artifacts() else { continue };
        let paths: Vec<String> = artifacts.into_iter().map(|a| a.path).collect();
        if paths.is_empty() {
            continue;
        }
        let Ok(entries) = project.artifact_entries(&paths, &glob, MAX_CLASSPATH_ENTRIES) else { continue };
        for entry in entries {
            out.push(Location {
                path: format!("{}!/{}", entry.artifact_path, entry.entry_path),
                range: Range::new(Position::new(0, 0), Position::new(0, 0)),
            });
        }
    }
    out
}

/// The repository methods naming a statement: the method's name and where it
/// is declared.
type RepoMethods = Vec<(String, Location)>;

type FileIndex = BTreeMap<String, BTreeMap<String, (Instant, Option<String>)>>;

#[derive(Default)]
pub struct Navigator {
    /// project root → namespace → (when it was looked up, the XML mapping it, if any).
    xml_index: FileIndex,
    kotlin_index: FileIndex,
    /// Other mappers looked up for the file being linked (see [`MAX_OTHER_MAPPERS`]).
    other_mappers: BTreeSet<String>,
    /// project root → namespace → the project's XML files the namespace
    /// search finds (the ones that may hold the namespace).
    xml_candidates: BTreeMap<String, BTreeMap<String, (Instant, Vec<String>)>>,
    /// project root → namespace → the project's XML files the file names
    /// find (the ones that may hold the namespace).
    mapper_paths: BTreeMap<String, BTreeMap<String, (Instant, Vec<String>)>>,
    /// project root → class → the XML mappers whose namespace is that class
    /// (the entity-style mappers a mapper interface does not name).
    entity_xmls: BTreeMap<(String, String), (Instant, Vec<(String, Range)>)>,
    /// project root → statement key → the repository methods naming it.
    repo_methods: BTreeMap<String, BTreeMap<String, (Instant, RepoMethods)>>,
    /// The parsed XML of a file, by its path, for one provider call: the use
    /// counter says which one to drop when too many are kept, and the next
    /// call clears them because the editor buffer, not the disk, is the text.
    parsed_xml: BTreeMap<String, ParsedXml>,
    /// The line markers of the documents, by their path: the editor asks for
    /// them again and again, and computing them resolves every statement of
    /// the file.
    line_markers: BTreeMap<String, Markers>,
    /// The use counter of the parsed XMLs and the line markers.
    uses: u64,
    /// How often the plugin looked for a file and read one (the tests watch
    /// them: a mapper's statements must not look again and again).
    #[cfg(test)]
    host_calls: HostCalls,
}

/// How often the plugin looked for a file, read one and resolved a
/// statement.
#[cfg(test)]
#[derive(Default)]
struct HostCalls {
    finds: usize,
    reads: usize,
    /// The statements the plugin resolved.
    statements: usize,
}

impl Navigator {
    /// The XML files of the project that may map `namespace`: the ones named
    /// like the mapper (`UserMapper.xml`, `UserMapper_ext.xml`) or, when they
    /// name nothing, like the type (`IspSignBusiInfo.xml`).
    ///
    /// The names are the fast path: the project's file index answers them
    /// without reading the project's files, so a mapper XML is found without
    /// the project-wide search — that search reads every XML file of the
    /// project and outlasts an editor call's deadline in a large one. The
    /// names are a guess, so the caller reads the files and passes over the
    /// ones that do not map the namespace.
    ///
    /// The answer is kept for [`INDEX_TTL`]: the statements of one mapper
    /// share it, so a file with a hundred of them asks the index once.
    fn named_mapper_paths(&mut self, project: &Project, namespace: &str) -> Vec<String> {
        let Ok(root) = project.root() else { return Vec::new() };
        if let Some((at, paths)) = self.mapper_paths.get(&root).and_then(|m| m.get(namespace))
            && at.elapsed() < INDEX_TTL
        {
            return paths.clone();
        }
        let simple = namespace.rsplit('.').next().unwrap_or(namespace);
        // A Java name only: anything else would be read as a glob.
        let mut paths: Vec<String> = Vec::new();
        if !simple.is_empty() && simple.chars().all(ident) {
            #[cfg(test)]
            {
                self.host_calls.finds += 1;
            }
            // The canonical name first, then the mapper's name, then the
            // broader ones: a variant that sorts earlier (`UserMapper-old.xml`)
            // must not win over `UserMapper.xml`.
            for glob in [
                format!("**/{simple}.xml"),
                format!("**/{simple}Mapper.xml"),
                format!("**/{simple}Mapper*.xml"),
                format!("**/{simple}*.xml"),
            ] {
                for path in project.find_files(&glob, MAX_MAPPERS).unwrap_or_default() {
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
            }
        }
        let index = self.mapper_paths.entry(root).or_default();
        if index.len() >= MAX_INDEXED {
            index.retain(|_, (at, _)| at.elapsed() < INDEX_TTL);
        }
        index.insert(namespace.to_owned(), (Instant::now(), paths.clone()));
        paths
    }

    /// The XML of `path`, parsed: the file is read once and its parse kept
    /// for [`PARSED_XML_TTL`], so the statements of one mapper do not read
    /// and parse the same file again and again.
    ///
    /// Only the read tells what the file holds: the editor's buffer is
    /// served instead of the disk, and an unsaved edit leaves the disk's
    /// stamp unchanged. So a parse is kept only as long as it was read, and
    /// the cache lives for one provider call (the providers clear it).
    fn read_mapper(&mut self, project: &Project, path: &str) -> Option<MapperXml> {
        // The parse is still good: the file is not even read again.
        if let Some((at, xml)) = self.parsed_xml.get(path).map(|entry| (entry.at, entry.xml.clone()))
            && at.elapsed() < PARSED_XML_TTL
        {
            self.touch(path);
            return Some(xml);
        }
        // The keep is over: the file is read again.
        #[cfg(test)]
        {
            self.host_calls.reads += 1;
        }
        let text = project.read_file(path).ok()?;
        let xml = parse_xml(&text);
        self.uses += 1;
        let use_id = self.uses;
        self.parsed_xml.insert(path.to_owned(), ParsedXml { uses: use_id, xml: xml.clone(), at: Instant::now() });
        if self.parsed_xml.len() > MAX_PARSED_XML {
            let oldest = self.parsed_xml.iter().min_by_key(|(_, entry)| entry.uses).map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                self.parsed_xml.remove(&oldest);
            }
        }
        Some(xml)
    }

    /// Counts one more use of the parsed XML of `path`, so the least used
    /// one is the one dropped when too many are kept.
    fn touch(&mut self, path: &str) {
        self.uses += 1;
        let use_id = self.uses;
        if let Some(entry) = self.parsed_xml.get_mut(path) {
            entry.uses = use_id;
        }
    }
    /// The XML mapping `namespace`: the cached path while it still maps it
    /// (reading it tells), else the XML named like the interface
    /// (`UserMapper.xml`, which the project index answers), else a search for
    /// its `namespace="…"`. The search reads the project's XML files and can
    /// outlast an editor call's deadline in a large project, so it is the last
    /// resort, and only a miss is looked up again after [`INDEX_TTL`].
    fn xml_for(&mut self, project: &Project, namespace: &str) -> Option<(String, MapperXml)> {
        let root = project.root().ok()?;
        match self.xml_index.get(&root).and_then(|m| m.get(namespace)) {
            Some((_, Some(path))) => {
                let path = path.clone();
                if let Some(xml) = self.read_mapper(project, &path)
                    && xml.namespace.as_ref().is_some_and(|n| n.name == namespace)
                {
                    return Some((path, xml));
                }
            }
            Some((at, None)) if at.elapsed() < INDEX_TTL => return None,
            _ => {}
        }
        // The XML named like the mapper: the project's file index answers it.
        let mut hit = None;
        for path in self.named_mapper_paths(project, namespace) {
            let Some(xml) = self.read_mapper(project, &path) else { continue };
            if xml.namespace.as_ref().is_some_and(|n| n.name == namespace) {
                hit = Some((path, xml));
                break;
            }
        }
        if hit.is_none() {
            let found = project.search_text(&namespace_query(namespace), MAX_MAPPERS).ok()?;
            let mut paths: Vec<&str> = found.matches.iter().map(|m| m.location.path.as_str()).collect();
            paths.dedup();
            for path in paths {
                let path = path.to_owned();
                let Some(xml) = self.read_mapper(project, &path) else { continue };
                if xml.namespace.as_ref().is_some_and(|n| n.name == namespace) {
                    hit = Some((path, xml));
                    break;
                }
            }
        }
        let index = self.xml_index.entry(root).or_default();
        if index.len() >= MAX_INDEXED {
            index.retain(|_, (at, _)| at.elapsed() < INDEX_TTL);
        }
        index.insert(namespace.to_owned(), (Instant::now(), hit.as_ref().map(|(path, _)| path.clone())));
        hit
    }

    /// The XML mappers whose namespace is the class `fqn`: the entity-style
    /// mapper a mapper interface does not name. A class outside the project
    /// (a dependency jar) is answered by the open projects, whose XML may
    /// name it.
    fn entity_xml_links(&mut self, doc: &Document, at: Option<Position>) -> Vec<(Named, Location, String)> {
        if doc.language != "java" || doc.text.contains("interface ") {
            return Vec::new();
        }
        let class = java_repository::parse_class(&doc.text);
        // A repository class has methods and names statements; an entity is
        // the data class whose namespace the XML maps.
        if !class.methods.is_empty() {
            return Vec::new();
        }
        let (Some(fqn), Some(decl)) = (class.name, class.decl) else { return Vec::new() };
        if !wanted(&decl, at) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for project in Self::entity_projects(&doc.path) {
            let Ok(root) = project.root() else { continue };
            let key = (root, fqn.clone());
            let xmls = match self.entity_xmls.get(&key) {
                Some((looked, xmls)) if looked.elapsed() < INDEX_TTL => xmls.clone(),
                _ => {
                    let xmls = Self::namespace_xmls(&project, &fqn);
                    // An empty answer may come from an index that is still
                    // loading: only a hit is kept.
                    if !xmls.is_empty() {
                        if self.entity_xmls.len() >= MAX_INDEXED {
                            self.entity_xmls.retain(|_, (looked, _)| looked.elapsed() < INDEX_TTL);
                        }
                        self.entity_xmls.insert(key, (Instant::now(), xmls.clone()));
                    }
                    xmls
                }
            };
            for (path, range) in xmls {
                let file = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_owned();
                out.push((decl.clone(), Location { path, range }, file));
            }
        }
        out
    }

    /// The project an open document is in; a class of a jar belongs to every
    /// open project, whose XML may name it.
    fn entity_projects(path: &str) -> Vec<Project> {
        project_of(path).map_or_else(|| host::projects().unwrap_or_default(), |project| vec![project])
    }

    /// The project's XML files whose `<mapper>` names `namespace`, with the
    /// namespace's range in each.
    ///
    /// The mapper of an entity is named after it (`T07LablInfoMapper_ext.xml`),
    /// so the file index answers by name: a text search here would read every
    /// XML of every open project, and the first answer for a class of a
    /// dependency jar — outside all of them — outlasts an editor call.
    fn namespace_xmls(project: &Project, namespace: &str) -> Vec<(String, Range)> {
        let simple = namespace.rsplit('.').next().unwrap_or(namespace);
        if simple.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<(String, Range)> = Vec::new();
        if let Ok(paths) = project.find_files(&format!("**/*{simple}*.xml"), MAX_MAPPERS) {
            for path in paths {
                if out.iter().any(|(seen, _)| *seen == path) {
                    continue;
                }
                let Ok(text) = project.read_file(&path) else { continue };
                let Some(ns) = parse_xml(&text).namespace else { continue };
                if ns.name == namespace {
                    out.push((path, ns.range));
                }
            }
        }
        // A class of a dependency jar is mapped by an XML in that jar: the
        // host's index of the jars' text answers, where the file system holds
        // no such file. The pattern is the escaped name, so a match is the
        // namespace itself; its range is where the target lands.
        // namespace itself; its range is where the target lands. An XML of
        // the project itself already answers, and the index is not asked
        // then: its first query in a session loads the jar index.
        if !out.is_empty() {
            return out;
        }
        if let Ok(found) = project.search_classpath_text(&namespace_query(namespace), MAX_MAPPERS) {
            for m in found.matches {
                let path = m.location.path;
                if out.iter().any(|(seen, _)| *seen == path) {
                    continue;
                }
                out.push((path, m.location.range));
            }
        }
        out
    }

    /// Resolve the declaration by its package and name. A Kotlin interface can
    /// live outside a package-named directory or in a differently named file.
    fn interface_for(&mut self, project: &Project, namespace: &str) -> Option<(String, MapperInterface)> {
        if namespace.is_empty() || !namespace.chars().all(|c| ident(c) || c == '.') {
            return None;
        }
        let rel = format!("**/{}.java", namespace.replace('.', "/"));
        let java = project.find_files(&rel, 1).ok().and_then(|paths| paths.into_iter().next());
        if let Some(path) = java
            && let Ok(text) = project.read_file(&path)
        {
            let mapper = parse_java(&text);
            if mapper.name.as_deref() == Some(namespace) {
                return Some((path, mapper));
            }
        }
        let read = |path: &str| {
            kotlin::parse(&project.read_file(path).ok()?)
                .into_iter()
                .find(|mapper| mapper.name.as_deref() == Some(namespace))
        };
        let simple = namespace.rsplit('.').next()?;
        let paths = project.find_files(&format!("**/{simple}.kt"), MAX_MAPPERS).unwrap_or_default();
        let resolve = |path: String| {
            let mapper = read(&path)?;
            Some((path, mapper))
        };
        if let Some(found) = paths.into_iter().find_map(resolve) {
            return Some(found);
        }
        let root = project.root().ok()?;
        match self.kotlin_index.get(&root).and_then(|m| m.get(namespace)) {
            Some((_, Some(path))) => {
                if let Some(mapper) = read(path) {
                    return Some((path.clone(), mapper));
                }
            }
            Some((at, None)) if at.elapsed() < INDEX_TTL => return None,
            _ => {}
        }
        if project.find_files("**/*.kt", 1).ok()?.is_empty() {
            return None;
        }
        let name = simple.replace('$', "\\$");
        let query = TextQuery {
            pattern: format!(r"\binterface\s+`?{name}`?\b"),
            regex: true,
            case_sensitive: true,
            include: vec!["**/*.kt".into()],
            ..Default::default()
        };
        let search = project.search_text(&query, MAX_MAPPERS).ok()?;
        let paths: BTreeSet<_> = search.matches.into_iter().map(|m| m.location.path).collect();
        let hit = paths.into_iter().find_map(resolve);
        let index = self.kotlin_index.entry(root).or_default();
        if index.len() >= MAX_INDEXED {
            index.retain(|_, (at, _)| at.elapsed() < INDEX_TTL);
        }
        index.insert(namespace.to_owned(), (Instant::now(), hit.as_ref().map(|(path, _)| path.clone())));
        hit
    }

    /// The project's XML files that hold the statement `id` of `namespace`:
    /// the file's path, its XML and the statement's range.
    ///
    /// The file named like the namespace's type is the fast path, and it is
    /// used when it holds the statement. Otherwise the namespace search
    /// finds the project's XML files and the ones holding the statement are
    /// the answer: a stub of the same namespace that misses the id is
    /// passed over.
    ///
    /// A project that does not hold the statement at all asks the host's
    /// classpath index: a dependency jar may hold it.
    fn xml_for_statement(&mut self, project: &Project, namespace: &str, id: &str) -> Vec<(String, MapperXml, Range)> {
        #[cfg(test)]
        {
            self.host_calls.statements += 1;
        }
        // The XML named like the mapper: the project's file index answers it,
        // so the statement is found without the project-wide search.
        let mut files: Vec<(String, MapperXml)> = Vec::new();
        for path in self.named_mapper_paths(project, namespace) {
            let Some(xml) = self.read_mapper(project, &path) else { continue };
            if xml.namespace.as_ref().is_some_and(|n| n.name == namespace) {
                files.push((path, xml));
            }
        }
        let holds = |files: &[(String, MapperXml)]| {
            files.iter().any(|(_, xml)| {
                xml.namespace.as_ref().is_some_and(|n| n.name == namespace)
                    && xml.statements.iter().any(|s| s.name == id)
            })
        };
        if !holds(&files) {
            for path in self.namespace_files(project, namespace) {
                if files.iter().any(|(p, _)| p == &path) {
                    continue;
                }
                let Some(xml) = self.read_mapper(project, &path) else { continue };
                files.push((path, xml));
            }
        }
        let mut out: Vec<(String, MapperXml, Range)> = files
            .into_iter()
            .filter(|(_, xml)| xml.namespace.as_ref().is_some_and(|n| n.name == namespace))
            .filter_map(|(path, xml)| {
                let statement = xml.statements.iter().find(|s| s.name == id)?;
                let range = statement.range;
                Some((path, xml, range))
            })
            .collect();
        if out.is_empty() {
            // The project's XML does not hold the statement: a dependency jar
            // may.
            out = Self::classpath_xml_for_statement(project, namespace, id);
        }
        out
    }

    /// The mapper XMLs of the project's dependency jars that hold the
    /// namespace: the entry's path and its XML.
    ///
    /// The host's index of the jars' XML text finds the entries that name the
    /// namespace; each of them is read and parsed, and the ones that map the
    /// namespace are the answer.
    fn classpath_mappers(project: &Project, namespace: &str) -> Vec<(String, MapperXml)> {
        let query = TextQuery {
            pattern: format!(r#"namespace\s*=\s*["']{}["']"#, escape_pattern(namespace)),
            regex: true,
            case_sensitive: true,
            ..Default::default()
        };
        let Ok(found) = project.search_classpath_text(&query, MAX_CLASSPATH_MATCHES) else { return Vec::new() };
        if found.limit_hit {
            // The host's cap cut the answer short: what was found is returned,
            // but the classpath is not searched completely.
            host::log(LogLevel::Warn, &format!("the classpath of {namespace} is not searched completely"));
        }
        // The entries the search found, by the jar they are in.
        let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for m in found.matches {
            let Some((artifact, entry)) = m.location.path.split_once("!/") else { continue };
            wanted.entry(artifact.to_owned()).or_default().insert(entry.to_owned());
        }
        let mut out = Vec::new();
        for (artifact, entries) in wanted {
            for entry in entries {
                let Some(xml) = read_jar_entry(project, &artifact, &entry) else { continue };
                if !xml.namespace.as_ref().is_some_and(|n| n.name == namespace) {
                    continue;
                }
                out.push((format!("{artifact}!/{entry}"), xml));
            }
        }
        out
    }

    /// The mapper XMLs of the project's dependency jars that hold the
    /// statement `id` of `namespace`: the entry's path, its XML and the
    /// statement's range.
    fn classpath_xml_for_statement(project: &Project, namespace: &str, id: &str) -> Vec<(String, MapperXml, Range)> {
        Self::classpath_mappers(project, namespace)
            .into_iter()
            .filter_map(|(path, xml)| {
                let statement = xml.statements.iter().find(|s| s.name == id)?;
                let range = statement.range;
                Some((path, xml, range))
            })
            .collect()
    }

    /// The project's XML files the namespace search finds. The search reads
    /// the project's XML files and can outlast an editor call's deadline in a
    /// large project, so its answer is kept for [`INDEX_TTL`].
    fn namespace_files(&mut self, project: &Project, namespace: &str) -> Vec<String> {
        let Ok(root) = project.root() else { return Vec::new() };
        if let Some((at, paths)) = self.xml_candidates.get(&root).and_then(|m| m.get(namespace))
            && at.elapsed() < INDEX_TTL
        {
            return paths.clone();
        }
        let mut paths: Vec<String> = Vec::new();
        let mut complete = true;
        if let Ok(found) = project.search_text(&namespace_query(namespace), MAX_MAPPERS) {
            // The search counts occurrences, not files: a search that was cut
            // short may have missed a file holding the namespace.
            complete = !found.limit_hit;
            for path in found.matches.iter().map(|m| m.location.path.as_str()) {
                if !paths.iter().any(|p| p == path) {
                    paths.push(path.to_owned());
                }
            }
        }
        if complete {
            let index = self.xml_candidates.entry(root).or_default();
            if index.len() >= MAX_INDEXED {
                index.retain(|_, (at, _)| at.elapsed() < INDEX_TTL);
            }
            index.insert(namespace.to_owned(), (Instant::now(), paths.clone()));
        }
        paths
    }

    /// The source of the class named `class` in the project, when it is
    /// there.
    ///
    /// The class is picked by its fully qualified name: the files of the
    /// simple name are read and the one declaring that class is the answer,
    /// so two classes of the same name in different packages do not mix.
    fn type_source(project: &Project, class: &str) -> Option<String> {
        let simple = class.rsplit('.').next().unwrap_or(class);
        // A Java name only: anything else would be read as a glob.
        if simple.is_empty() || !simple.chars().all(ident) {
            return None;
        }
        for path in project.find_files(&format!("**/{simple}.java"), MAX_TYPES).unwrap_or_default() {
            let Ok(text) = project.read_file(&path) else { continue };
            if java_repository::parse_class(&text).name.as_deref() == Some(class) {
                return Some(text);
            }
        }
        None
    }

    /// The links of a repository class and of the calls on one: the
    /// statements its methods name and the XML files that hold them.
    ///
    /// `at` limits the answer to the names at that position: a provider
    /// that answers one name does not resolve the others.
    fn repository_links(&mut self, doc: &Document, at: Option<Position>) -> Vec<(Named, Location, String)> {
        let Some(project) = project_of(&doc.path) else { return Vec::new() };
        let mut out: Vec<(Named, Location, String)> = Vec::new();
        // The class's own methods: the statements they name.
        let class = java_repository::parse_class(&doc.text);
        for method in &class.methods {
            if !wanted(&method.name, at) {
                continue;
            }
            for statement in &method.statements {
                self.push_statement(&project, &method.name, statement, &mut out);
            }
        }
        // The calls on a repository of this project: the statement is the
        // one the called method names. A receiver's type, its source and the
        // statements it names are looked up once each.
        let mut types: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut sources: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut named: BTreeMap<(String, String), Vec<java_repository::StatementRef>> = BTreeMap::new();
        for call in java_repository::calls(&doc.text) {
            if !wanted(&call.method, at) {
                continue;
            }
            let class = types
                .entry(call.receiver.clone())
                .or_insert_with(|| java_repository::resolve_receiver_class(&doc.text, &call.receiver))
                .clone();
            let Some(class) = class else { continue };
            let source = sources.entry(class.clone()).or_insert_with(|| Self::type_source(&project, &class)).clone();
            let Some(source) = source else { continue };
            let statements = named
                .entry((class, call.method.name.clone()))
                .or_insert_with(|| java_repository::statement_refs(&source, &call.method.name));
            for statement in statements.iter() {
                self.push_statement(&project, &call.method, statement, &mut out);
            }
        }
        out
    }

    /// The link from a name in the Java source to the XML holding the
    /// statement.
    fn push_statement(
        &mut self,
        project: &Project,
        name: &Named,
        statement: &java_repository::StatementRef,
        out: &mut Vec<(Named, Location, String)>,
    ) {
        for (path, _, range) in self.xml_for_statement(project, &statement.namespace, &statement.id) {
            let file = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_owned();
            out.push((name.clone(), Location { path, range }, format!("{file}: {}", statement.id)));
        }
    }

    /// The repository methods in the project that name the statements of
    /// `namespace` with the ids in `ids`: the method's name and where it is
    /// declared.
    ///
    /// The project's Java files are searched for the ids; a file that spells
    /// the key is read and the method naming it is the answer. The answer is
    /// kept for [`INDEX_TTL`], so the search runs once per statement.
    fn repository_methods(
        &mut self,
        project: &Project,
        namespace: &str,
        ids: &[String],
    ) -> BTreeMap<String, RepoMethods> {
        let mut out: BTreeMap<String, RepoMethods> = BTreeMap::new();
        let Ok(root) = project.root() else { return out };
        let mut missing: Vec<&String> = Vec::new();
        for id in ids {
            match self.repo_methods.get(&root).and_then(|m| m.get(&format!("{namespace}.{id}"))) {
                Some((at, found)) if at.elapsed() < INDEX_TTL => {
                    out.insert(id.clone(), found.clone());
                }
                _ => missing.push(id),
            }
        }
        if missing.is_empty() {
            return out;
        }
        // One search for the ids that are not known yet. The ids are matched
        // only as statement-key literals (`".selectById"`, or `"id"` split
        // from the dot): a call site of the same method names no statement and
        // would make the search read every caller in a large project.
        let alternation = missing.iter().map(|id| escape_pattern(id)).collect::<Vec<_>>().join("|");
        let pattern = format!(r#"(?:\.|")(?:{alternation})""#);
        let query = TextQuery {
            pattern,
            regex: true,
            case_sensitive: true,
            include: vec!["**/*.java".into()],
            ..Default::default()
        };
        let mut found: BTreeMap<String, RepoMethods> = missing.iter().map(|id| ((*id).clone(), Vec::new())).collect();
        // The search counts occurrences, not files: a search that was cut
        // short may have missed the repository that names the statement.
        let mut complete = true;
        if let Ok(search) = project.search_text(&query, MAX_STATEMENT_MATCHES) {
            complete = !search.limit_hit;
            let mut paths: Vec<&str> = Vec::new();
            for path in search.matches.iter().map(|m| m.location.path.as_str()) {
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            for path in paths {
                let Ok(text) = project.read_file(path) else { continue };
                let class = java_repository::parse_class(&text);
                for method in &class.methods {
                    for statement in &method.statements {
                        if statement.namespace != namespace {
                            continue;
                        }
                        let Some(hits) = found.get_mut(&statement.id) else { continue };
                        hits.push((
                            method.name.name.clone(),
                            Location { path: path.to_owned(), range: method.name.range },
                        ));
                    }
                }
            }
        }
        for (id, hits) in &found {
            out.insert(id.clone(), hits.clone());
        }
        if complete {
            let index = self.repo_methods.entry(root).or_default();
            if index.len() >= MAX_INDEXED {
                index.retain(|_, (at, _)| at.elapsed() < INDEX_TTL);
            }
            for (id, hits) in &found {
                index.insert(format!("{namespace}.{id}"), (Instant::now(), hits.clone()));
            }
        }
        out
    }

    /// Where `resultMap="…"` / `<include refid="…">` points: a `<resultMap id>` /
    /// `<sql id>` in this file, or in the mapper a `namespace.id` prefix names
    /// (ids never hold dots, so the last segment is the id).
    fn anchor_target(
        &mut self,
        project: &Project,
        doc: &Document,
        xml: &MapperXml,
        here_ns: &str,
        name: &str,
        sql: bool,
    ) -> Option<Location> {
        let (ns, id) = name.rsplit_once('.').map_or((here_ns, name), |(ns, id)| (ns, id));
        let pick = |xml: &MapperXml, path: String| {
            let ids = if sql { &xml.sql_fragments } else { &xml.result_maps };
            ids.iter().find(|n| n.name == id).map(|n| Location { path, range: n.range })
        };
        if ns == here_ns {
            return pick(xml, doc.path.clone());
        }
        // Each other mapper is a project search: a file naming thousands of them
        // resolves the first few rather than running out of time.
        if !self.other_mappers.contains(ns) {
            if self.other_mappers.len() >= MAX_OTHER_MAPPERS {
                return None;
            }
            self.other_mappers.insert(ns.to_owned());
        }
        let (path, other) = self.xml_for(project, ns)?;
        pick(&other, path)
    }

    /// Inside `@ResultMap("…")`: the known result-map ids — `@Results(id =
    /// "…")` in this file, plus the XML mapper's `<resultMap>` ids. `None`
    /// when the cursor is not on a `@ResultMap` id.
    fn result_map_completion(&mut self, doc: &Document, at: Position) -> Option<Vec<CompletionItem>> {
        let cursor = offset(&doc.text, at)?;
        let before = &doc.text[..cursor];
        let java = parse_java(&doc.text);
        // A closed string: the recorded id range. Otherwise (still typing) the
        // `@ResultMap("` prefix on the cursor's line.
        let typed: &str = if let Some(hit) = java.result_refs.iter().find(|r| contains(r.name.range, at)) {
            &doc.text[offset(&doc.text, hit.name.range.start)?..cursor]
        } else {
            let line_start = before.rfind('\n').map_or(0, |i| i + 1);
            let line = &before[line_start..];
            let rel = line.rfind("ResultMap(\"")?;
            let prev = line[..rel].chars().next_back()?;
            if prev != '@' && prev != '.' {
                return None;
            }
            let typed = &line[rel + 11..];
            if !typed.chars().all(|c| ident(c) || c == '.' || c == '-') {
                return None;
            }
            typed
        };
        let start = replace_start(at, typed)?;
        let mut ids: Vec<String> = java.result_ids.iter().map(|(_, d)| d.name.clone()).collect();
        if let Some(project) = project_of(&doc.path)
            && let Some(name) = &java.name
            && let Some((_, xml)) = self.xml_for(&project, name)
        {
            ids.extend(xml.result_maps.iter().map(|m| m.name.clone()));
        }
        ids.sort();
        ids.dedup();
        Some(
            ids.into_iter()
                .filter(|id| id.starts_with(typed))
                .map(|id| CompletionItem {
                    replace: Some(Range::new(start, at)),
                    ..CompletionItem::new(&id, CompletionKind::Value)
                })
                .collect(),
        )
    }

    /// The links of a mapper XML inside a dependency jar: the mapper
    /// interface of the open projects, or the mapper class of the jars.
    ///
    /// The jar's path is not inside a project, so every open project is
    /// asked for the interface's source. `at` limits the answer to the
    /// names at that position.
    fn jar_links(&mut self, doc: &Document, at: Option<Position>) -> Vec<(Named, Location, String)> {
        let xml = parse_xml(&doc.text);
        let Some(ns) = xml.namespace.clone() else { return Vec::new() };
        let mut out: Vec<(Named, Location, String)> = Vec::new();
        let mut interface_found = false;
        for project in host::projects().unwrap_or_default() {
            let Some((path, mapper)) = self.interface_for(&project, &ns.name) else { continue };
            interface_found = true;
            let simple = ns.name.rsplit('.').next().unwrap_or(&ns.name).to_owned();
            if let Some(decl) = &mapper.decl
                && wanted(&ns, at)
            {
                out.push((
                    ns.clone(),
                    Location { path: path.clone(), range: decl.range },
                    format!("interface {simple}"),
                ));
            }
            for statement in &xml.statements {
                if !wanted(statement, at) {
                    continue;
                }
                let Some((method, _)) = mapper.methods.iter().find(|(m, _)| m.name == statement.name) else { continue };
                out.push((
                    statement.clone(),
                    Location { path: path.clone(), range: method.range },
                    format!("{simple}.{}()", method.name),
                ));
            }
        }
        // The mapper interface is in no open project: its class in the
        // dependency jars is the target.
        if !interface_found {
            for location in class_targets(&ns.name) {
                let file = location.path.rsplit(['/', '\\']).next().unwrap_or(&location.path).to_owned();
                if wanted(&ns, at) {
                    out.push((ns.clone(), location.clone(), file.clone()));
                }
                for statement in &xml.statements {
                    if !wanted(statement, at) {
                        continue;
                    }
                    out.push((statement.clone(), location.clone(), file.clone()));
                }
            }
        }
        // Gutter arrows read top-down: the namespace marker precedes the statements'.
        out.sort_by_key(|a| a.0.range.start);
        out
    }

    /// Pairs of (name in this document, target location) for `doc`.
    ///
    /// `at` limits the answer to the names at that position: the provider
    /// that answers one name (the definition) does not resolve the others,
    /// so a file with a hundred of them is not read a hundred times for one
    /// answer.
    fn links(&mut self, doc: &Document, at: Option<Position>) -> Vec<(Named, Location, String)> {
        // A mapper XML of a dependency jar: the jar is not inside a project,
        // so the open projects are asked for the mapper.
        if doc.language == "xml" && jar_entry(&doc.path).is_some() {
            return self.jar_links(doc, at);
        }
        // A class (an entity) names no statement; the XML mappers whose
        // namespace is the class are found by that name, also for a class of
        // a dependency jar.
        let entity = self.entity_xml_links(doc, at);
        let Some(project) = project_of(&doc.path) else { return entity };
        if doc.language == "xml" {
            let xml = parse_xml(&doc.text);
            let Some(ns) = xml.namespace.clone() else { return Vec::new() };
            let mut out = Vec::new();
            // `<mapper namespace>` → the interface; statement ids → methods.
            let interface = self.interface_for(&project, &ns.name);
            // The statements the interface has a method for: they are the
            // interface's own.
            let mut covered: BTreeSet<String> = BTreeSet::new();
            if let Some((path, mapper)) = &interface {
                let simple = ns.name.rsplit('.').next().unwrap_or(&ns.name).to_owned();
                if let Some(decl) = &mapper.decl
                    && wanted(&ns, at)
                {
                    out.push((
                        ns.clone(),
                        Location { path: path.clone(), range: decl.range },
                        format!("interface {simple}"),
                    ));
                }
                out.extend(xml.statements.iter().filter(|s| wanted(s, at)).filter_map(|s| {
                    let (m, _) = mapper.methods.iter().find(|(m, _)| m.name == s.name)?;
                    let tip = format!("{simple}.{}()", m.name);
                    Some((s.clone(), Location { path: path.clone(), range: m.range }, tip))
                }));
                covered = mapper.methods.iter().map(|(m, _)| m.name.clone()).collect();
            }
            // The mapper interface is in no project: its class in the
            // dependency jars is the target.
            if interface.is_none() {
                for location in class_targets(&ns.name) {
                    let file = location.path.rsplit(['/', '\\']).next().unwrap_or(&location.path).to_owned();
                    if wanted(&ns, at) {
                        out.push((ns.clone(), location.clone(), file.clone()));
                    }
                    for statement in &xml.statements {
                        if !wanted(statement, at) {
                            continue;
                        }
                        out.push((statement.clone(), location.clone(), file.clone()));
                    }
                }
            }
            // resultMap / sql references resolve even when the interface is missing.
            self.other_mappers.clear();
            for r in xml.result_map_refs.iter().chain(xml.extends_refs.iter()) {
                if !wanted(r, at) {
                    continue;
                }
                if let Some(target) = self.anchor_target(&project, doc, &xml, &ns.name, &r.name, false) {
                    out.push((r.clone(), target, format!("resultMap {}", r.name)));
                }
            }
            for r in &xml.include_refs {
                if !wanted(r, at) {
                    continue;
                }
                if let Some(target) = self.anchor_target(&project, doc, &xml, &ns.name, &r.name, true) {
                    out.push((r.clone(), target, format!("sql {}", r.name)));
                }
            }
            // The statements no mapper interface method covers: a repository
            // method in the project may name them, and its declaration is
            // the target.
            let ids: Vec<String> = xml
                .statements
                .iter()
                .filter(|s| wanted(s, at))
                .map(|s| s.name.clone())
                .filter(|id| !id.is_empty() && !covered.contains(id))
                .collect();
            if !ids.is_empty() {
                let methods = self.repository_methods(&project, &ns.name, &ids);
                for statement in &xml.statements {
                    for (name, location) in methods.get(&statement.name).into_iter().flatten() {
                        let file = location.path.rsplit(['/', '\\']).next().unwrap_or(&location.path).to_owned();
                        out.push((statement.clone(), location.clone(), format!("{file}: {name}()")));
                    }
                }
            }
            // Gutter arrows read top-down: the namespace marker precedes the statements'.
            out.sort_by_key(|a| a.0.range.start);
            out
        } else {
            let mut out = self.repository_links(doc, at);
            let interfaces = match doc.language.as_str() {
                "kotlin" => kotlin::parse(&doc.text).into_iter().filter(|m| !m.methods.is_empty()).collect(),
                "java" => vec![parse_java(&doc.text)],
                _ => Vec::new(),
            };
            for mapper in interfaces {
                out.extend(self.interface_links(doc, &project, mapper, at));
            }
            out.extend(entity);
            out
        }
    }

    fn interface_links(
        &mut self,
        doc: &Document,
        project: &Project,
        mapper: MapperInterface,
        at: Option<Position>,
    ) -> Vec<(Named, Location, String)> {
        let Some(name) = mapper.name.as_ref() else { return Vec::new() };
        let simple = name.rsplit('.').next().unwrap_or(name).to_owned();
        // `@ResultMap("…")`: the `@Results(id = "…")` in this file when
        // present, else the XML mapper's `<resultMap>`. Needs no XML for
        // pure-annotation mappers.
        let xml = self.xml_for(project, name);
        let mut out: Vec<(Named, Location, String)> = Vec::new();
        for r in &mapper.result_refs {
            if !wanted(&r.name, at) {
                continue;
            }
            if let Some((method, def)) = mapper.result_ids.iter().find(|(_, d)| d.name == r.name.name) {
                let (m, _) = &mapper.methods[*method];
                out.push((
                    r.name.clone(),
                    Location { path: doc.path.clone(), range: def.range },
                    format!("{simple}.{}(): {}", m.name, def.name),
                ));
            } else if let Some((path, xml)) = &xml
                && let Some(def) = xml.result_maps.iter().find(|m| m.name == r.name.name)
            {
                let file = path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned();
                out.push((
                    r.name.clone(),
                    Location { path: path.clone(), range: def.range },
                    format!("{file}: {}", def.name),
                ));
            }
        }
        // The statements of the mapper: the project's XML holds them.
        let mut covered: BTreeSet<&str> = BTreeSet::new();
        if let Some((path, xml)) = &xml {
            let file = path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned();
            for (m, _) in &mapper.methods {
                if !wanted(m, at) {
                    continue;
                }
                let Some(s) = xml.statements.iter().find(|s| s.name == m.name) else { continue };
                covered.insert(m.name.as_str());
                out.push((m.clone(), Location { path: path.clone(), range: s.range }, format!("{file}: {}", s.name)));
            }
        }
        // The project's XML does not hold every statement: a dependency
        // jar may.
        if is_mapper_namespace(name) {
            let missing: Vec<&str> =
                mapper.methods.iter().map(|(m, _)| m.name.as_str()).filter(|n| !covered.contains(n)).collect();
            if !missing.is_empty() {
                for (path, xml) in Self::classpath_mappers(project, name) {
                    let file = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_owned();
                    for (m, _) in &mapper.methods {
                        if !wanted(m, at) || !missing.contains(&m.name.as_str()) {
                            continue;
                        }
                        let Some(s) = xml.statements.iter().find(|s| s.name == m.name) else { continue };
                        out.push((
                            m.clone(),
                            Location { path: path.clone(), range: s.range },
                            format!("{file}: {}", s.name),
                        ));
                    }
                }
            }
        }
        out
    }
}

fn contains(r: Range, p: Position) -> bool {
    r.start <= p && p <= r.end
}

/// Whether the name is one the answer is limited to: `at` is the position
/// the caller asks about (None: every name).
fn wanted(name: &Named, at: Option<Position>) -> bool {
    at.is_none_or(|at| contains(name.range, at))
}
impl Providers for Navigator {
    fn line_markers(&mut self, doc: &Document) -> Vec<LineMarker> {
        // The markers of this version are kept: the editor asks for them
        // again and again, and computing them resolves every statement of
        // the file — more than an editor call's deadline can afford. A new
        // version is a new text, so the markers are computed again.
        if let Some(entry) = self.line_markers.get(&doc.path)
            && entry.version == doc.version
            && (!entry.markers.is_empty() || entry.at.elapsed() < EMPTY_TTL)
        {
            let markers = entry.markers.clone();
            self.uses += 1;
            let use_id = self.uses;
            if let Some(entry) = self.line_markers.get_mut(&doc.path) {
                entry.uses = use_id;
            }
            return markers;
        }
        // The parsed XMLs of the last call are dropped: the editor's buffer
        // may hold another text than the disk, and only a new read tells.
        self.parsed_xml.clear();
        let icon = if doc.language == "xml" { "implementing" } else { "implemented" };
        let markers: Vec<LineMarker> = self
            .links(doc, None)
            .into_iter()
            .map(|(n, target, tip)| LineMarker {
                line: n.range.start.line,
                icon: Some(icon.into()),
                tooltip: format!("Go to {tip}"),
                target: Some(target),
            })
            .collect();
        self.uses += 1;
        let use_id = self.uses;
        self.line_markers.insert(
            doc.path.clone(),
            Markers { uses: use_id, version: doc.version, at: Instant::now(), markers: markers.clone() },
        );
        if self.line_markers.len() > MAX_MARKER_DOCS {
            let oldest = self.line_markers.iter().min_by_key(|(_, entry)| entry.uses).map(|(path, _)| path.clone());
            if let Some(oldest) = oldest {
                self.line_markers.remove(&oldest);
            }
        }
        markers
    }

    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        // The parsed XMLs of the last call are dropped: the editor's buffer
        // may hold another text than the disk, and only a new read tells.
        self.parsed_xml.clear();
        // Only the name under the cursor is resolved: the links of the whole
        // document would read the project's files for every name in it.
        let mut out: Vec<Location> = self.links(doc, Some(at)).into_iter().map(|(_, l, _)| l).collect();
        // `#{…}` / `${…}` in an annotation's SQL: the method's `@Param` or
        // parameter. Needs no XML: pure-annotation mappers work too. A dotted
        // path (`#{user.name}`) resolves by its first segment.
        if doc.language == "java" {
            let java = parse_java(&doc.text);
            for sql in &java.annotation_sql {
                let (_, params) = &java.methods[sql.method];
                for occ in &sql.params {
                    let first = occ.name.split('.').next().unwrap_or("");
                    if let Some(target) = params.iter().find(|p| p.name == first)
                        && contains(occ.range, at)
                    {
                        out.push(Location { path: doc.path.clone(), range: target.range });
                    }
                }
            }
        }
        out
    }

    fn completion(&mut self, doc: &Document, at: Position, _trigger: Option<&str>) -> Vec<CompletionItem> {
        // The parsed XMLs of the last call are dropped: the editor's buffer
        // may hold another text than the disk, and only a new read tells.
        self.parsed_xml.clear();
        if doc.language == "java" {
            if let Some(items) = self.result_map_completion(doc, at) {
                return items;
            }
            return annotation_param_completion(doc, at);
        }
        if doc.language != "xml" {
            return Vec::new();
        }
        let Some(cursor) = offset(&doc.text, at) else { return Vec::new() };
        let before = &doc.text[..cursor];
        let xml = parse_xml(&doc.text);
        let Some(ns) = xml.namespace.clone().map(|n| n.name) else { return Vec::new() };
        let Some(project) = project_of(&doc.path) else { return Vec::new() };
        let Some((_, mapper)) = self.interface_for(&project, &ns) else { return Vec::new() };
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let line = &before[line_start..];
        // Inside `id="…` of a statement tag: the interface's unmapped methods.
        if let Some(i) = line.rfind("id=\"")
            && !line[i + 4..].contains('"')
            && STATEMENTS.iter().any(|t| line.contains(&format!("<{t}")))
        {
            let typed = &line[i + 4..];
            let Some(start) = replace_start(at, typed) else { return Vec::new() };
            return mapper
                .methods
                .iter()
                .filter(|(m, _)| m.name.starts_with(typed) && !xml.statements.iter().any(|s| s.name == m.name))
                .map(|(m, _)| CompletionItem {
                    replace: Some(Range::new(start, at)),
                    detail: Some(ns.rsplit('.').next().unwrap_or(&ns).into()),
                    ..CompletionItem::new(&m.name, CompletionKind::Method)
                })
                .collect();
        }
        // Inside `refid="…` of an `<include>`: this file's `<sql>` ids.
        if let Some(i) = line.rfind("refid=\"")
            && !line[i + 7..].contains('"')
            && line.contains("<include")
        {
            let typed = &line[i + 7..];
            let Some(start) = replace_start(at, typed) else { return Vec::new() };
            return xml
                .sql_fragments
                .iter()
                .filter(|s| s.name.starts_with(typed))
                .map(|s| CompletionItem {
                    replace: Some(Range::new(start, at)),
                    detail: Some("sql".into()),
                    ..CompletionItem::new(&s.name, CompletionKind::Variable)
                })
                .collect();
        }
        // After `#{`: the enclosing statement's parameters.
        if let Some(i) = before.rfind("#{")
            && !before[i..].contains('}')
        {
            let typed = &before[i + 2..];
            let here = position(&doc.text, cursor);
            let statement = xml.statements.iter().rev().find(|s| s.range.start < here);
            let Some((_, params)) = statement.and_then(|s| mapper.methods.iter().find(|(m, _)| m.name == s.name))
            else {
                return Vec::new();
            };
            let Some(start) = replace_start(at, typed) else { return Vec::new() };
            return params
                .iter()
                .filter(|p| p.name.starts_with(typed))
                .map(|p| CompletionItem {
                    replace: Some(Range::new(start, at)),
                    ..CompletionItem::new(&p.name, CompletionKind::Variable)
                })
                .collect();
        }
        Vec::new()
    }
}

/// After `#{` / `${` inside an annotation SQL string: the method's parameters.
fn annotation_param_completion(doc: &Document, at: Position) -> Vec<CompletionItem> {
    let Some(cursor) = offset(&doc.text, at) else { return Vec::new() };
    let here = position(&doc.text, cursor);
    let java = parse_java(&doc.text);
    for sql in &java.annotation_sql {
        let (_, params) = &java.methods[sql.method];
        for s in sql.strings.iter().filter(|s| s.start <= here && here <= s.end) {
            let Some(start) = offset(&doc.text, s.start) else { continue };
            let seg = &doc.text[start..cursor];
            let mut token: Option<usize> = None;
            for t in ["#{", "${"] {
                if let Some(i) = seg.rfind(t) {
                    token = Some(token.map_or(i, |prev: usize| prev.max(i)));
                }
            }
            let Some(i) = token else { continue };
            let typed = &seg[i + 2..];
            if typed.contains('}') || !typed.chars().all(|c| ident(c) || c == '.') {
                continue;
            }
            let Some(start) = replace_start(at, typed) else { continue };
            return params
                .iter()
                .filter(|p| p.name.starts_with(typed))
                .map(|p| CompletionItem {
                    replace: Some(Range::new(start, at)),
                    ..CompletionItem::new(&p.name, CompletionKind::Variable)
                })
                .collect();
        }
    }
    Vec::new()
}

impl Plugin for Navigator {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        Err(Error::NotFound(format!("command {id}")))
    }
}

register_plugin!(Navigator, providers);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::{ArtifactEntry, BuildArtifact, TextMatch, TextSearch};

    const JAVA: &str = "package com.acme;\n\nimport org.apache.ibatis.annotations.Param;\n\npublic interface UserMapper {\n    User findById(@Param(\"id\") long id);\n\n    int insert(User user);\n\n    default void helper() {}\n\n    List<User> search(String name, int limit);\n}\n";
    const XML: &str = "<?xml version=\"1.0\"?>\n<mapper namespace=\"com.acme.UserMapper\">\n  <select id=\"findById\" resultType=\"User\">\n    select * from users where id = #{id}\n  </select>\n  <insert id=\"insert\">\n    insert into users values (#{user})\n  </insert>\n  <select id=\"\">\n  </select>\n</mapper>\n";

    #[test]
    fn parses_both_sides() {
        let java = parse_java(JAVA);
        assert_eq!(java.name.as_deref(), Some("com.acme.UserMapper"));
        let names: Vec<_> = java
            .methods
            .iter()
            .map(|(m, p)| (m.name.as_str(), p.iter().map(|x| x.name.clone()).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            names,
            [
                ("findById", vec!["id".to_owned()]),
                ("insert", vec!["user".into()]),
                ("search", vec!["name".into(), "limit".into()])
            ]
        );
        assert_eq!(java.methods[0].0.range, Range::new(Position::new(5, 9), Position::new(5, 17)));
        let xml = parse_xml(XML);
        assert_eq!(xml.namespace.as_ref().map(|n| n.name.as_str()), Some("com.acme.UserMapper"));
        assert_eq!(xml.statements.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["findById", "insert", ""]);
        assert_eq!(xml.statements[0].range, Range::new(Position::new(2, 14), Position::new(2, 22)));
    }

    const ANNOTATED: &str = concat!(
        "package com.acme;\n\n",
        "import org.apache.ibatis.annotations.Param;\n\n",
        "public interface UserMapper {\n",
        "    @Select(\"SELECT (a, b) FROM users WHERE c = ')' OR d = 'x, y'\")\n",
        "    List<User> selectAnnotated(Long id);\n\n",
        "    @Cacheable(key = @Key(value = \"x(y)\", of = {@Part(\"a)b\"), @Part(\"c,d\")}))\n",
        "    @Override\n",
        "    // a comment (with parens) before the name\n",
        "    User findAnnotated(@Param(\"id\") Long id, @Size(min = 1, max = 5) String name);\n\n",
        "    List<User> selectPlain(Long id);\n",
        "}\n"
    );

    const ANNOTATED_XML: &str = "<?xml version=\"1.0\"?>\n<mapper namespace=\"com.acme.UserMapper\">\n  <select id=\"selectAnnotated\" resultType=\"User\">SELECT (a, b) FROM users</select>\n  <select id=\"findAnnotated\">SELECT 1</select>\n</mapper>\n";

    /// A mapper XML, found by the namespace search like the host's Find in Files would.
    fn add_mapper(host: &MockHost, path: &'static str, text: &'static str) {
        add_mapper_with(host, path, text, &[])
    }

    /// A mapper XML and the Java files the statement search looks at, like
    /// the host's Find in Files would.
    fn add_mapper_with(host: &MockHost, path: &'static str, text: &'static str, java: &[(&'static str, &'static str)]) {
        host.add_file(path, text);
        let java: Vec<(&'static str, &'static str)> = java.to_vec();
        host.on_search(move |query, _| {
            let hit = |line: u32, path: &str| TextMatch {
                location: Location {
                    path: path.into(),
                    range: Range::new(Position::new(line, 0), Position::new(line, 0)),
                },
                line: String::new(),
            };
            if query.include.first().map(String::as_str) == Some("**/*.java") {
                // The statement search: the Java files that spell the id.
                let ids = searched_ids(&query.pattern);
                let mut matches = Vec::new();
                for (java_path, java_text) in &java {
                    let line = java_text.lines().position(|l| ids.iter().any(|id| l.contains(id)));
                    if let Some(line) = line {
                        matches.push(hit(line as u32, &format!("/project/{}", java_path)));
                    }
                }
                return Ok(TextSearch { matches, limit_hit: false });
            }
            assert!(query.regex && query.include == ["**/*.xml"], "{query:?}");
            let namespace = query.pattern.split(r#"["']"#).nth(1).unwrap_or_default().replace('\\', "");
            let line = text.lines().position(|l| l.contains(&format!("namespace=\"{namespace}\"")));
            let matches = line.map(|line| hit(line as u32, &format!("/project/{path}"))).into_iter().collect();
            Ok(TextSearch { matches, limit_hit: false })
        });
    }

    fn setup() -> MockHost {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", JAVA);
        add_mapper(&host, "src/main/resources/mapper/UserMapper.xml", XML);
        host.add_file("pom.xml", "<project/>");
        host
    }

    fn annotated_setup() -> MockHost {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", ANNOTATED);
        add_mapper(&host, "src/main/resources/mapper/UserMapper.xml", ANNOTATED_XML);
        host.add_file("pom.xml", "<project/>");
        host
    }

    /// Methods behind method-level annotations keep their names, parameters and
    /// positions: the scanner skips comments, strings and annotation arguments
    /// (nested annotations, `(` `)` `{` `}` `,` in strings) before the name.
    #[test]
    fn parses_methods_with_annotations() {
        let java = parse_java(ANNOTATED);
        let names: Vec<_> = java
            .methods
            .iter()
            .map(|(m, p)| (m.name.as_str(), p.iter().map(|x| x.name.clone()).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            names,
            [
                ("selectAnnotated", vec!["id".to_owned()]),
                ("findAnnotated", vec!["id".to_owned(), "name".to_owned()],),
                ("selectPlain", vec!["id".to_owned()])
            ],
            "annotation names must not become method names, @Param wins, argument commas must not split a parameter"
        );
        // `    List<User> ` before the name on its line (UTF-16 columns).
        assert_eq!(java.methods[0].0.range, Range::new(Position::new(6, 15), Position::new(6, 30)));
        assert_eq!(java.methods[1].0.range, Range::new(Position::new(11, 9), Position::new(11, 22)));
    }

    /// A multibyte annotation string on the name's line keeps UTF-16 columns:
    /// `中文` is one unit each and `😀` two, while bytes would run ahead.
    #[test]
    fn keeps_utf16_columns_around_multibyte_annotations() {
        let text = "package com.acme;\n\npublic interface UserMapper {\n    @Select(\"中文 😀 注释\") List<User> find(Long id);\n}\n";
        let java = parse_java(text);
        assert_eq!(java.methods.len(), 1);
        assert_eq!(java.methods[0].0.name, "find");
        // `"中文 😀 注释"` costs 10 UTF-16 units (😀 two); `find` starts at 4 + 8 + 1 + 10 + 1 + 11 = 35.
        assert_eq!(java.methods[0].0.range, Range::new(Position::new(3, 35), Position::new(3, 39)));
        assert_eq!(java.methods[0].1.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["id"]);
    }

    /// Annotated methods still get both directions of navigation.
    #[test]
    fn navigates_annotated_methods() {
        let _host = annotated_setup();
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", ANNOTATED);
        let markers = n.line_markers(&java);
        assert_eq!(markers.iter().map(|m| m.line).collect::<Vec<_>>(), [6, 11], "selectPlain has no statement");
        assert_eq!(markers[1].tooltip, "Go to UserMapper.xml: findAnnotated");

        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", ANNOTATED_XML);
        let to_java = n.definition(&xml, Position::new(2, 20));
        assert_eq!(to_java.len(), 1);
        assert_eq!(
            (to_java[0].path.ends_with("UserMapper.java"), to_java[0].range.start),
            (true, Position::new(6, 15)),
            "the XML statement jumps back to the annotated method"
        );
    }

    fn doc(path: &str, language: &str, text: &str) -> Document {
        Document { path: path.into(), language: language.into(), version: 1, text: text.into() }
    }

    #[test]
    fn navigates_between_kotlin_and_xml() {
        const KOTLIN: &str = concat!(
            "package com.acme\n",
            "interface UserMapper : BaseMapper<User> {\n",
            "    @MapperHint(\"😀\") fun findById(@Param(\"id\") userId: Long): User?\n",
            "    fun insert(user: User): Int\n",
            "    fun <T> search(values: Map<String, T>, limit: Int): List<User>\n",
            "    object Other { fun unrelated() {} }\n",
            "}\n",
        );
        let host = MockHost::install();
        let kotlin_path = "module/src/main/kotlin/UserMapper.kt";
        let xml_path = "module/src/main/resources/mapper/UserMapper.xml";
        host.add_file(kotlin_path, KOTLIN);
        add_mapper(&host, xml_path, XML);
        let kotlin = doc(&format!("/project/{kotlin_path}"), "kotlin", KOTLIN);
        let xml = doc(&format!("/project/{xml_path}"), "xml", XML);
        let mut navigator = Navigator::default();
        let marker_lines = |markers: Vec<LineMarker>| markers.iter().map(|m| m.line).collect::<Vec<_>>();
        assert_eq!(marker_lines(navigator.line_markers(&kotlin)), [2, 3]);
        assert_eq!(marker_lines(navigator.line_markers(&xml)), [1, 2, 5]);

        let from_kotlin = navigator.definition(&kotlin, Position::new(2, 26));
        assert_eq!(from_kotlin[0].path, xml.path);
        assert_eq!(from_kotlin[0].range.start, Position::new(2, 14));
        let namespace = navigator.definition(&xml, Position::new(1, 25));
        assert_eq!(namespace[0].path, kotlin.path);
        assert_eq!(namespace[0].range.start, Position::new(1, 10));
        let statement = navigator.definition(&xml, Position::new(2, 16));
        assert_eq!(statement[0].path, kotlin.path);
        assert_eq!(statement[0].range.start, Position::new(2, 26));

        let items = navigator.completion(&xml, Position::new(8, 14), None);
        assert_eq!(items.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["search"]);
        let xml = doc(&xml.path, "xml", &XML.replace("#{id}", "#{"));
        let params = navigator.completion(&xml, Position::new(3, 38), None);
        assert_eq!(params.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["id"]);
    }

    #[test]
    fn finds_kotlin_mapper_in_a_differently_named_file() {
        let host = MockHost::install();
        let path = "module/src/main/kotlin/Mappers.kt";
        host.add_file(path, "package com.acme\n/* /* nested */ interface Fake */\ninterface Empty\ninterface UserMapper { fun findById(): User }\n");
        host.on_search(move |query, _| {
            assert_eq!(query.include, ["**/*.kt"]);
            assert!(query.pattern.contains("UserMapper"));
            Ok(TextSearch {
                matches: vec![TextMatch {
                    location: Location {
                        path: format!("/project/{path}"),
                        range: Range::new(Position::new(3, 0), Position::new(3, 0)),
                    },
                    line: String::new(),
                }],
                limit_hit: false,
            })
        });
        let mut navigator = Navigator::default();
        let xml = doc("/project/UserMapper.xml", "xml", XML);
        let namespace = navigator.definition(&xml, Position::new(1, 25));
        assert_eq!(namespace[0].path, format!("/project/{path}"));
        assert_eq!(namespace[0].range.start, Position::new(3, 10));
        let statement = navigator.definition(&xml, Position::new(2, 16));
        assert_eq!(statement[0].range.start, Position::new(3, 27));
    }

    #[test]
    fn navigates_both_ways() {
        let _host = setup();
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", JAVA);
        let markers = n.line_markers(&java);
        assert_eq!(markers.iter().map(|m| m.line).collect::<Vec<_>>(), [5, 7], "search has no statement");
        assert_eq!(markers[0].tooltip, "Go to UserMapper.xml: findById");
        let target = markers[0].target.as_ref().unwrap();
        assert_eq!(
            (target.path.as_str(), target.range.start),
            ("/project/src/main/resources/mapper/UserMapper.xml", Position::new(2, 14))
        );

        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", XML);
        let to_java = n.definition(&xml, Position::new(5, 15));
        assert_eq!(to_java.len(), 1);
        assert_eq!((to_java[0].path.ends_with("UserMapper.java"), to_java[0].range.start), (true, Position::new(7, 8)));
        assert!(n.definition(&xml, Position::new(3, 5)).is_empty(), "not on an id");
        let markers = n.line_markers(&xml);
        assert_eq!(markers[0].tooltip, "Go to interface UserMapper");
        assert_eq!(markers[1].tooltip, "Go to UserMapper.findById()");
    }

    /// The XML named like the interface is found by its file name, which the
    /// project index answers: no text search through the project's XML files.
    #[test]
    fn finds_the_xml_named_like_the_interface_without_searching() {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", JAVA);
        host.add_file("src/main/resources/mapper/UserMapper.xml", XML);
        // The same file name mapping another interface is passed over.
        host.add_file("other/mapper/UserMapper.xml", "<mapper namespace=\"com.other.UserMapper\">\n</mapper>\n");
        host.on_search(|query, _| panic!("searched: {query:?}"));
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", JAVA);
        let markers = n.line_markers(&java);
        assert_eq!(markers.iter().map(|m| m.line).collect::<Vec<_>>(), [5, 7]);
        assert_eq!(markers[0].target.as_ref().unwrap().path, "/project/src/main/resources/mapper/UserMapper.xml");
    }

    /// An XML named otherwise is found by its namespace, once: the path is kept.
    #[test]
    fn searches_for_an_xml_named_differently_and_keeps_it() {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", JAVA);
        host.add_file("src/main/resources/sql/users.xml", XML);
        let searches = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = searches.clone();
        host.on_search(move |_, _| {
            count.set(count.get() + 1);
            let location = Location {
                path: "/project/src/main/resources/sql/users.xml".into(),
                range: Range::new(Position::new(1, 0), Position::new(1, 0)),
            };
            Ok(TextSearch { matches: vec![TextMatch { location, line: String::new() }], limit_hit: false })
        });
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", JAVA);
        for _ in 0..2 {
            let markers = n.line_markers(&java);
            assert_eq!(markers[0].tooltip, "Go to users.xml: findById");
        }
        assert_eq!(searches.get(), 1);
    }

    #[test]
    fn method_annotations_do_not_swallow_the_method_name() {
        // A method-level annotation with arguments: `stmt.find('(')` would land
        // inside `@DataPermission(…)` and read `DataPermission` as the name.
        let java = parse_java(
            "package com.acme;\n\npublic interface SecuredMapper {\n    @DataPermission(column = \"id\", scope = (@Scope(\"self\")))\n    List<User> findAll(@Param(\"org\") String org);\n\n    @org.acme.Check(value = \"(nested)\")\n    int count();\n}\n",
        );
        let names: Vec<_> = java
            .methods
            .iter()
            .map(|(m, p)| (m.name.as_str(), p.iter().map(|x| x.name.clone()).collect::<Vec<_>>()))
            .collect();
        assert_eq!(names, [("findAll", vec!["org".to_owned()]), ("count", Vec::<String>::new())]);
    }

    const REFS_XML: &str = concat!(
        "<?xml version=\"1.0\"?>\n",
        "<mapper namespace=\"com.acme.OrderMapper\">\n",
        "  <resultMap id=\"orderMap\" type=\"Order\">\n",
        "    <association property=\"user\" resultMap=\"userMap\"/>\n",
        "  </resultMap>\n",
        "  <resultMap id=\"fullMap\" extends=\"orderMap\"/>\n",
        "  <sql id=\"baseColumns\">id, total</sql>\n",
        "  <select id=\"find\" resultMap=\"com.acme.OrderMapper.fullMap\">\n",
        "    select <include refid=\"baseColumns\"/> from orders\n",
        "  </select>\n",
        "</mapper>\n"
    );

    #[test]
    fn parses_result_maps_sql_and_refs() {
        let xml = parse_xml(REFS_XML);
        assert_eq!(xml.namespace.as_ref().map(|n| n.name.as_str()), Some("com.acme.OrderMapper"));
        fn names(v: &[Named]) -> Vec<&str> {
            v.iter().map(|n| n.name.as_str()).collect()
        }
        assert_eq!(names(&xml.result_maps), ["orderMap", "fullMap"]);
        assert_eq!(names(&xml.sql_fragments), ["baseColumns"]);
        assert_eq!(names(&xml.result_map_refs), ["userMap", "com.acme.OrderMapper.fullMap"]);
        assert_eq!(names(&xml.extends_refs), ["orderMap"]);
        assert_eq!(names(&xml.include_refs), ["baseColumns"]);
        // `resultMap="userMap"` value on line 3 (0-based).
        assert_eq!(xml.result_map_refs[0].range, Range::new(Position::new(3, 44), Position::new(3, 51)));
        let java = parse_java("package com.acme;\npublic interface OrderMapper {\n}\n");
        assert_eq!(java.name.as_deref(), Some("com.acme.OrderMapper"));
        assert_eq!(
            java.decl.map(|d| (d.name, d.range)),
            Some(("OrderMapper".to_owned(), Range::new(Position::new(1, 17), Position::new(1, 28))))
        );
    }

    #[test]
    fn navigates_namespace_result_maps_and_includes() {
        let host = MockHost::install();
        host.add_file(
            "src/main/java/com/acme/OrderMapper.java",
            "package com.acme;\npublic interface OrderMapper {\n}\n",
        );
        add_mapper(&host, "src/main/resources/mapper/OrderMapper.xml", REFS_XML);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let xml = doc("/project/src/main/resources/mapper/OrderMapper.xml", "xml", REFS_XML);

        // `<mapper namespace>` → the interface; unresolvable refs link nowhere.
        let to_iface = n.definition(&xml, Position::new(1, 25));
        assert_eq!(to_iface.len(), 1);
        assert_eq!(
            (to_iface[0].path.ends_with("OrderMapper.java"), to_iface[0].range.start),
            (true, Position::new(1, 17))
        );
        assert!(n.definition(&xml, Position::new(3, 40)).is_empty(), "userMap lives in no indexed file");

        // `extends="orderMap"` → the parent resultMap; `refid` → the `<sql>` id.
        let to_parent = n.definition(&xml, Position::new(5, 37));
        assert_eq!(to_parent.len(), 1);
        assert_eq!(to_parent[0].range.start, Position::new(2, 17));
        let to_sql = n.definition(&xml, Position::new(8, 30));
        assert_eq!(to_sql.len(), 1);
        assert_eq!(to_sql[0].range.start, Position::new(6, 11));

        // `namespace.id` form resolves within the same file.
        let to_full = n.definition(&xml, Position::new(7, 45));
        assert_eq!(to_full.len(), 1);
        assert_eq!(to_full[0].range.start, Position::new(5, 17));

        // `<include refid="` completes this file's `<sql>` ids.
        let items = n.completion(&xml, Position::new(8, 29), None);
        assert_eq!(items.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["baseColumns"]);
    }

    #[test]
    fn completes_ids_and_parameters() {
        let _host = setup();
        let mut n = Navigator::default();
        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", XML);
        let ids = n.completion(&xml, Position::new(8, 14), None);
        assert_eq!(ids.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["search"], "unmapped methods only");
        let text = XML.replace("#{id}", "#{");
        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", &text);
        let params = n.completion(&xml, Position::new(3, 38), None);
        assert_eq!(params.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["id"]);
    }

    const ANNOTATED_SQL: &str = concat!(
        "package com.acme;\n",
        "import org.apache.ibatis.annotations.Param;\n",
        "import org.apache.ibatis.annotations.Select;\n",
        "public interface UserMapper {\n",
        "    @Select(\"SELECT * FROM users WHERE id = #{id} AND name = #{name}\")\n",
        "    User find(@Param(\"id\") Long id, String name);\n",
        "}\n"
    );

    fn annotation_setup() -> MockHost {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", ANNOTATED_SQL);
        add_mapper(&host, "src/main/resources/mapper/UserMapper.xml", ANNOTATED_XML);
        host.add_file("pom.xml", "<project/>");
        host
    }

    /// `#{…}` inside an annotation's SQL jumps to the `@Param`/parameter, with
    /// no XML statement involved (pure-annotation mappers work too).
    #[test]
    fn navigates_annotation_sql_params_to_params() {
        let _host = annotation_setup();
        let java = parse_java(ANNOTATED_SQL);
        assert_eq!(java.annotation_sql.len(), 1);
        assert_eq!(java.annotation_sql[0].params.iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["id", "name"]);
        let doc = doc("/project/src/main/java/com/acme/UserMapper.java", "java", ANNOTATED_SQL);
        let mut n = Navigator::default();
        let line = ANNOTATED_SQL.lines().nth(4).unwrap();
        let col = line.find("#{id}").unwrap() + 3;
        let got = n.definition(&doc, Position::new(4, col as u32));
        let want = java.methods[0].1.iter().find(|p| p.name == "id").unwrap().range;
        assert_eq!(got, vec![Location { path: doc.path.clone(), range: want }]);
        // The second parameter resolves too.
        let col = line.find("#{name}").unwrap() + 3;
        let got = n.definition(&doc, Position::new(4, col as u32));
        let want = java.methods[0].1.iter().find(|p| p.name == "name").unwrap().range;
        assert_eq!(got, vec![Location { path: doc.path.clone(), range: want }]);
    }

    /// After `#{` inside an annotation's SQL string: the method's parameters.
    #[test]
    fn completes_annotation_sql_params() {
        let _host = annotation_setup();
        let mut n = Navigator::default();
        let text = ANNOTATED_SQL.replacen("#{id}", "#{", 1);
        let doc = doc("/project/src/main/java/com/acme/UserMapper.java", "java", &text);
        let line = text.lines().nth(4).unwrap();
        let col = line.find("#{").unwrap() + 2;
        let items = n.completion(&doc, Position::new(4, col as u32), None);
        assert_eq!(items.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["id", "name"]);
        // Outside a SQL string there is nothing to complete.
        let plain = n.completion(&doc, Position::new(5, 10), None);
        assert!(plain.is_empty());
    }

    const RESULT_JAVA: &str = concat!(
        "package com.acme;\n",
        "import org.apache.ibatis.annotations.Result;\n",
        "import org.apache.ibatis.annotations.ResultMap;\n",
        "import org.apache.ibatis.annotations.Results;\n",
        "import org.apache.ibatis.annotations.Select;\n",
        "public interface UserMapper {\n",
        "    @Select(\"SELECT * FROM users WHERE id = #{id}\")\n",
        "    @ResultMap(\"userMap\")\n",
        "    User findById(Long id);\n",
        "\n",
        "    @Results(\n",
        "        id = \"orderMap\",\n",
        "        value = {@Result(property = \"userName\", column = \"user_name\")}\n",
        "    )\n",
        "    @ResultMap(\"orderMap\")\n",
        "    Order findOrder(Long id);\n",
        "}\n"
    );

    const RESULT_XML: &str = concat!(
        "<?xml version=\"1.0\"?>\n",
        "<mapper namespace=\"com.acme.UserMapper\">\n",
        "  <resultMap id=\"userMap\" type=\"User\">\n",
        "    <id property=\"id\" column=\"user_id\"/>\n",
        "  </resultMap>\n",
        "  <resultMap id=\"extraMap\" type=\"User\"/>\n",
        "  <select id=\"findById\" resultMap=\"userMap\">\n",
        "    select * from users where id = #{id}\n",
        "  </select>\n",
        "</mapper>\n"
    );

    fn result_setup() -> MockHost {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", RESULT_JAVA);
        add_mapper(&host, "src/main/resources/mapper/UserMapper.xml", RESULT_XML);
        host.add_file("pom.xml", "<project/>");
        host
    }

    #[test]
    fn parses_result_map_refs_and_ids() {
        let java = parse_java(RESULT_JAVA);
        let refs: Vec<_> =
            java.result_refs.iter().map(|r| (java.methods[r.method].0.name.as_str(), r.name.name.as_str())).collect();
        assert_eq!(refs, [("findById", "userMap"), ("findOrder", "orderMap")]);
        let ids: Vec<_> =
            java.result_ids.iter().map(|(m, d)| (java.methods[*m].0.name.as_str(), d.name.as_str())).collect();
        assert_eq!(ids, [("findOrder", "orderMap")]);
        let xml = parse_xml(RESULT_XML);
        assert_eq!(xml.result_maps.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["userMap", "extraMap"]);
        assert_eq!(xml.result_map_refs.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["userMap"]);
    }

    /// `@ResultMap("…")` jumps to the XML `<resultMap>`, or to the
    /// `@Results(id = "…")` in the same file; `resultMap="…"` in XML jumps to
    /// the `<resultMap>`. All three get gutter markers.
    #[test]
    fn navigates_result_map_refs() {
        let _host = result_setup();
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", RESULT_JAVA);
        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", RESULT_XML);

        // `@ResultMap("userMap")` → the XML `<resultMap id="userMap">`.
        let line = RESULT_JAVA.lines().nth(7).unwrap();
        let col = line.find("\"userMap\"").unwrap() + 2;
        let got = n.definition(&java, Position::new(7, col as u32));
        let want = parse_xml(RESULT_XML).result_maps[0].range;
        assert_eq!(got, vec![Location { path: xml.path.clone(), range: want }]);

        // `@ResultMap("orderMap")` → the `@Results(id = "orderMap")` above.
        let line = RESULT_JAVA.lines().nth(14).unwrap();
        let col = line.find("\"orderMap\"").unwrap() + 2;
        let got = n.definition(&java, Position::new(14, col as u32));
        let want = parse_java(RESULT_JAVA).result_ids[0].1.range;
        assert_eq!(got, vec![Location { path: java.path.clone(), range: want }]);

        // `resultMap="userMap"` in XML → the `<resultMap>` in the same file.
        let line = RESULT_XML.lines().nth(6).unwrap();
        let col = line.find("resultMap=\"userMap\"").unwrap() + 12;
        let got = n.definition(&xml, Position::new(6, col as u32));
        let want = parse_xml(RESULT_XML).result_maps[0].range;
        assert_eq!(got, vec![Location { path: xml.path.clone(), range: want }]);

        let mut markers: Vec<_> = n.line_markers(&java).into_iter().map(|m| (m.line, m.tooltip)).collect();
        markers.sort();
        assert_eq!(
            markers,
            [
                (7, "Go to UserMapper.xml: userMap".to_owned()),
                (8, "Go to UserMapper.xml: findById".to_owned()),
                (14, "Go to UserMapper.findOrder(): orderMap".to_owned())
            ]
        );
        let markers = n.line_markers(&xml);
        assert_eq!(
            markers.iter().map(|m| (m.line, m.tooltip.as_str())).collect::<Vec<_>>(),
            [(1, "Go to interface UserMapper"), (6, "Go to UserMapper.findById()"), (6, "Go to resultMap userMap")]
        );
    }

    /// Inside `@ResultMap("…")`: annotation `@Results` ids and XML
    /// `<resultMap>` ids, merged and sorted — even while the string is still
    /// unterminated.
    #[test]
    fn completes_result_map_ids() {
        let _host = result_setup();
        let mut n = Navigator::default();
        // Still typing: the string is unterminated.
        let text = RESULT_JAVA.replace("@ResultMap(\"userMap\")", "@ResultMap(\"user");
        let typing = doc("/project/src/main/java/com/acme/UserMapper.java", "java", &text);
        let line = text.lines().nth(7).unwrap();
        let col = line.find("\"user").unwrap() + 1 + 4;
        let items = n.completion(&typing, Position::new(7, col as u32), None);
        assert_eq!(items.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["userMap"]);
        // Just opened the string: every known id.
        let text = RESULT_JAVA.replace("@ResultMap(\"userMap\")", "@ResultMap(\"");
        let opened = doc("/project/src/main/java/com/acme/UserMapper.java", "java", &text);
        let line = text.lines().nth(7).unwrap();
        let col = line.find("ResultMap(\"").unwrap() + 11;
        let items = n.completion(&opened, Position::new(7, col as u32), None);
        assert_eq!(items.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["extraMap", "orderMap", "userMap"]);
        // Closed string, cursor inside: the recorded range.
        let closed = doc("/project/src/main/java/com/acme/UserMapper.java", "java", RESULT_JAVA);
        let line = RESULT_JAVA.lines().nth(7).unwrap();
        let col = line.find("\"userMap\"").unwrap() + 1 + 2;
        let items = n.completion(&closed, Position::new(7, col as u32), None);
        assert_eq!(items.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["userMap"]);
    }

    #[test]
    fn positions_agree_with_the_sdk_in_any_order() {
        let text = "a\n中文 😀 x\r\n\n  é\nlast";
        let mut positions = Positions::new(text);
        let boundaries: Vec<usize> = (0..=text.len()).filter(|&i| text.is_char_boundary(i)).collect();
        let order = boundaries.iter().chain(boundaries.iter().rev()).chain(boundaries.iter().step_by(3).rev());
        for &at in order.chain([0, text.len(), 5, 1, text.len()].iter()) {
            assert_eq!(positions.of(at), position(text, at), "at {at}");
        }
    }

    /// Text a mapper may hold (or be crafted to hold) must not crash the plugin.
    #[test]
    fn odd_java_does_not_panic() {
        // A no-break space before the name: the char before it is 2 bytes.
        let java = parse_java("package a;\ninterface M {\n    User\u{00A0}findById(long id);\n}\n");
        assert_eq!(java.methods.iter().map(|(m, _)| m.name.as_str()).collect::<Vec<_>>(), ["findById"]);
        // A non-ASCII identifier among `@Results` arguments.
        let java = parse_java("interface M { @Results(é) User f(); @Results(id = 常量.ID, x = \"y\") User g(); }");
        assert_eq!(java.methods.len(), 2);
        // A string the annotation scanner reads as a char literal, ending in `\`.
        for text in [
            "package a;\ninterface M {\n  @Select('\"' \\) void f();\n}",
            "interface M { @Select(/*\"*/ \\) void f(); }",
        ] {
            parse_java(text);
        }
        assert_eq!(skip_string(b"\"a\\", 0), 3);
    }

    #[test]
    fn a_tag_without_its_end_stops_at_the_next() {
        let xml = parse_xml("<mapper namespace=\"a.B\"\n<select id=\"x\"\n<sql id=\"y\"/>");
        assert_eq!(xml.namespace.map(|n| n.name).as_deref(), Some("a.B"));
        assert_eq!(xml.statements.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["x"]);
        assert_eq!(xml.sql_fragments[0].range, Range::new(Position::new(2, 9), Position::new(2, 10)));
        // Many unclosed tags parse in one pass, not one pass per tag.
        let many = "<select id=\"a\" ".repeat(50_000);
        assert_eq!(parse_xml(&many).statements.len(), 50_000);
    }

    #[test]
    fn completion_before_an_unclosed_parameter_on_an_earlier_line() {
        let _host = setup();
        let text = "<mapper namespace=\"com.acme.UserMapper\">\n  <select id=\"findById\">\n    where id = #{i\nx";
        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", text);
        assert!(Navigator::default().completion(&xml, Position::new(3, 0), None).is_empty());
    }

    #[test]
    fn namespaces_are_searched_and_globbed_literally() {
        let pattern = namespace_query("a|b.x[0]").pattern;
        assert!(pattern.contains(r"a\|b\.x\[0\]"), "{pattern}");
        let _host = setup();
        let project = host::projects().unwrap().remove(0);
        let mut navigator = Navigator::default();
        assert!(navigator.interface_for(&project, "com.acme.UserMapper").is_some());
        assert!(navigator.interface_for(&project, "com.*.UserMapper").is_none());
        assert!(navigator.interface_for(&project, "").is_none());
    }

    #[test]
    fn a_project_contains_only_its_own_paths() {
        assert!(is_under("/proj/a.xml", "/proj"));
        assert!(is_under("/proj/a.xml", "/proj/"));
        assert!(is_under("C:\\proj\\a.xml", "C:\\proj"));
        assert!(is_under("/proj", "/proj"));
        assert!(!is_under("/proj-x/a.xml", "/proj"));
    }

    #[test]
    fn a_file_naming_many_mappers_looks_up_a_few() {
        let host = MockHost::install();
        let searches = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = searches.clone();
        host.on_search(move |_, _| {
            count.set(count.get() + 1);
            Ok(TextSearch { matches: Vec::new(), limit_hit: false })
        });
        let refs: String = (0..200).map(|n| format!("  <include refid=\"ns{n}.x\"/>\n")).collect();
        let text = format!("<mapper namespace=\"a.Self\">\n{refs}</mapper>\n");
        let xml = doc("/project/src/m.xml", "xml", &text);
        assert!(Navigator::default().line_markers(&xml).is_empty());
        assert_eq!(searches.get(), MAX_OTHER_MAPPERS);
    }

    // --- repositories ----------------------------------------------------

    /// A repository that names its statement through the helper.
    const REPOSITORY_JAVA: &str = concat!(
        "package cn.com.uccb.isp.repository;\n",
        "\n",
        "import com.dcits.cisp.entity.IspSignBusiInfo;\n",
        "\n",
        "public class IspSignBusiInfoRepository {\n",
        "    private DaoSupport daoSupport;\n",
        "\n",
        "    public void updateAfairByPkNo(IspSignBusiInfo info) {\n",
        "        daoSupport.update(IspSignBusiInfo.class.getName().concat(\".updateByPkNo\"), info);\n",
        "    }\n",
        "}\n"
    );

    /// The class that calls the repository.
    const STEP_JAVA: &str = concat!(
        "package cn.com.uccb.isp.batch.step;\n",
        "\n",
        "import com.dcits.cisp.entity.IspSignBusiInfo;\n",
        "import cn.com.uccb.isp.repository.IspSignBusiInfoRepository;\n",
        "\n",
        "public class IspOrgRevamegMigrateStep {\n",
        "    private IspSignBusiInfoRepository ispSignBusiInfoRepository;\n",
        "    private IspSignBusiInfo info;\n",
        "\n",
        "    public void migrate() {\n",
        "        ispSignBusiInfoRepository.updateAfairByPkNo(info);\n",
        "    }\n",
        "}\n"
    );

    /// The batch module's mapper: the same namespace, without the statement.
    const STUB_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<mapper namespace=\"com.dcits.cisp.entity.IspSignBusiInfo\">\n",
        "  <select id=\"selectByPk\" resultType=\"IspSignBusiInfo\">\n",
        "    select * from isp_sign_busi_info where id = #{id}\n",
        "  </select>\n",
        "</mapper>\n"
    );

    /// The business module's mapper: it holds the statement.
    const BUSINESS_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<mapper namespace=\"com.dcits.cisp.entity.IspSignBusiInfo\">\n",
        "  <update id=\"updateByPkNo\">\n",
        "    update isp_sign_busi_info set biz_no = #{bizNo} where id = #{id}\n",
        "  </update>\n",
        "</mapper>\n"
    );

    const STEP_PATH: &str =
        "/project/uccb-isp-application-batch/src/main/java/cn/com/uccb/isp/batch/step/IspOrgRevamegMigrateStep.java";
    const REPOSITORY_PATH: &str = "/project/uccb-isp-application-business/src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java";
    const STUB_XML_PATH: &str =
        "/project/uccb-isp-application-batch/src/main/resources/mapper/IspSignBusiInfoMapper.xml";
    const BUSINESS_XML_PATH: &str =
        "/project/uccb-isp-application-business/src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml";

    /// A project with a repository, a caller and two XML files of the same
    /// namespace: the batch module's stub and the business module's full one.
    fn repository_setup() -> MockHost {
        repository_setup_with(&[])
    }

    /// The same project with more files.
    fn repository_setup_with(extra: &[(&'static str, &'static str)]) -> MockHost {
        let host = MockHost::install();
        host.add_file(
            "uccb-isp-application-batch/src/main/java/cn/com/uccb/isp/batch/step/IspOrgRevamegMigrateStep.java",
            STEP_JAVA,
        );
        host.add_file(
            "uccb-isp-application-business/src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java",
            REPOSITORY_JAVA,
        );
        host.add_file("uccb-isp-application-batch/src/main/resources/mapper/IspSignBusiInfoMapper.xml", STUB_XML);
        host.add_file(
            "uccb-isp-application-business/src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml",
            BUSINESS_XML,
        );
        for (path, text) in extra {
            host.add_file(path, text);
        }
        host.add_file("pom.xml", "<project/>");
        let mut files: Vec<(&str, &str)> = vec![
            (STEP_PATH, STEP_JAVA),
            (REPOSITORY_PATH, REPOSITORY_JAVA),
            (STUB_XML_PATH, STUB_XML),
            (BUSINESS_XML_PATH, BUSINESS_XML),
        ];
        files.extend(extra.iter().copied());
        host.on_search(move |query, _| {
            let mut matches = Vec::new();
            let found: Vec<(&str, &str)> = if query.include.first().map(String::as_str) == Some("**/*.xml") {
                // The namespace search: the files that name the namespace.
                let namespace = query.pattern.split(r#"["']"#).nth(1).unwrap_or_default().replace('\\', "");
                files
                    .iter()
                    .copied()
                    .filter(|(path, _)| path.ends_with(".xml"))
                    .filter(|(_, text)| text.contains(&format!("namespace=\"{namespace}\"")))
                    .collect()
            } else {
                // The statement search: the files that spell the id.
                let ids = searched_ids(&query.pattern);
                files
                    .iter()
                    .copied()
                    .filter(|(path, _)| path.ends_with(".java"))
                    .filter(|(_, text)| text.lines().any(|line| ids.iter().any(|id| line.contains(id))))
                    .collect()
            };
            for (path, text) in found {
                let line =
                    text.lines().position(|l| l.contains("updateByPkNo") || l.contains("namespace=")).unwrap_or(0);
                matches.push(TextMatch {
                    location: Location {
                        path: path.into(),
                        range: Range::new(Position::new(line as u32, 0), Position::new(line as u32, 0)),
                    },
                    line: String::new(),
                });
            }
            Ok(TextSearch { matches, limit_hit: false })
        });
        host
    }

    /// The column of `needle` in the line `line` of `text`.
    fn column(text: &str, line: u32, needle: &str) -> u32 {
        text.lines().nth(line as usize).and_then(|l| l.find(needle)).expect("the needle is there") as u32
    }

    /// The ids a statement-search pattern asks for, with its regex syntax
    /// (`\.(?:id1|id2)"`) stripped.
    fn searched_ids(pattern: &str) -> Vec<String> {
        pattern
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// The call on the repository jumps to the XML that holds the statement:
    /// the business module's mapper, not the batch module's stub of the same
    /// namespace.
    #[test]
    fn navigates_repository_statement() {
        let _host = repository_setup();
        let mut n = Navigator::default();
        let step = doc(STEP_PATH, "java", STEP_JAVA);
        let at = Position::new(10, column(STEP_JAVA, 10, "updateAfairByPkNo"));
        let to = n.definition(&step, at);
        assert_eq!(to.len(), 1, "the call site jumps to the statement's XML");
        assert!(to[0].path.ends_with("IspSignBusiInfoMapper_ext.xml"), "{:?}", to[0].path);
        assert_eq!(to[0].range.start, Position::new(2, column(BUSINESS_XML, 2, "updateByPkNo")));
    }

    /// The repository method and the call on it both mark their line.
    #[test]
    fn marks_repository_methods_and_calls() {
        let _host = repository_setup();
        let mut n = Navigator::default();
        let markers = n.line_markers(&doc(REPOSITORY_PATH, "java", REPOSITORY_JAVA));
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert_eq!(markers[0].line, 7, "the method that names the statement");
        assert_eq!(markers[0].tooltip, "Go to IspSignBusiInfoMapper_ext.xml: updateByPkNo");

        let markers = n.line_markers(&doc(STEP_PATH, "java", STEP_JAVA));
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert_eq!(markers[0].line, 10, "the call on the repository method");
    }

    /// The XML statement jumps back to the repository method that names it.
    #[test]
    fn navigates_from_xml_to_repository_method() {
        let _host = repository_setup();
        let mut n = Navigator::default();
        let xml = doc(BUSINESS_XML_PATH, "xml", BUSINESS_XML);
        let at = Position::new(2, column(BUSINESS_XML, 2, "updateByPkNo"));
        let to = n.definition(&xml, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("IspSignBusiInfoRepository.java"), "{:?}", to[0].path);
        assert_eq!(to[0].range.start, Position::new(7, column(REPOSITORY_JAVA, 7, "updateAfairByPkNo")));
    }

    /// Two XML files holding the statement are both the candidates: the host
    /// picks the one the user wants.
    #[test]
    fn several_xml_files_holding_the_statement_are_the_candidates() {
        const FULL_XML: &str = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<mapper namespace=\"com.dcits.cisp.entity.IspSignBusiInfo\">\n",
            "  <update id=\"updateByPkNo\">\n",
            "    update isp_sign_busi_info set biz_no = #{bizNo} where id = #{id}\n",
            "  </update>\n",
            "</mapper>\n"
        );
        let _host = repository_setup_with(&[(
            "/project/other/src/main/resources/mapper/IspSignBusiInfoMapper_full.xml",
            FULL_XML,
        )]);
        let mut n = Navigator::default();
        let step = doc(STEP_PATH, "java", STEP_JAVA);
        let at = Position::new(10, column(STEP_JAVA, 10, "updateAfairByPkNo"));
        let to = n.definition(&step, at);
        let mut paths: Vec<&str> = to.iter().map(|l| l.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "/project/other/src/main/resources/mapper/IspSignBusiInfoMapper_full.xml",
                "/project/uccb-isp-application-business/src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml"
            ]
        );
    }

    /// A call whose repository source is not in the project resolves to
    /// nothing: the statement is unknown, not guessed.
    #[test]
    fn a_call_without_the_repository_source_resolves_to_nothing() {
        let host = MockHost::install();
        host.add_file("src/main/java/cn/com/uccb/isp/batch/step/IspOrgRevamegMigrateStep.java", STEP_JAVA);
        host.add_file("pom.xml", "<project/>");
        host.on_search(|_, _| Ok(TextSearch { matches: Vec::new(), limit_hit: false }));
        let mut n = Navigator::default();
        let step = doc(STEP_PATH, "java", STEP_JAVA);
        let at = Position::new(10, column(STEP_JAVA, 10, "updateAfairByPkNo"));
        assert!(n.definition(&step, at).is_empty());
    }

    /// A mapper interface without the method the XML holds.
    const MAPPER_WITHOUT_METHOD: &str =
        concat!("package com.acme;\n", "\n", "public interface UserMapper {\n", "    int count();\n", "}\n");

    const MAPPER_XML: &str = concat!(
        "<?xml version=\"1.0\"?>\n",
        "<mapper namespace=\"com.acme.UserMapper\">\n",
        "  <select id=\"findById\" resultType=\"User\">\n",
        "    select * from users where id = #{id}\n",
        "  </select>\n",
        "</mapper>\n"
    );

    /// A repository that names the mapper's statement.
    const ORDER_REPOSITORY: &str = concat!(
        "package com.acme;\n",
        "\n",
        "public class OrderRepository {\n",
        "    private DaoSupport daoSupport;\n",
        "\n",
        "    public void load(Long id) {\n",
        "        daoSupport.update(\"com.acme.UserMapper.findById\", id);\n",
        "    }\n",
        "}\n"
    );

    /// A statement the mapper interface has no method for is found through
    /// the repository method that names it.
    #[test]
    fn a_repository_method_is_found_when_the_mapper_has_no_method() {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", MAPPER_WITHOUT_METHOD);
        host.add_file("src/main/java/com/acme/OrderRepository.java", ORDER_REPOSITORY);
        add_mapper_with(
            &host,
            "src/main/resources/mapper/UserMapper.xml",
            MAPPER_XML,
            &[("src/main/java/com/acme/OrderRepository.java", ORDER_REPOSITORY)],
        );
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", MAPPER_XML);
        let at = Position::new(2, column(MAPPER_XML, 2, "findById"));
        let to = n.definition(&xml, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("OrderRepository.java"), "{:?}", to[0].path);
        assert_eq!(to[0].range.start, Position::new(5, column(ORDER_REPOSITORY, 5, "load")));
    }

    /// A search that was cut short is not kept: the next lookup asks again
    /// instead of reusing an answer that missed the repository.
    #[test]
    fn an_incomplete_search_is_not_kept() {
        let searches = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = searches.clone();
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", MAPPER_WITHOUT_METHOD);
        host.add_file("src/main/java/com/acme/OrderRepository.java", ORDER_REPOSITORY);
        host.add_file("src/main/resources/mapper/UserMapper.xml", MAPPER_XML);
        host.add_file("pom.xml", "<project/>");
        host.on_search(move |query, _| {
            let mut matches = Vec::new();
            if query.include.first().map(String::as_str) == Some("**/*.java") {
                // The first search is cut short before the repository is
                // reached; the second one finds it.
                let first = count.get() == 0;
                count.set(count.get() + 1);
                if first {
                    return Ok(TextSearch { matches, limit_hit: true });
                }
                matches.push(TextMatch {
                    location: Location {
                        path: "/project/src/main/java/com/acme/OrderRepository.java".into(),
                        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
                    },
                    line: String::new(),
                });
                return Ok(TextSearch { matches, limit_hit: false });
            }
            // The namespace search finds the mapper XML.
            matches.push(TextMatch {
                location: Location {
                    path: "/project/src/main/resources/mapper/UserMapper.xml".into(),
                    range: Range::new(Position::new(1, 0), Position::new(1, 0)),
                },
                line: String::new(),
            });
            Ok(TextSearch { matches, limit_hit: false })
        });
        let mut n = Navigator::default();
        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", MAPPER_XML);
        let at = Position::new(2, column(MAPPER_XML, 2, "findById"));
        // The cut short search finds nothing.
        assert!(n.definition(&xml, at).is_empty());
        // The next lookup asks again and finds the repository.
        let to = n.definition(&xml, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("OrderRepository.java"), "{:?}", to[0].path);
    }

    /// The same repository name in another package, naming another statement.
    const REPOSITORY_JAVA_A: &str = concat!(
        "package a;\n",
        "\n",
        "import com.dcits.cisp.entity.IspSignBusiInfo;\n",
        "\n",
        "public class IspSignBusiInfoRepository {\n",
        "    private DaoSupport daoSupport;\n",
        "\n",
        "    public void updateAfairByPkNo(IspSignBusiInfo info) {\n",
        "        daoSupport.update(IspSignBusiInfo.class.getName().concat(\".updateByPkNoOther\"), info);\n",
        "    }\n",
        "}\n"
    );

    /// The repository the caller imports.
    const REPOSITORY_JAVA_B: &str = concat!(
        "package b;\n",
        "\n",
        "import com.dcits.cisp.entity.IspSignBusiInfo;\n",
        "\n",
        "public class IspSignBusiInfoRepository {\n",
        "    private DaoSupport daoSupport;\n",
        "\n",
        "    public void updateAfairByPkNo(IspSignBusiInfo info) {\n",
        "        daoSupport.update(IspSignBusiInfo.class.getName().concat(\".updateByPkNo\"), info);\n",
        "    }\n",
        "}\n"
    );

    /// The caller that imports the repository of another package.
    const STEP_JAVA_B: &str = concat!(
        "package cn.com.uccb.isp.batch.step;\n",
        "\n",
        "import com.dcits.cisp.entity.IspSignBusiInfo;\n",
        "import b.IspSignBusiInfoRepository;\n",
        "\n",
        "public class IspOrgRevamegMigrateStep {\n",
        "    private IspSignBusiInfoRepository ispSignBusiInfoRepository;\n",
        "    private IspSignBusiInfo info;\n",
        "\n",
        "    public void migrate() {\n",
        "        ispSignBusiInfoRepository.updateAfairByPkNo(info);\n",
        "    }\n",
        "}\n"
    );

    /// The same name in two packages: the caller's import says which one it
    /// is, and the other one is not the repository.
    #[test]
    fn a_duplicate_simple_name_in_another_package_is_not_the_repository() {
        let host = MockHost::install();
        host.add_file("src/main/java/a/IspSignBusiInfoRepository.java", REPOSITORY_JAVA_A);
        host.add_file("src/main/java/b/IspSignBusiInfoRepository.java", REPOSITORY_JAVA_B);
        host.add_file("src/main/java/cn/com/uccb/isp/batch/step/IspOrgRevamegMigrateStep.java", STEP_JAVA_B);
        host.add_file("src/main/resources/mapper/IspSignBusiInfoMapper.xml", STUB_XML);
        host.add_file("src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml", BUSINESS_XML);
        host.add_file("pom.xml", "<project/>");
        let files: Vec<(&str, &str)> = vec![
            ("/project/src/main/java/a/IspSignBusiInfoRepository.java", REPOSITORY_JAVA_A),
            ("/project/src/main/java/b/IspSignBusiInfoRepository.java", REPOSITORY_JAVA_B),
            ("/project/src/main/java/cn/com/uccb/isp/batch/step/IspOrgRevamegMigrateStep.java", STEP_JAVA_B),
            ("/project/src/main/resources/mapper/IspSignBusiInfoMapper.xml", STUB_XML),
            ("/project/src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml", BUSINESS_XML),
        ];
        host.on_search(move |query, _| {
            let namespace = query.pattern.split(r#"["']"#).nth(1).unwrap_or_default().replace('\\', "");
            let mut matches = Vec::new();
            for (path, text) in &files {
                let Some(line) = text.lines().position(|l| l.contains(&format!("namespace=\"{namespace}\""))) else {
                    continue;
                };
                matches.push(TextMatch {
                    location: Location {
                        path: (*path).into(),
                        range: Range::new(Position::new(line as u32, 0), Position::new(line as u32, 0)),
                    },
                    line: String::new(),
                });
            }
            Ok(TextSearch { matches, limit_hit: false })
        });
        let mut n = Navigator::default();
        let step =
            doc("/project/src/main/java/cn/com/uccb/isp/batch/step/IspOrgRevamegMigrateStep.java", "java", STEP_JAVA_B);
        let at = Position::new(10, column(STEP_JAVA_B, 10, "updateAfairByPkNo"));
        let to = n.definition(&step, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("IspSignBusiInfoMapper_ext.xml"), "{:?}", to[0].path);
    }

    /// Another mapper's XML: it names the namespace in a comment, so the
    /// host's search finds the entry, but the statement it holds belongs to
    /// another mapper.
    const OTHER_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!-- <mapper namespace=\"com.dcits.cisp.entity.IspSignBusiInfo\"> -->\n",
        "<mapper namespace=\"com.dcits.cisp.entity.OtherMapper\">\n",
        "  <update id=\"updateByPkNo\">\n",
        "    update other set biz_no = #{bizNo} where id = #{id}\n",
        "  </update>\n",
        "</mapper>\n"
    );

    /// The statement the project's XML does not hold is in a dependency jar:
    /// the host's classpath index finds it.
    #[test]
    fn classpath_query_finds_the_statement_in_a_dependency_jar() {
        let host = MockHost::install();
        host.add_file(
            "uccb-isp-application-batch/src/main/java/cn/com/uccb/isp/batch/step/IspOrgRevamegMigrateStep.java",
            STEP_JAVA,
        );
        host.add_file(
            "uccb-isp-application-business/src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java",
            REPOSITORY_JAVA,
        );
        // The project's XML holds the namespace, but not the statement.
        host.add_file("uccb-isp-application-batch/src/main/resources/mapper/IspSignBusiInfoMapper.xml", STUB_XML);
        host.add_file("pom.xml", "<project/>");
        let files: Vec<(&'static str, &'static str)> =
            vec![(STEP_PATH, STEP_JAVA), (REPOSITORY_PATH, REPOSITORY_JAVA), (STUB_XML_PATH, STUB_XML)];
        host.on_search(move |query, _| {
            let mut matches = Vec::new();
            let found: Vec<(&str, &str)> = if query.include.first().map(String::as_str) == Some("**/*.xml") {
                // The namespace search: the files that name the namespace.
                let namespace = query.pattern.split(r#"["']"#).nth(1).unwrap_or_default().replace('\\', "");
                files
                    .iter()
                    .copied()
                    .filter(|(path, _)| path.ends_with(".xml"))
                    .filter(|(_, text)| text.contains(&format!("namespace=\"{namespace}\"")))
                    .collect()
            } else {
                // The statement search: the files that spell the id.
                let ids = searched_ids(&query.pattern);
                files
                    .iter()
                    .copied()
                    .filter(|(path, _)| path.ends_with(".java"))
                    .filter(|(_, text)| text.lines().any(|line| ids.iter().any(|id| line.contains(id))))
                    .collect()
            };
            for (path, text) in found {
                let line =
                    text.lines().position(|l| l.contains("updateByPkNo") || l.contains("namespace=")).unwrap_or(0);
                matches.push(TextMatch {
                    location: Location {
                        path: path.into(),
                        range: Range::new(Position::new(line as u32, 0), Position::new(line as u32, 0)),
                    },
                    line: String::new(),
                });
            }
            Ok(TextSearch { matches, limit_hit: false })
        });
        // The jar holds the statement the project's XML misses.
        host.set_dependency_artifacts(vec![
            BuildArtifact { path: "/m2/mapper.jar".into(), stamp: "1:100".into() },
            BuildArtifact { path: "/m2/other.jar".into(), stamp: "1:100".into() },
        ]);
        host.set_artifact_entries(vec![
            ArtifactEntry {
                artifact_path: "/m2/mapper.jar".into(),
                entry_path: "mapper/IspSignBusiInfoMapper.xml".into(),
                text: Some(BUSINESS_XML.into()),
            },
            ArtifactEntry {
                artifact_path: "/m2/other.jar".into(),
                entry_path: "mapper/OtherMapper.xml".into(),
                text: Some(OTHER_XML.into()),
            },
        ]);
        host.on_classpath_search(|query, _| {
            // The host answers the entries of the jars whose text matches.
            assert!(query.regex, "{query:?}");
            assert!(query.pattern.contains(&escape_pattern("com.dcits.cisp.entity.IspSignBusiInfo")), "{query:?}");
            assert!(!query.pattern.contains(&escape_pattern("updateByPkNo")), "{query:?}");
            let mut matches = Vec::new();
            for (artifact, entry, text) in [
                ("/m2/mapper.jar", "mapper/IspSignBusiInfoMapper.xml", BUSINESS_XML),
                ("/m2/other.jar", "mapper/OtherMapper.xml", OTHER_XML),
            ] {
                for (line, row) in text.lines().enumerate() {
                    if row.contains("namespace=\"com.dcits.cisp.entity.IspSignBusiInfo\"") {
                        matches.push(TextMatch {
                            location: Location {
                                path: format!("{artifact}!/{entry}"),
                                range: Range::new(Position::new(line as u32, 0), Position::new(line as u32, 0)),
                            },
                            line: String::new(),
                        });
                    }
                }
            }
            Ok(TextSearch { matches, limit_hit: false })
        });

        // The host's index answers the entry that holds the statement.
        let project = host::projects().unwrap().remove(0);
        let found =
            Navigator::classpath_xml_for_statement(&project, "com.dcits.cisp.entity.IspSignBusiInfo", "updateByPkNo");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "/m2/mapper.jar!/mapper/IspSignBusiInfoMapper.xml");
        assert_eq!(found[0].2, parse_xml(BUSINESS_XML).statements[0].range);

        // The call on the repository jumps to the statement of the jar.
        let mut n = Navigator::default();
        let step = doc(STEP_PATH, "java", STEP_JAVA);
        let at = Position::new(10, column(STEP_JAVA, 10, "updateAfairByPkNo"));
        let to = n.definition(&step, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert_eq!(to[0].path, "/m2/mapper.jar!/mapper/IspSignBusiInfoMapper.xml");
        assert_eq!(to[0].range.start, Position::new(2, column(BUSINESS_XML, 2, "updateByPkNo")));
    }

    /// The project's XML holds the statement: the classpath is not asked.
    #[test]
    fn classpath_query_is_not_asked_when_the_project_holds_the_statement() {
        let host = repository_setup();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = calls.clone();
        host.on_classpath_search(move |_, _| {
            count.set(count.get() + 1);
            Ok(TextSearch { matches: Vec::new(), limit_hit: false })
        });
        let mut n = Navigator::default();
        let step = doc(STEP_PATH, "java", STEP_JAVA);
        let at = Position::new(10, column(STEP_JAVA, 10, "updateAfairByPkNo"));
        let to = n.definition(&step, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("IspSignBusiInfoMapper_ext.xml"), "{:?}", to[0].path);
        assert_eq!(calls.get(), 0, "the project XML holds the statement: the classpath is not asked");
    }

    /// A classpath search the host cut short is logged: the answer is not
    /// the whole classpath.
    #[test]
    fn classpath_query_logs_a_classpath_that_was_not_searched_completely() {
        let host = MockHost::install();
        host.set_dependency_artifacts(vec![BuildArtifact { path: "/m2/mapper.jar".into(), stamp: "1:100".into() }]);
        host.set_artifact_entries(vec![ArtifactEntry {
            artifact_path: "/m2/mapper.jar".into(),
            entry_path: "mapper/IspSignBusiInfoMapper.xml".into(),
            text: Some(BUSINESS_XML.into()),
        }]);
        host.on_classpath_search(|_, _| Ok(TextSearch { matches: Vec::new(), limit_hit: true }));
        let project = host::projects().unwrap().remove(0);
        let found =
            Navigator::classpath_xml_for_statement(&project, "com.dcits.cisp.entity.IspSignBusiInfo", "updateByPkNo");
        assert!(found.is_empty(), "{found:?}");
        assert!(
            host.logs().iter().any(|(_, message)| message.contains("not searched completely")),
            "{:?}",
            host.logs()
        );
    }

    /// The mapper XML of a dependency jar.
    const JAR_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<mapper namespace=\"com.acme.UserMapper\">\n",
        "  <select id=\"selectById\" resultType=\"User\">\n",
        "    select * from users where id = #{id}\n",
        "  </select>\n",
        "</mapper>\n"
    );

    /// The mapper XML of a dependency jar whose namespace is an entity: its
    /// statements are the repository's, not the entity's methods.
    const ENTITY_JAR_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<mapper namespace=\"com.dcits.cisp.entity.IspSignBusiInfo\">\n",
        "  <update id=\"updateByPkNo\">\n",
        "    update isp_sign_busi_info set biz_no = #{bizNo} where id = #{id}\n",
        "  </update>\n",
        "</mapper>\n"
    );

    /// The mapper interface of the project.
    const MAPPER_JAVA: &str = concat!(
        "package com.acme;\n",
        "\n",
        "public interface UserMapper {\n",
        "    User selectById(Long id);\n",
        "}\n"
    );

    /// A mapper interface with two methods.
    const TWO_METHOD_JAVA: &str = concat!(
        "package com.acme;\n",
        "\n",
        "public interface AccountMapper {\n",
        "    Account selectById(Long id);\n",
        "\n",
        "    Account selectByName(String name);\n",
        "}\n"
    );

    /// The mapper XML of a dependency jar, with the two statements.
    const TWO_METHOD_JAR_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<mapper namespace=\"com.acme.AccountMapper\">\n",
        "  <select id=\"selectById\" resultType=\"Account\">\n",
        "    select * from accounts where id = #{id}\n",
        "  </select>\n",
        "  <select id=\"selectByName\" resultType=\"Account\">\n",
        "    select * from accounts where name = #{name}\n",
        "  </select>\n",
        "</mapper>\n"
    );

    /// The project's jars: the mapper XMLs of one, the mapper class of
    /// another. The host's index finds the entries naming the namespace;
    /// the counter counts the classpath queries the plugin makes.
    fn jar_setup(host: &MockHost) -> std::rc::Rc<std::cell::Cell<u32>> {
        host.set_dependency_artifacts(vec![
            BuildArtifact { path: "/m2/mapper.jar".into(), stamp: "1:100".into() },
            BuildArtifact { path: "/m2/model.jar".into(), stamp: "1:100".into() },
        ]);
        host.set_artifact_entries(vec![
            ArtifactEntry {
                artifact_path: "/m2/mapper.jar".into(),
                entry_path: "mapper/UserMapper.xml".into(),
                text: Some(JAR_XML.into()),
            },
            ArtifactEntry {
                artifact_path: "/m2/mapper.jar".into(),
                entry_path: "mapper/AccountMapper.xml".into(),
                text: Some(TWO_METHOD_JAR_XML.into()),
            },
            ArtifactEntry {
                artifact_path: "/m2/model.jar".into(),
                entry_path: "com/acme/UserMapper.class".into(),
                text: None,
            },
        ]);
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = calls.clone();
        host.on_classpath_search(move |query, _| {
            count.set(count.get() + 1);
            let namespace = query.pattern.split(r#"["']"#).nth(1).unwrap_or_default().replace('\\', "");
            let mut matches = Vec::new();
            for (artifact, entry, text) in [
                ("/m2/mapper.jar", "mapper/UserMapper.xml", JAR_XML),
                ("/m2/mapper.jar", "mapper/AccountMapper.xml", TWO_METHOD_JAR_XML),
                ("/m2/mapper.jar", "mapper/IspSignBusiInfoMapper.xml", ENTITY_JAR_XML),
            ] {
                if !text.contains(&format!("namespace=\"{namespace}\"")) {
                    continue;
                }
                matches.push(TextMatch {
                    location: Location {
                        path: format!("{artifact}!/{entry}"),
                        range: Range::new(Position::new(1, 0), Position::new(1, 0)),
                    },
                    line: String::new(),
                });
            }
            Ok(TextSearch { matches, limit_hit: false })
        });
        calls
    }

    /// A mapper XML inside a dependency jar is navigated both ways: the
    /// project's mapper interface when the project holds it, the mapper
    /// class of a jar when it does not.
    #[test]
    fn navigates_jar_entries() {
        // The project holds the mapper interface: the jar's XML is the
        // target of the interface's method.
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", MAPPER_JAVA);
        host.add_file("pom.xml", "<project/>");
        jar_setup(&host);
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", MAPPER_JAVA);
        let markers = n.line_markers(&java);
        assert_eq!(markers.len(), 1, "{markers:?}");
        assert_eq!(markers[0].target.as_ref().unwrap().path, "/m2/mapper.jar!/mapper/UserMapper.xml");

        // The jar's XML jumps back to the interface's method.
        let jar = doc("/m2/mapper.jar!/mapper/UserMapper.xml", "xml", JAR_XML);
        let to = n.definition(&jar, Position::new(2, column(JAR_XML, 2, "selectById")));
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("UserMapper.java"), "{:?}", to[0].path);
        assert_eq!(to[0].range.start, Position::new(3, column(MAPPER_JAVA, 3, "selectById")));

        // The project holds no mapper interface: the mapper class of the jar
        // is the target.
        let host = MockHost::install();
        host.add_file("pom.xml", "<project/>");
        jar_setup(&host);
        let mut n = Navigator::default();
        let jar = doc("/m2/mapper.jar!/mapper/UserMapper.xml", "xml", JAR_XML);
        let to = n.definition(&jar, Position::new(2, column(JAR_XML, 2, "selectById")));
        assert_eq!(to.len(), 1, "{to:?}");
        assert_eq!(to[0].path, "/m2/model.jar!/com/acme/UserMapper.class");
    }

    /// An entity namespace without a project source has no target: its
    /// class is in the jar, but it is not the repository method the
    /// statement names.
    #[test]
    fn an_entity_namespace_without_a_project_source_has_no_target() {
        let host = MockHost::install();
        host.add_file("pom.xml", "<project/>");
        jar_setup(&host);
        // The entity's class is in the jar: the mapper class path is the
        // only thing that could name it, and it does not.
        host.set_artifact_entries(vec![ArtifactEntry {
            artifact_path: "/m2/model.jar".into(),
            entry_path: "com/dcits/cisp/entity/IspSignBusiInfo.class".into(),
            text: None,
        }]);
        let mut n = Navigator::default();
        let jar = doc("/m2/mapper.jar!/mapper/IspSignBusiInfoMapper.xml", "xml", ENTITY_JAR_XML);
        let at = Position::new(2, column(ENTITY_JAR_XML, 2, "updateByPkNo"));
        assert!(n.definition(&jar, at).is_empty(), "the entity class is not the repository's method");
    }

    /// Two jars holding the mapper class are both the candidates: the host
    /// picks the one the user wants.
    #[test]
    fn several_jars_holding_the_mapper_class_are_the_candidates() {
        let host = MockHost::install();
        host.add_file("pom.xml", "<project/>");
        host.set_dependency_artifacts(vec![
            BuildArtifact { path: "/m2/model.jar".into(), stamp: "1:100".into() },
            BuildArtifact { path: "/m2/other.jar".into(), stamp: "1:100".into() },
        ]);
        host.set_artifact_entries(vec![
            ArtifactEntry {
                artifact_path: "/m2/model.jar".into(),
                entry_path: "com/acme/UserMapper.class".into(),
                text: None,
            },
            ArtifactEntry {
                artifact_path: "/m2/other.jar".into(),
                entry_path: "com/acme/UserMapper.class".into(),
                text: None,
            },
        ]);
        let mut n = Navigator::default();
        let jar = doc("/m2/mapper.jar!/mapper/UserMapper.xml", "xml", JAR_XML);
        let to = n.definition(&jar, Position::new(2, column(JAR_XML, 2, "selectById")));
        let mut paths: Vec<&str> = to.iter().map(|l| l.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["/m2/model.jar!/com/acme/UserMapper.class", "/m2/other.jar!/com/acme/UserMapper.class"]);
    }

    /// The classpath is asked once for the interface, not once for each of
    /// its methods.
    #[test]
    fn the_classpath_is_asked_once_for_the_interface() {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/AccountMapper.java", TWO_METHOD_JAVA);
        host.add_file("pom.xml", "<project/>");
        let calls = jar_setup(&host);
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/AccountMapper.java", "java", TWO_METHOD_JAVA);
        let markers = n.line_markers(&java);
        assert_eq!(markers.len(), 2, "{markers:?}");
        for marker in &markers {
            assert_eq!(marker.target.as_ref().unwrap().path, "/m2/mapper.jar!/mapper/AccountMapper.xml");
        }
        assert_eq!(calls.get(), 1, "the classpath is asked once for the interface, not once per method");
    }

    /// The mapper interface is in another open project: the jar's XML finds
    /// it there, not only in the project the document belongs to.
    #[test]
    fn the_jar_xml_finds_the_interface_of_another_open_project() {
        let host = MockHost::install();
        host.add_project("/other");
        // The interface is only in the other project.
        host.add_file("/other/src/main/java/com/acme/UserMapper.java", MAPPER_JAVA);
        host.add_file("pom.xml", "<project/>");
        jar_setup(&host);
        let mut n = Navigator::default();
        let jar = doc("/m2/mapper.jar!/mapper/UserMapper.xml", "xml", JAR_XML);
        let to = n.definition(&jar, Position::new(2, column(JAR_XML, 2, "selectById")));
        assert_eq!(to.len(), 1, "{to:?}");
        assert_eq!(to[0].path, "/other/src/main/java/com/acme/UserMapper.java");
        assert_eq!(to[0].range.start, Position::new(3, column(MAPPER_JAVA, 3, "selectById")));
    }

    /// The project's XML whose interface is only in a jar: the mapper class
    /// of the jar is the target.
    #[test]
    fn a_project_xml_without_the_interface_reaches_the_jars_class() {
        let host = MockHost::install();
        host.add_file("src/main/resources/mapper/UserMapper.xml", JAR_XML);
        host.add_file("pom.xml", "<project/>");
        jar_setup(&host);
        let mut n = Navigator::default();
        let xml = doc("/project/src/main/resources/mapper/UserMapper.xml", "xml", JAR_XML);
        let to = n.definition(&xml, Position::new(2, column(JAR_XML, 2, "selectById")));
        assert_eq!(to.len(), 1, "{to:?}");
        assert_eq!(to[0].path, "/m2/model.jar!/com/acme/UserMapper.class");
    }

    /// The mapper XML of the business module is named with a suffix
    /// (`IspSignBusiInfoMapper_ext.xml`): the file names find it, so the
    /// project is not searched — the search reads every XML file of the
    /// project and outlasts an editor call's deadline in a large one.
    #[test]
    fn the_mapper_xml_named_with_a_suffix_is_found_without_a_search() {
        let host = MockHost::install();
        host.add_file(
            "uccb-isp-application-business/src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java",
            REPOSITORY_JAVA,
        );
        // The batch module's stub: the same namespace, without the statement.
        host.add_file("uccb-isp-application-batch/src/main/resources/mapper/IspSignBusiInfoMapper.xml", STUB_XML);
        // The business module's mapper: the statement, in a file named with a suffix.
        host.add_file(
            "uccb-isp-application-business/src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml",
            BUSINESS_XML,
        );
        host.add_file("pom.xml", "<project/>");
        let searches = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = searches.clone();
        host.on_search(move |query, _| {
            count.set(count.get() + 1);
            // The search would find the business module's mapper.
            let mut matches = Vec::new();
            if query.include.first().map(String::as_str) != Some("**/*.xml") {
                return Ok(TextSearch { matches, limit_hit: false });
            }
            let namespace = query.pattern.split(r#"["']"#).nth(1).unwrap_or_default().replace('\\', "");
            for (path, text) in [(BUSINESS_XML_PATH, BUSINESS_XML), (STUB_XML_PATH, STUB_XML)] {
                if !text.contains(&format!("namespace=\"{namespace}\"")) {
                    continue;
                }
                matches.push(TextMatch {
                    location: Location {
                        path: path.into(),
                        range: Range::new(Position::new(1, 0), Position::new(1, 0)),
                    },
                    line: String::new(),
                });
            }
            Ok(TextSearch { matches, limit_hit: false })
        });
        let mut n = Navigator::default();
        let repository = doc(REPOSITORY_PATH, "java", REPOSITORY_JAVA);
        let markers = n.line_markers(&repository);
        assert_eq!(markers.len(), 1, "{markers:?}");
        let target = markers[0].target.as_ref().unwrap();
        assert!(target.path.ends_with("IspSignBusiInfoMapper_ext.xml"), "{target:?}");
        assert_eq!(searches.get(), 0, "the file names find the XML: the project is not searched");
    }

    /// A repository with a hundred methods, each naming a statement, and the
    /// mapper XML with the hundred statements.
    fn hundred_methods() -> (String, String) {
        let mut java = String::from(concat!(
            "package cn.com.uccb.isp.repository;\n",
            "\n",
            "import com.dcits.cisp.entity.IspSignBusiInfo;\n",
            "\n",
            "public class IspSignBusiInfoRepository {\n",
            "    private DaoSupport daoSupport;\n",
            "\n"
        ));
        let mut xml = String::from(concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<mapper namespace=\"com.dcits.cisp.entity.IspSignBusiInfo\">\n"
        ));
        for i in 0..100 {
            java.push_str(&format!(
                "    public void update{i}(IspSignBusiInfo info) {{\n        \
                 daoSupport.update(IspSignBusiInfo.class.getName().concat(\".update{i}\"), info);\n    }}\n\n"
            ));
            xml.push_str(&format!("  <update id=\"update{i}\">\n    update t set a = 1\n  </update>\n"));
        }
        java.push_str("}\n");
        xml.push_str("</mapper>\n");
        (java, xml)
    }

    /// A repository with a hundred methods, each naming a statement: the
    /// mapper XML is found and read once, not once per method — a file with
    /// a hundred of them must not read the project's files a hundred times.
    #[test]
    fn a_hundred_repository_methods_read_the_mapper_xml_once() {
        let (java, xml) = hundred_methods();
        let host = MockHost::install();
        host.add_file("src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java", &java);
        host.add_file("src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml", &xml);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let path = "/project/src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java";
        let started = std::time::Instant::now();
        let markers = n.line_markers(&doc(path, "java", &java));
        eprintln!("the plugin's own work for a hundred methods: {:?}", started.elapsed());
        assert_eq!(markers.len(), 100, "every method names a statement");
        assert_eq!(n.host_calls.finds, 1, "the file names are asked once for the namespace");
        assert_eq!(n.host_calls.reads, 1, "the mapper XML is read once");
    }

    /// The line markers of a document are kept for its version: the editor
    /// asks for them again and again, and computing them resolves every
    /// statement of the file.
    #[test]
    fn the_line_markers_are_kept_for_the_document_version() {
        let (java, xml) = hundred_methods();
        let host = MockHost::install();
        host.add_file("src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java", &java);
        host.add_file("src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml", &xml);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let path = "/project/src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java";
        let document = doc(path, "java", &java);
        let markers = n.line_markers(&document);
        assert_eq!(markers.len(), 100, "{:?}", markers.len());
        assert_eq!(n.host_calls.statements, 100, "every statement is resolved once");
        // The same version: the markers are kept, nothing is resolved again.
        let again = n.line_markers(&document);
        assert_eq!(again.len(), 100, "{:?}", again.len());
        assert_eq!(n.host_calls.statements, 100, "the markers are kept for the version");
        // A new version is a new text: the markers are computed again.
        let mut newer = document.clone();
        newer.version += 1;
        let recomputed = n.line_markers(&newer);
        assert_eq!(recomputed.len(), 100, "{:?}", recomputed.len());
        assert_eq!(n.host_calls.statements, 200, "a new version is computed again");
    }

    /// The definition under the cursor resolves only that statement: a
    /// repository with a hundred methods must not resolve all of them to
    /// answer one.
    #[test]
    fn the_definition_resolves_only_the_statement_under_the_cursor() {
        let (java, xml) = hundred_methods();
        let host = MockHost::install();
        host.add_file("src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java", &java);
        host.add_file("src/main/resources/mapper/IspSignBusiInfoMapper_ext.xml", &xml);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let path = "/project/src/main/java/cn/com/uccb/isp/repository/IspSignBusiInfoRepository.java";
        let document = doc(path, "java", &java);
        // The definition of the fiftieth method.
        let line = java.lines().position(|l| l.contains("public void update49")).unwrap() as u32;
        let at = Position::new(line, column(&java, line, "update49"));
        let to = n.definition(&document, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("IspSignBusiInfoMapper_ext.xml"), "{to:?}");
        assert_eq!(
            n.host_calls.statements, 1,
            "only the statement under the cursor is resolved, not the hundred of the file"
        );
    }

    /// The parsed XML is kept for a short while: the file is not read again
    /// while the keep lasts, and it is read again when the keep is over.
    #[test]
    fn the_parsed_xml_is_kept_until_the_keep_is_over() {
        let host = MockHost::install();
        host.add_file("src/main/resources/mapper/UserMapper.xml", XML);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let project = host::projects().unwrap().remove(0);
        assert!(n.read_mapper(&project, "/project/src/main/resources/mapper/UserMapper.xml").is_some());
        assert_eq!(n.host_calls.reads, 1);
        // The keep lasts: the file is not read again.
        assert!(n.read_mapper(&project, "/project/src/main/resources/mapper/UserMapper.xml").is_some());
        assert_eq!(n.host_calls.reads, 1, "the keep spares the host a round trip");
        // The keep is over: the file is read again, and the new text is seen.
        std::thread::sleep(PARSED_XML_TTL + Duration::from_millis(10));
        let changed = XML.replace("findById", "findByKey");
        host.add_file("src/main/resources/mapper/UserMapper.xml", &changed);
        let xml = n.read_mapper(&project, "/project/src/main/resources/mapper/UserMapper.xml").unwrap();
        assert_eq!(n.host_calls.reads, 2, "the keep is over: the file is read again");
        let ids: Vec<&str> = xml.statements.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(ids, ["findByKey", "insert", ""]);
    }

    /// The editor's buffer is newer than the disk: the next call must see
    /// it. The disk's stamp does not change with an unsaved edit, so a parse
    /// kept by the stamp alone would answer with the old text.
    #[test]
    fn an_unsaved_edit_of_the_mapper_xml_is_seen() {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", JAVA);
        // The file on the disk holds the first statement only.
        let on_disk =
            XML.replace("  <insert id=\"insert\">\n    insert into users values (#{user})\n  </insert>\n", "");
        host.add_file("src/main/resources/mapper/UserMapper.xml", &on_disk);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", JAVA);
        let at = Position::new(7, column(JAVA, 7, "insert"));
        // The disk holds no statement for the method: nothing to jump to.
        assert!(n.definition(&java, at).is_empty());
        // The editor holds the statement: the next call must see it, even
        // though the disk did not change.
        host.open_editor("/project/src/main/resources/mapper/UserMapper.xml", "xml", XML, &[]);
        let to = n.definition(&java, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("UserMapper.xml"), "{to:?}");
        assert_eq!(to[0].range.start, parse_xml(XML).statements[1].range.start);
    }

    /// A mapper interface with one method, for the change of a statement id.
    const KEY_JAVA: &str = "package com.acme;\n\npublic interface UserMapper {\n    User findByKey(Long id);\n}\n";

    /// A saved change of the same length leaves the disk's stamp as it was:
    /// the plugin must still see the new id.
    #[test]
    fn a_saved_change_of_the_same_length_is_seen() {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", KEY_JAVA);
        // The disk holds the old id; it is as long as the new one.
        let on_disk = XML.replace("findById", "findByOld");
        host.add_file("src/main/resources/mapper/UserMapper.xml", &on_disk);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", KEY_JAVA);
        let at = Position::new(3, column(KEY_JAVA, 3, "findByKey"));
        // The disk holds no statement for the method: nothing to jump to.
        assert!(n.definition(&java, at).is_empty());
        // The file is saved with the new id: the next call must see it, even
        // though its size did not change.
        let saved = XML.replace("findById", "findByKey");
        host.add_file("src/main/resources/mapper/UserMapper.xml", &saved);
        let to = n.definition(&java, at);
        assert_eq!(to.len(), 1, "{to:?}");
        assert!(to[0].path.ends_with("UserMapper.xml"), "{to:?}");
    }

    /// The canonical mapper XML wins over a variant that sorts before it.
    #[test]
    fn the_canonical_mapper_xml_wins_over_an_earlier_variant() {
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/UserMapper.java", JAVA);
        host.add_file("src/main/resources/mapper/UserMapper.xml", XML);
        // The variant sorts before the canonical file and holds the same
        // namespace.
        host.add_file("src/main/resources/mapper/UserMapper-old.xml", XML);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/UserMapper.java", "java", JAVA);
        let markers = n.line_markers(&java);
        assert_eq!(markers.len(), 2, "{markers:?}");
        assert_eq!(
            markers[0].target.as_ref().unwrap().path,
            "/project/src/main/resources/mapper/UserMapper.xml",
            "the canonical file is the first candidate"
        );
    }

    /// An XML of the project answers on its own: the index of the jars is
    /// not asked, as its first query in a session loads that index.
    #[test]
    fn an_xml_of_the_project_does_not_ask_the_jar_index() {
        const ENTITY: &str = "package com.acme;\n\n@Data\npublic class Order {\n    private Long id;\n}\n";
        let host = MockHost::install();
        host.add_file("pom.xml", "<project/>");
        host.add_file("src/main/resources/mapper/OrderMapper.xml", "<mapper namespace=\"com.acme.Order\"/>");
        let saw = std::rc::Rc::new(std::cell::Cell::new(0));
        let counted = saw.clone();
        host.on_classpath_search(move |_, _| {
            counted.set(counted.get() + 1);
            Ok(TextSearch::default())
        });
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/Order.java", "java", ENTITY);
        assert_eq!(n.line_markers(&java).len(), 1);
        assert_eq!(saw.get(), 0, "the project's XML answered");
    }

    /// An empty answer of a class is asked again: the index of the jars may
    /// load after the first ask.
    #[test]
    fn an_entity_asked_again_finds_an_xml_added_meanwhile() {
        const ENTITY: &str = "package com.acme;\n\n@Data\npublic class Later {\n    private Long id;\n}\n";
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/Later.java", ENTITY);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/Later.java", "java", ENTITY);
        assert!(n.line_markers(&java).is_empty());
        host.add_file(
            "src/main/resources/mapper/LaterMapper.xml",
            "<mapper namespace=\"com.acme.Later\"><select id=\"a\">x</select></mapper>",
        );
        let markers = n.line_markers(&java);
        assert_eq!(markers.len(), 1, "{markers:?}");
    }

    /// An entity class finds every XML whose namespace is its name, also when
    /// the class comes from a dependency jar.
    #[test]
    fn an_entity_class_finds_the_xmls_naming_it() {
        const ENTITY: &str = "package com.acme;\n\n@Data\npublic class Order {\n    private Long id;\n}\n";
        const ENTITY_XML: &str = "<mapper namespace=\"com.acme.Order\">\n  <select id=\"findById\">select 1</select>\n</mapper>\n";
        const OTHER_XML: &str = "<mapper namespace=\"com.acme.OrderDto\">\n  <select id=\"findById\">select 1</select>\n</mapper>\n";
        let host = MockHost::install();
        host.add_file("src/main/java/com/acme/Order.java", ENTITY);
        host.add_file("src/main/resources/mapper/OrderMapper.xml", ENTITY_XML);
        host.add_file("src/main/resources/mapper/OrderMapper2.xml", ENTITY_XML);
        // Named after the class, but the namespace is another type's.
        host.add_file("src/main/resources/mapper/OrderDtoMapper.xml", OTHER_XML);
        host.add_file("pom.xml", "<project/>");
        let mut n = Navigator::default();
        let java = doc("/project/src/main/java/com/acme/Order.java", "java", ENTITY);
        let markers = n.line_markers(&java);
        let mut tooltips: Vec<&str> = markers.iter().map(|m| m.tooltip.as_str()).collect();
        tooltips.sort();
        assert_eq!(tooltips, ["Go to OrderMapper.xml", "Go to OrderMapper2.xml"], "{markers:?}");
        assert_eq!(markers[0].line, 3, "the class declaration");
        // The class of a dependency jar: the open project answers for it.
        let jar = doc("/home/me/.m2/order.jar!/com/acme/Order.java", "java", ENTITY);
        let markers = n.line_markers(&jar);
        assert_eq!(markers.len(), 2, "{markers:?}");
    }
}
