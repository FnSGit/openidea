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

use crate::classpath_index::ClasspathIndex;
use openidea_plugin::providers::{CompletionItem, CompletionKind, Document, LineMarker, Providers};
use openidea_plugin::text::{offset, position};
use openidea_plugin::{
    Context, Error, Event, EventKind, Invocation, Location, LogLevel, Plugin, Position, Project, Range, TextQuery,
    host, register_plugin,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub mod classpath_index;
pub mod java_repository;

/// How long a namespace without an XML file is not looked up again.
const INDEX_TTL: Duration = Duration::from_secs(30);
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
const STATEMENTS: [&str; 4] = ["select", "insert", "update", "delete"];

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
/// SQL strings: `method` indexes `MapperJava::methods`, `strings` covers the
/// SQL string literals, each `Named` in `params` covers one whole `#{…}` /
/// `${…}` match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationSql {
    pub method: usize,
    pub strings: Vec<Range>,
    pub params: Vec<Named>,
}

/// `@ResultMap("…")` on one method: `method` indexes `MapperJava::methods`,
/// `name` covers the id string (quotes excluded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultMapRef {
    pub method: usize,
    pub name: Named,
}

/// A Java interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MapperJava {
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
pub fn parse_java(text: &str) -> MapperJava {
    let package =
        text.lines().find_map(|l| l.trim().strip_prefix("package ").map(|p| p.trim_end_matches(';').trim().to_owned()));
    let Some(i) = text.find("interface ") else { return MapperJava::default() };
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
    MapperJava { name, decl, methods, annotation_sql, result_refs, result_ids }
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

/// The repository methods naming a statement: the method's name and where it
/// is declared.
type RepoMethods = Vec<(String, Location)>;

#[derive(Default)]
pub struct Navigator {
    /// project root → namespace → (when it was looked up, the XML mapping it, if any).
    xml_index: BTreeMap<String, BTreeMap<String, (Instant, Option<String>)>>,
    /// Other mappers looked up for the file being linked (see [`MAX_OTHER_MAPPERS`]).
    other_mappers: BTreeSet<String>,
    /// project root → namespace → the project's XML files the namespace
    /// search finds (the ones that may hold the namespace).
    xml_candidates: BTreeMap<String, BTreeMap<String, (Instant, Vec<String>)>>,
    /// project root → statement key → the repository methods naming it.
    repo_methods: BTreeMap<String, BTreeMap<String, (Instant, RepoMethods)>>,
    /// The mapper XMLs of the projects' dependency jars: the events build
    /// it, the providers only read it.
    index: ClasspathIndex,
    /// The projects whose classpath is being indexed: a project is indexed
    /// once, however many events name it.
    indexing: BTreeSet<String>,
}

impl Navigator {
    /// The XML mapping `namespace`: the cached path while it still maps it
    /// (reading it tells), else the XML named like the interface
    /// (`UserMapper.xml`, which the project index answers), else a search for
    /// its `namespace="…"`. The search reads the project's XML files and can
    /// outlast an editor call's deadline in a large project, so it is the last
    /// resort, and only a miss is looked up again after [`INDEX_TTL`].
    fn xml_for(&mut self, project: &Project, namespace: &str) -> Option<(String, MapperXml)> {
        let root = project.root().ok()?;
        let read = |path: &str| {
            let xml = parse_xml(&project.read_file(path).ok()?);
            xml.namespace.as_ref().is_some_and(|n| n.name == namespace).then_some(xml)
        };
        match self.xml_index.get(&root).and_then(|m| m.get(namespace)) {
            Some((_, Some(path))) => {
                if let Some(xml) = read(path) {
                    return Some((path.clone(), xml));
                }
            }
            Some((at, None)) if at.elapsed() < INDEX_TTL => return None,
            _ => {}
        }
        let simple = namespace.rsplit('.').next().unwrap_or(namespace);
        // A Java name only: anything else would be read as a glob.
        let named = if !simple.is_empty() && simple.chars().all(ident) {
            project.find_files(&format!("**/{simple}.xml"), MAX_MAPPERS).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut hit = named.into_iter().find_map(|path| {
            let xml = read(&path)?;
            Some((path, xml))
        });
        if hit.is_none() {
            let found = project.search_text(&namespace_query(namespace), MAX_MAPPERS).ok()?;
            let mut paths: Vec<&str> = found.matches.iter().map(|m| m.location.path.as_str()).collect();
            paths.dedup();
            hit = paths.into_iter().find_map(|path| Some((path.to_owned(), read(path)?)));
        }
        let index = self.xml_index.entry(root).or_default();
        if index.len() >= MAX_INDEXED {
            index.retain(|_, (at, _)| at.elapsed() < INDEX_TTL);
        }
        index.insert(namespace.to_owned(), (Instant::now(), hit.as_ref().map(|(path, _)| path.clone())));
        hit
    }

    /// The interface `namespace` names (`com.acme.UserMapper` → `**/com/acme/UserMapper.java`).
    fn java_for(project: &Project, namespace: &str) -> Option<(String, MapperJava)> {
        // A Java name only: anything else would be read as a glob.
        if namespace.is_empty() || !namespace.chars().all(|c| ident(c) || c == '.') {
            return None;
        }
        let rel = format!("**/{}.java", namespace.replace('.', "/"));
        let path = project.find_files(&rel, 1).ok()?.into_iter().next()?;
        let java = parse_java(&project.read_file(&path).ok()?);
        (java.name.as_deref() == Some(namespace)).then_some((path, java))
    }

    /// The project's XML files that hold the statement `id` of `namespace`:
    /// the file's path, its XML and the statement's range.
    ///
    /// The file named like the namespace's type is the fast path, and it is
    /// used when it holds the statement. Otherwise the namespace search
    /// finds the project's XML files and the ones holding the statement are
    /// the answer: a stub of the same namespace that misses the id is
    /// passed over.
    fn xml_for_statement(&mut self, project: &Project, namespace: &str, id: &str) -> Vec<(String, MapperXml, Range)> {
        let mut files: Vec<(String, MapperXml)> = Vec::new();
        let simple = namespace.rsplit('.').next().unwrap_or(namespace);
        // A Java name only: anything else would be read as a glob.
        if !simple.is_empty() && simple.chars().all(ident) {
            for path in project.find_files(&format!("**/{simple}.xml"), MAX_MAPPERS).unwrap_or_default() {
                if let Ok(text) = project.read_file(&path) {
                    files.push((path, parse_xml(&text)));
                }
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
                if let Ok(text) = project.read_file(&path) {
                    files.push((path, parse_xml(&text)));
                }
            }
        }
        files
            .into_iter()
            .filter(|(_, xml)| xml.namespace.as_ref().is_some_and(|n| n.name == namespace))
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
    fn repository_links(&mut self, doc: &Document) -> Vec<(Named, Location, String)> {
        let Some(project) = project_of(&doc.path) else { return Vec::new() };
        let mut out: Vec<(Named, Location, String)> = Vec::new();
        // The class's own methods: the statements they name.
        let class = java_repository::parse_class(&doc.text);
        for method in &class.methods {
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
        // One search for the ids that are not known yet.
        let pattern = missing.iter().map(|id| escape_pattern(id)).collect::<Vec<_>>().join("|");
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

    /// Pairs of (name in this document, target location) for `doc`.
    fn links(&mut self, doc: &Document) -> Vec<(Named, Location, String)> {
        let Some(project) = project_of(&doc.path) else { return Vec::new() };
        if doc.language == "xml" {
            let xml = parse_xml(&doc.text);
            let Some(ns) = xml.namespace.clone() else { return Vec::new() };
            let mut out = Vec::new();
            // `<mapper namespace>` → the interface; statement ids → methods.
            let interface = Self::java_for(&project, &ns.name);
            // The statements the interface has a method for: they are the
            // interface's own.
            let mut covered: BTreeSet<String> = BTreeSet::new();
            if let Some((path, java)) = &interface {
                let simple = ns.name.rsplit('.').next().unwrap_or(&ns.name).to_owned();
                if let Some(decl) = &java.decl {
                    out.push((
                        ns.clone(),
                        Location { path: path.clone(), range: decl.range },
                        format!("interface {simple}"),
                    ));
                }
                out.extend(xml.statements.iter().filter_map(|s| {
                    let (m, _) = java.methods.iter().find(|(m, _)| m.name == s.name)?;
                    let tip = format!("{simple}.{}()", m.name);
                    Some((s.clone(), Location { path: path.clone(), range: m.range }, tip))
                }));
                covered = java.methods.iter().map(|(m, _)| m.name.clone()).collect();
            }
            // resultMap / sql references resolve even when the interface is missing.
            self.other_mappers.clear();
            for r in xml.result_map_refs.iter().chain(xml.extends_refs.iter()) {
                if let Some(target) = self.anchor_target(&project, doc, &xml, &ns.name, &r.name, false) {
                    out.push((r.clone(), target, format!("resultMap {}", r.name)));
                }
            }
            for r in &xml.include_refs {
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
            let mut out = self.repository_links(doc);
            let java = parse_java(&doc.text);
            let Some(name) = java.name.clone() else { return out };
            let simple = name.rsplit('.').next().unwrap_or(&name).to_owned();
            // `@ResultMap("…")`: the `@Results(id = "…")` in this file when
            // present, else the XML mapper's `<resultMap>`. Needs no XML for
            // pure-annotation mappers.
            let xml = self.xml_for(&project, &name);
            for r in &java.result_refs {
                if let Some((method, def)) = java.result_ids.iter().find(|(_, d)| d.name == r.name.name) {
                    let (m, _) = &java.methods[*method];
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
            if let Some((path, xml)) = xml {
                let file = path.rsplit(['/', '\\']).next().unwrap_or(&path).to_owned();
                out.extend(java.methods.into_iter().filter_map(|(m, _)| {
                    let s = xml.statements.iter().find(|s| s.name == m.name)?;
                    Some((m, Location { path: path.clone(), range: s.range }, format!("{file}: {}", s.name)))
                }));
            }
            out
        }
    }

    /// Runs one step of the scan of the classpath of `project`.
    ///
    /// A step reads a few jars and returns: the event that started it
    /// returns promptly, and the next event continues the scan where this
    /// one stopped. The project stays marked as indexing until the scan is
    /// done, and the providers never wait for it: they only read the index
    /// it fills. `ctx` is the window the event came from: the index belongs
    /// to the project, not to the window.
    fn ensure_project_index(&mut self, project: &Project, _ctx: &Invocation) {
        let Ok(root) = project.root() else { return };
        let task = host::begin_task(&format!("MyBatis: index {root}"), true);
        match self.index.ensure_step(project, &task, false) {
            Ok(true) => {
                // The scan is done: the project is indexed.
                self.indexing.remove(&root);
            }
            Ok(false) => {
                // The scan continues with the next event.
                self.indexing.insert(root);
            }
            Err(Error::Cancelled) => {
                self.indexing.remove(&root);
            }
            Err(error) => {
                self.indexing.remove(&root);
                host::log(LogLevel::Warn, &format!("the classpath of {root} is not indexed: {error}"));
            }
        }
    }

    /// Checks the projects whose index was built: the schedule refreshes
    /// them, and only them.
    ///
    /// The projects in memory and the ones a previous session left in the
    /// storage are checked; the projects that were never used are not. The
    /// projects the events of this batch named are left alone: they were
    /// just indexed.
    fn refresh_loaded_projects(&mut self, fresh: &BTreeSet<String>, ctx: &Invocation) {
        let Ok(projects) = host::projects() else { return };
        let mut roots: BTreeSet<String> = self.index.loaded().into_iter().collect();
        roots.extend(self.index.stored());
        roots.retain(|root| !fresh.contains(root));
        for root in roots {
            let Some(project) = projects.iter().find(|p| p.root().is_ok_and(|other| other == root)) else { continue };
            self.ensure_project_index(project, ctx);
        }
    }
}

fn contains(r: Range, p: Position) -> bool {
    r.start <= p && p <= r.end
}

impl Providers for Navigator {
    fn line_markers(&mut self, doc: &Document) -> Vec<LineMarker> {
        let icon = if doc.language == "xml" { "implementing" } else { "implemented" };
        self.links(doc)
            .into_iter()
            .map(|(n, target, tip)| LineMarker {
                line: n.range.start.line,
                icon: Some(icon.into()),
                tooltip: format!("Go to {tip}"),
                target: Some(target),
            })
            .collect()
    }

    fn definition(&mut self, doc: &Document, at: Position) -> Vec<Location> {
        let mut out: Vec<Location> =
            self.links(doc).into_iter().filter(|(n, ..)| contains(n.range, at)).map(|(_, l, _)| l).collect();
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
        let Some((_, java)) = Self::java_for(&project, &ns) else { return Vec::new() };
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let line = &before[line_start..];
        // Inside `id="…` of a statement tag: the interface's unmapped methods.
        if let Some(i) = line.rfind("id=\"")
            && !line[i + 4..].contains('"')
            && STATEMENTS.iter().any(|t| line.contains(&format!("<{t}")))
        {
            let typed = &line[i + 4..];
            let Some(start) = replace_start(at, typed) else { return Vec::new() };
            return java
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
            let Some((_, params)) = statement.and_then(|s| java.methods.iter().find(|(m, _)| m.name == s.name)) else {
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

/// Whether the path is a Java or an XML file: the plugin listens to those.
fn is_mapper_file(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.ends_with(".java") || path.ends_with(".xml")
}

/// The file of a caret event that came to rest: a caret that is still
/// moving says nothing about the file.
///
/// The event is JSON: `{path, line, col, settled}`.
fn settled_path(data: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(data).ok()?;
    if !value.get("settled").and_then(serde_json::Value::as_bool).unwrap_or(false) {
        return None;
    }
    value.get("path").and_then(serde_json::Value::as_str).map(str::to_owned)
}

impl Plugin for Navigator {
    /// Listens to the Java and XML files of every project, and to the
    /// schedule: the classpath index is built for the project a file
    /// belongs to, never for all the open ones.
    fn activate(&mut self, ctx: &Context) -> Result<(), Error> {
        if !ctx.has("events") {
            host::log(LogLevel::Warn, "the events capability is not granted: the classpath is not indexed");
            return Ok(());
        }
        for kind in ["file-opened", "file-saved"] {
            if let Err(error) = host::subscribe_paths(kind, &["**/*.java", "**/*.xml"]) {
                host::log(LogLevel::Warn, &format!("the {kind} events are not delivered: {error}"));
            }
        }
        for kind in [EventKind::CaretMoved, EventKind::Scheduled] {
            if let Err(error) = host::subscribe(kind) {
                host::log(LogLevel::Warn, &format!("the {kind:?} events are not delivered: {error}"));
            }
        }
        Ok(())
    }

    /// Runs a step of the scan of the classpath of the project the events
    /// belong to.
    ///
    /// A file names its project, and only that project is scanned: the
    /// other open projects are not touched. The scan continues with the
    /// next event; it never starts again. The schedule checks the projects
    /// that are loaded, not every open one.
    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        // The projects the events name, once each.
        let mut wanted: BTreeMap<String, Project> = BTreeMap::new();
        let mut scheduled = false;
        for event in events {
            let path: Cow<'_, str> = match event {
                Event::FileOpened(path) | Event::FileSaved(path) => Cow::Borrowed(path.as_str()),
                // The caret that came to rest: the file is in use.
                Event::Other { kind, data } if kind == "caret-moved" => match settled_path(data) {
                    Some(path) => Cow::Owned(path),
                    None => continue,
                },
                Event::Scheduled => {
                    scheduled = true;
                    continue;
                }
                _ => continue,
            };
            if !is_mapper_file(&path) {
                continue;
            }
            let Some(project) = host::project_of(&path) else { continue };
            let Ok(root) = project.root() else { continue };
            wanted.entry(root).or_insert(project);
        }
        for project in wanted.values() {
            self.ensure_project_index(project, ctx);
        }
        if scheduled {
            let fresh: BTreeSet<String> = wanted.into_keys().collect();
            self.refresh_loaded_projects(&fresh, ctx);
        }
    }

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
                let ids: Vec<String> = query.pattern.split('|').map(|id| id.replace('\\', "")).collect();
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
        assert!(Navigator::java_for(&project, "com.acme.UserMapper").is_some());
        assert!(Navigator::java_for(&project, "com.*.UserMapper").is_none());
        assert!(Navigator::java_for(&project, "").is_none());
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
                let ids: Vec<String> = query.pattern.split('|').map(|id| id.replace('\\', "")).collect();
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

    /// The mapper XML a dependency jar holds.
    const JAR_XML: &str =
        "<mapper namespace=\"com.acme.UserMapper\">\n  <select id=\"findById\">select 1</select>\n</mapper>\n";

    /// A host with two open projects and one jar holding a mapper.
    fn two_projects() -> MockHost {
        let host = MockHost::install();
        host.set_project_root(Some("/one"));
        host.add_project("/two");
        host.set_build_artifacts(vec![BuildArtifact { path: "/m2/a.jar".into(), stamp: "1:100".into() }]);
        host.set_build_artifact_entries(vec![ArtifactEntry {
            artifact_path: "/m2/a.jar".into(),
            entry_path: "mapper/UserMapper.xml".into(),
            text: Some(JAR_XML.into()),
        }]);
        host
    }

    /// Nine jars, each with its own mapper: the scan takes more than one
    /// step.
    fn nine_jars(host: &MockHost) {
        let artifacts: Vec<BuildArtifact> =
            (0..9).map(|i| BuildArtifact { path: format!("/m2/a{i}.jar"), stamp: "1:100".into() }).collect();
        let entries: Vec<ArtifactEntry> = (0..9)
            .map(|i| ArtifactEntry {
                artifact_path: format!("/m2/a{i}.jar"),
                entry_path: format!("mapper/M{i}.xml"),
                text: Some(format!(
                    "<mapper namespace=\"com.acme.M{i}\">\n  <select id=\"findById\">select {i}</select>\n</mapper>\n"
                )),
            })
            .collect();
        host.set_build_artifacts(artifacts);
        host.set_build_artifact_entries(entries);
    }

    /// The event of a file names its project: only that project is indexed.
    #[test]
    fn project_lazy_index_indexes_only_the_project_of_the_event() {
        let host = two_projects();
        let mut n = Navigator::default();
        n.activate(&host.context("openidea.mybatis")).unwrap();
        for _ in 0..6 {
            n.handle_events(&[Event::FileOpened("/one/src/main/java/A.java".into())], &host.invocation());
        }

        assert_eq!(n.index.loaded(), ["/one"], "only the project of the event is indexed");
        // The other project was not indexed: only the manifest and the jar of
        // the first one are stored.
        assert_eq!(host.storage().len(), 2, "{:?}", host.storage().keys());
        // The index of the event's project holds the jar's mapper.
        assert_eq!(n.index.find("/one", "com.acme.UserMapper", "findById").len(), 1);
        assert!(n.index.find("/two", "com.acme.UserMapper", "findById").is_empty());
    }

    /// The events of one project start one step of its scan.
    #[test]
    fn project_lazy_index_starts_one_step_for_the_events_of_a_project() {
        let host = two_projects();
        let mut n = Navigator::default();
        n.handle_events(
            &[
                Event::FileOpened("/one/src/main/java/A.java".into()),
                Event::FileSaved("/one/src/main/resources/mapper/UserMapper.xml".into()),
            ],
            &host.invocation(),
        );
        assert_eq!(host.tasks().len(), 1, "the events of one project start one task");

        // A file that is neither Java nor XML is not the plugin's business.
        n.handle_events(&[Event::FileOpened("/one/notes.txt".into())], &host.invocation());
        assert_eq!(host.tasks().len(), 1, "a file that is not Java or XML is ignored");
    }

    /// The schedule checks the projects that are loaded, not every open one.
    #[test]
    fn project_lazy_index_checks_only_the_loaded_projects_on_schedule() {
        let host = two_projects();
        let mut n = Navigator::default();
        // Nothing is loaded yet: there is nothing to check.
        n.handle_events(&[Event::Scheduled], &host.invocation());
        assert!(host.tasks().is_empty(), "the schedule does not load a project");

        for _ in 0..6 {
            n.handle_events(&[Event::FileOpened("/one/src/main/java/A.java".into())], &host.invocation());
        }
        n.handle_events(&[Event::Scheduled], &host.invocation());
        assert_eq!(host.tasks().len(), 7, "the schedule checks the loaded project");
        assert_eq!(n.index.loaded(), ["/one"], "the project that was never used is not checked");
    }

    /// The plugin listens to the Java and XML files of every project.
    #[test]
    fn project_lazy_index_subscribes_to_the_java_and_xml_files() {
        let host = MockHost::install();
        let mut n = Navigator::default();
        n.activate(&host.context("openidea.mybatis")).unwrap();
        let subs = host.path_subscriptions();
        assert_eq!(subs["file-opened"], ["**/*.java", "**/*.xml"]);
        assert_eq!(subs["file-saved"], ["**/*.java", "**/*.xml"]);
        assert!(host.subscriptions().contains(&EventKind::Scheduled), "the schedule is subscribed");
        assert!(host.subscriptions().contains(&EventKind::CaretMoved), "the caret is subscribed");
    }

    /// The providers read the index; they never build it.
    #[test]
    fn project_lazy_index_leaves_the_scan_to_the_events() {
        let host = two_projects();
        let mut n = Navigator::default();
        let java = doc("/one/src/main/java/com/acme/UserMapper.java", "java", JAVA);
        let _markers = n.line_markers(&java);
        assert!(host.tasks().is_empty(), "a provider call does not scan the classpath");
        assert!(n.index.loaded().is_empty(), "a provider call does not load a project");
    }

    /// The events continue the scan: it never starts again.
    #[test]
    fn project_lazy_index_continues_the_scan_with_the_next_event() {
        let host = MockHost::install();
        host.set_project_root(Some("/one"));
        nine_jars(&host);
        let mut n = Navigator::default();

        // The events drive the scan to its end: a scan that started again
        // with every event would never reach the last jar.
        let mut events = 0;
        while n.index.find("/one", "com.acme.M8", "findById").is_empty() {
            n.handle_events(&[Event::FileOpened("/one/src/main/java/A.java".into())], &host.invocation());
            events += 1;
            assert!(events < 20, "the scan does not end");
        }
        // The project is marked as indexing until the scan is done.
        assert!(!n.indexing.contains("/one"), "the scan is done");
        // The index holds the mapper of every jar.
        assert_eq!(n.index.find("/one", "com.acme.M0", "findById").len(), 1);
    }

    /// The caret that came to rest in a file of the project scans its
    /// classpath; a caret that is still moving does not.
    #[test]
    fn project_lazy_index_follows_a_settled_caret() {
        let host = two_projects();
        let mut n = Navigator::default();
        let caret = |settled: bool| Event::Other {
            kind: "caret-moved".into(),
            data: format!(r#"{{"path":"/one/src/main/java/A.java","line":1,"col":0,"settled":{settled}}}"#),
        };

        // A caret that is still moving says nothing about the file.
        n.handle_events(&[caret(false)], &host.invocation());
        assert!(host.tasks().is_empty(), "a moving caret is not a signal");

        // The caret that came to rest is.
        for _ in 0..6 {
            n.handle_events(&[caret(true)], &host.invocation());
        }
        assert!(!host.tasks().is_empty(), "the settled caret starts the scan");
        assert_eq!(n.index.loaded(), ["/one"]);
    }

    /// The schedule restores the projects a previous session loaded.
    #[test]
    fn project_lazy_index_checks_the_stored_projects_on_schedule() {
        let host = two_projects();
        let mut first = Navigator::default();
        for _ in 0..6 {
            first.handle_events(&[Event::FileOpened("/one/src/main/java/A.java".into())], &host.invocation());
        }
        assert!(!host.tasks().is_empty());

        // A new instance: the index of the project is in the storage only.
        let mut n = Navigator::default();
        for _ in 0..6 {
            n.handle_events(&[Event::Scheduled], &host.invocation());
        }
        assert!(!host.tasks().is_empty(), "the schedule restores the stored project");
        assert_eq!(n.index.loaded(), ["/one"]);
    }
}
