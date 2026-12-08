//! The Java side of a MyBatis repository: the calls that name a statement.
//!
//! A repository rarely calls its mapper interface directly. It goes through a
//! generic helper and spells the statement key as a string:
//!
//! ```java
//! daoSupport.update(IspSignBusiInfo.class.getName().concat(".updateByPkNo"), info);
//! ```
//!
//! This module reads such a file and reports which statement keys it calls,
//! where they are written, and which type a call's receiver has — the pieces
//! the navigator needs to jump from a Java call to the statement's XML.
//!
//! Only the helpers known to take a statement key are read (`DaoSupport` and
//! `SqlSession` receivers). Anything dynamic — a key built from a value the
//! file does not spell out — is left alone rather than guessed.

use openidea_plugin::Range;
use std::collections::{BTreeMap, BTreeSet};

use super::Named;
use super::Positions;

/// A statement key (`namespace.id`) called from a Java method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatementRef {
    /// The namespace part of the key (`com.acme.Mapper`).
    pub namespace: String,
    /// The statement id part of the key (`selectById`).
    pub id: String,
    /// Where the statement id is written in the Java source.
    pub range: Range,
}

/// One method of a parsed class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JavaMethod {
    /// The method's name and where it is written.
    pub name: Named,
    /// The method body's braces.
    pub body: Range,
    /// The statements the method calls.
    pub statements: Vec<StatementRef>,
}

/// A parsed Java class.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JavaClass {
    /// The class's fully qualified name (`com.acme.OrderRepository`).
    pub name: Option<String>,
    /// The class's own name and where it is written.
    pub decl: Option<Named>,
    /// The imported simple names and their fully qualified names. A wildcard
    /// import names no simple name, so it is not in the map; it is read when
    /// a class name is resolved, and several of them leave that name
    /// ambiguous.
    pub imports: BTreeMap<String, String>,
    /// The class's methods.
    pub methods: Vec<JavaMethod>,
}

/// The receiver types whose calls name a statement.
const DAO_RECEIVERS: [&str; 2] = ["DaoSupport", "SqlSession"];

/// The receiver names that name a statement even without a known type.
const DAO_RECEIVER_NAMES: [&str; 2] = ["daosupport", "sqlsession"];

// --- tokens ---------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Ident,
    Str,
    Punct,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: Kind,
    /// The token's byte range in the source text.
    start: usize,
    end: usize,
    /// The identifier, the decoded string value or the punctuation character.
    text: String,
    /// A string literal's raw inner text and its byte offset.
    raw: Option<(String, usize)>,
}

impl Tok {
    fn is(&self, ch: char) -> bool {
        self.kind == Kind::Punct && self.text.len() == 1 && self.text.starts_with(ch)
    }
}

/// The tokens of `text`: identifiers, string literals and single
/// punctuation characters. Comments are dropped and the string literals keep
/// their raw text, so a statement id can be pointed at inside a literal.
fn lex(text: &str) -> Vec<Tok> {
    let bytes = text.as_bytes();
    let mut out: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'/' if matches!(bytes.get(i + 1), Some(b'/' | b'*')) => i = super::skip_comment(bytes, i),
            b'"' | b'\'' => {
                let end = super::skip_string(bytes, i);
                let raw_start = i + 1;
                let raw_end = end.saturating_sub(1).max(raw_start).min(text.len());
                let raw = text.get(raw_start..raw_end).unwrap_or_default().to_owned();
                out.push(Tok { kind: Kind::Str, start: i, end, text: decode(&raw), raw: Some((raw, raw_start)) });
                i = end;
            }
            b'0'..=b'9' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                    i += 1;
                }
            }
            _ if c == b'_' || c == b'$' || c.is_ascii_alphabetic() => {
                let start = i;
                while i < bytes.len() && (bytes[i] == b'_' || bytes[i] == b'$' || bytes[i].is_ascii_alphanumeric()) {
                    i += 1;
                }
                out.push(Tok { kind: Kind::Ident, start, end: i, text: text[start..i].to_owned(), raw: None });
            }
            _ => {
                let ch = text[i..].chars().next().unwrap_or('\u{fffd}');
                let len = ch.len_utf8();
                out.push(Tok { kind: Kind::Punct, start: i, end: i + len, text: ch.to_string(), raw: None });
                i += len;
            }
        }
    }
    out
}

/// The value of a Java string literal's raw text.
fn decode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

// --- the file -------------------------------------------------------------

/// What the file's own tokens say about it.
struct FileScan {
    package: Option<String>,
    /// The imported simple names and their fully qualified names.
    imports: BTreeMap<String, String>,
    /// The packages of the wildcard imports (`import a.b.*;`).
    wildcards: Vec<String>,
    class_name: Option<String>,
    /// The token index of the primary type's name.
    class_name_at: Option<usize>,
    /// The class body's braces, as token indices.
    body: Option<(usize, usize)>,
}

/// A type the file declares at its top level.
struct TopType {
    name: String,
    /// The token index of the name.
    name_at: usize,
    /// The token indices of the type body's braces.
    body: (usize, usize),
    /// Whether the type is declared `public`.
    is_public: bool,
}

/// The package, the imports and the primary type of the file.
fn scan(toks: &[Tok]) -> FileScan {
    let mut out = FileScan {
        package: None,
        imports: BTreeMap::new(),
        wildcards: Vec::new(),
        class_name: None,
        class_name_at: None,
        body: None,
    };
    let mut types: Vec<TopType> = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        if t.kind == Kind::Punct {
            if t.is('{') {
                depth += 1;
            } else if t.is('}') {
                depth = depth.saturating_sub(1);
            }
            i += 1;
            continue;
        }
        if depth == 0 && t.kind == Kind::Ident {
            match t.text.as_str() {
                "package" => {
                    let (name, next) = dotted(toks, i + 1);
                    if !name.is_empty() {
                        out.package = Some(name);
                    }
                    i = next;
                    continue;
                }
                "import" => {
                    if let Some(import) = import_of(toks, i + 1) {
                        match import {
                            Import::Name { simple, fqn, next } => {
                                out.imports.insert(simple, fqn);
                                i = next;
                            }
                            Import::Wildcard { package, next } => {
                                out.wildcards.push(package);
                                i = next;
                            }
                        }
                        continue;
                    }
                }
                "class" | "interface" | "enum" | "record" => {
                    if let Some((name, open, close)) = class_of(toks, i) {
                        let is_public = is_public_type(toks, i);
                        types.push(TopType { name, name_at: i + 1, body: (open, close), is_public });
                        i = close + 1;
                        continue;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    // The primary type is the public one; a file without a public type has
    // its first type.
    let primary = types.iter().find(|t| t.is_public).or_else(|| types.first());
    if let Some(primary) = primary {
        out.class_name = Some(primary.name.clone());
        out.class_name_at = Some(primary.name_at);
        out.body = Some(primary.body);
    }
    out
}

/// The dotted name at `i` and the index after it.
fn dotted(toks: &[Tok], i: usize) -> (String, usize) {
    let mut parts: Vec<String> = Vec::new();
    let mut j = i;
    while j < toks.len() {
        if toks[j].kind != Kind::Ident {
            break;
        }
        parts.push(toks[j].text.clone());
        j += 1;
        if j + 1 < toks.len() && toks[j].is('.') && toks[j + 1].kind == Kind::Ident {
            j += 1;
        } else {
            break;
        }
    }
    (parts.join("."), j)
}

/// An import: a name, or a whole package.
enum Import {
    /// `import a.b.C;` — the simple name and its fully qualified name.
    Name { simple: String, fqn: String, next: usize },
    /// `import a.b.*;` — the imported package.
    Wildcard { package: String, next: usize },
}

/// The import at `i` and the index after its semicolon. A static import names
/// a member, not a type, and is left out.
fn import_of(toks: &[Tok], i: usize) -> Option<Import> {
    let first = toks.get(i)?;
    if first.kind != Kind::Ident || first.text == "static" {
        return None;
    }
    let (name, mut j) = dotted(toks, i);
    if name.is_empty() {
        return None;
    }
    let wildcard = j + 1 < toks.len() && toks[j].is('.') && toks[j + 1].is('*');
    if wildcard {
        j += 1;
    }
    while j < toks.len() && !toks[j].is(';') {
        j += 1;
    }
    let next = (j + 1).min(toks.len());
    if wildcard {
        return Some(Import::Wildcard { package: name, next });
    }
    let simple = name.rsplit('.').next().unwrap_or(&name).to_owned();
    Some(Import::Name { simple, fqn: name, next })
}

/// Whether the type declared at the `class` keyword at `i` is `public`: the
/// modifiers in front of it are read, so `public final class` counts too.
fn is_public_type(toks: &[Tok], i: usize) -> bool {
    let mut j = i;
    while j > 0 {
        j -= 1;
        let t = &toks[j];
        if t.kind != Kind::Ident {
            // `non-sealed` is written with a hyphen: `non`, `-`, `sealed`.
            if t.is('-') && j > 0 && toks[j - 1].kind == Kind::Ident && toks[j - 1].text == "non" {
                j -= 1;
                continue;
            }
            break;
        }
        match t.text.as_str() {
            "public" => return true,
            "final" | "abstract" | "static" | "sealed" => continue,
            _ => break,
        }
    }
    false
}

/// The class declared at the `class` keyword at `i`: its name and the token
/// indices of its body's braces.
fn class_of(toks: &[Tok], i: usize) -> Option<(String, usize, usize)> {
    let name = toks.get(i + 1)?;
    if name.kind != Kind::Ident || matches!(name.text.as_str(), "class" | "interface" | "enum" | "record") {
        return None;
    }
    let mut j = i + 2;
    let mut angle = 0i32;
    while j < toks.len() {
        let t = &toks[j];
        if t.kind == Kind::Punct {
            if t.is('<') {
                angle += 1;
            } else if t.is('>') {
                angle -= 1;
            } else if t.is(';') {
                return None;
            } else if t.is('{') && angle <= 0 {
                let close = match_brace(toks, j)?;
                return Some((name.text.clone(), j, close));
            }
        }
        j += 1;
    }
    None
}

// --- members --------------------------------------------------------------

/// One member of a class body: its header tokens and, for a method, its body.
struct Member {
    header: Vec<usize>,
    body: Option<(usize, usize)>,
}

/// The members of the class body between the braces at `open` and `close`.
fn members(toks: &[Tok], open: usize, close: usize) -> Vec<Member> {
    let mut out: Vec<Member> = Vec::new();
    let mut i = open + 1;
    while i < close {
        let mut header: Vec<usize> = Vec::new();
        let mut body = None;
        let mut paren = 0usize;
        loop {
            if i >= close {
                break;
            }
            let t = &toks[i];
            if t.is('@') {
                i += 1;
                if i < close && toks[i].kind == Kind::Ident {
                    i += 1;
                }
                if i < close && toks[i].is('(') {
                    i = match_paren(toks, i).map_or(close, |c| c + 1);
                }
                continue;
            }
            if t.kind == Kind::Punct {
                if t.is('(') {
                    paren += 1;
                } else if t.is(')') {
                    paren = paren.saturating_sub(1);
                } else if t.is('{') && paren == 0 {
                    if call_paren(toks, &header).is_some() {
                        if let Some(c) = match_brace(toks, i) {
                            body = Some((i, c));
                            i = c + 1;
                        }
                    } else if let Some(c) = match_brace(toks, i) {
                        i = c + 1;
                        if i < close && toks[i].is(';') {
                            i += 1;
                        }
                    }
                    break;
                } else if t.is(';') && paren == 0 {
                    i += 1;
                    break;
                }
            }
            header.push(i);
            i += 1;
        }
        if !header.is_empty() || body.is_some() {
            out.push(Member { header, body });
        }
    }
    out
}

/// The `(` of the method's parameter list in a member's header: the first
/// parenthesis whose name is preceded by a type. A field initialized with a
/// call (`= factory.get()`) has a parenthesis too, but its name follows a `.`.
fn call_paren(toks: &[Tok], header: &[usize]) -> Option<usize> {
    for (n, &i) in header.iter().enumerate() {
        if !toks[i].is('(') || n < 2 {
            continue;
        }
        let name = &toks[header[n - 1]];
        let before = &toks[header[n - 2]];
        if name.kind == Kind::Ident && (before.kind == Kind::Ident || before.is('>') || before.is(']')) {
            return Some(i);
        }
    }
    None
}

/// A declared variable: its type as it is written, its name, whether it is
/// `final` and — for a variable initialized with a string literal — that
/// literal's value.
#[derive(Clone)]
struct Var {
    /// The type as it is written (`a.b.C` or `C`).
    raw: String,
    name: String,
    value: Option<String>,
    /// Whether the variable is `final`: only a final variable keeps its value.
    is_final: bool,
}

/// The simple name of a type written as `raw` (`a.b.C` is `C`).
fn simple_name(raw: &str) -> &str {
    raw.rsplit('.').next().unwrap_or(raw)
}

/// The variables a member's header declares.
fn declarators(toks: &[Tok], header: &[usize]) -> Vec<Var> {
    let mut groups: Vec<Vec<usize>> = vec![vec![]];
    let mut angle = 0i32;
    for &i in header {
        let t = &toks[i];
        if t.kind == Kind::Punct {
            if t.is('<') {
                angle += 1;
            } else if t.is('>') {
                angle -= 1;
            } else if t.is(',') && angle <= 0 {
                groups.push(vec![]);
                continue;
            }
        }
        groups.last_mut().expect("a group is always open").push(i);
    }
    let mut out: Vec<Var> = Vec::new();
    let mut previous: Option<Var> = None;
    for group in &groups {
        // A name after a comma has no type of its own (`String a = "x", b;`):
        // it takes the type of the name before it.
        if let Some(var) = declarator(toks, group, previous.as_ref()) {
            previous = Some(var.clone());
            out.push(var);
        }
    }
    out
}

/// The variable a declaration group declares. A group that names no type of
/// its own takes the type — and the finality — of the group before it.
fn declarator(toks: &[Tok], group: &[usize], previous: Option<&Var>) -> Option<Var> {
    let own_final = group.iter().any(|&i| toks[i].kind == Kind::Ident && toks[i].text == "final");
    let group: Vec<usize> = group.iter().copied().filter(|&i| !is_modifier(&toks[i])).collect();
    if group.is_empty() {
        return None;
    }
    let is_final = own_final || previous.is_some_and(|p| p.is_final);
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut assign = None;
    for (n, &i) in group.iter().enumerate() {
        let t = &toks[i];
        if t.kind == Kind::Punct {
            if t.is('<') {
                angle += 1;
            } else if t.is('>') {
                angle -= 1;
            } else if t.is('(') {
                paren += 1;
            } else if t.is(')') {
                paren -= 1;
            } else if t.is('=') && angle <= 0 && paren == 0 {
                // An `=` inside parentheses belongs to an annotation's
                // argument, not to the declaration.
                assign = Some(n);
                break;
            }
        }
    }
    let decl = &group[..assign.unwrap_or(group.len())];
    let name_at = decl.iter().rposition(|&i| toks[i].kind == Kind::Ident)?;
    let name = toks[decl[name_at]].text.clone();
    // The type is the part before the name; a generic type's arguments are
    // skipped, and a qualified type keeps every name (`a.b.C` is `a.b.C`).
    let base: Vec<usize> = decl[..name_at].iter().copied().take_while(|&i| !toks[i].is('<')).collect();
    let found =
        base.iter().rev().find_map(|&i| if toks[i].kind == Kind::Ident { Some(toks[i].text.clone()) } else { None });
    let raw = match found {
        Some(_) => written_type(toks, &base)?,
        None => previous?.raw.clone(),
    };
    // A keyword is never a type: a nested class (`class Inner`) is not a
    // variable.
    if is_keyword(simple_name(&raw)) {
        return None;
    }
    let value = assign.and_then(|n| {
        let first = *group.get(n + 1)?;
        let end = group.last()? + 1;
        single_literal(toks, first, end)
    });
    Some(Var { raw, name, value, is_final })
}

/// The type a declaration writes, as it is written: `a.b.C` or `C`. The
/// array brackets are left out.
fn written_type(toks: &[Tok], base: &[usize]) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for &i in base {
        let t = &toks[i];
        if t.kind == Kind::Ident {
            parts.push(t.text.clone());
        } else if !t.is('.') && !t.is('[') && !t.is(']') {
            // A token the type does not spell out: only the simple name is
            // known.
            return parts.pop();
        }
    }
    (!parts.is_empty()).then(|| parts.join("."))
}

/// The variables declared inside a method body.
fn locals(toks: &[Tok], lo: usize, hi: usize) -> Vec<Var> {
    let mut out: Vec<Var> = Vec::new();
    let mut i = lo;
    let mut at_start = true;
    while i < hi {
        let t = &toks[i];
        if t.kind == Kind::Punct && (t.is(';') || t.is('{') || t.is('}')) {
            at_start = true;
            i += 1;
            continue;
        }
        if at_start && let Some(decl) = var_decls(toks, i, hi) {
            out.extend(decl.vars);
            i = decl.end;
            at_start = false;
            continue;
        }
        at_start = false;
        i += 1;
    }
    out
}

/// The variables a statement declares at its start.
struct Decl {
    /// The variables the statement declares.
    vars: Vec<Var>,
    /// The indexes of the `=` tokens that initialize the declarators: they
    /// initialize a variable, they do not reassign one.
    equals: Vec<usize>,
    /// The index of the token that ends the statement.
    end: usize,
}

/// The variables declared at the start of a statement.
///
/// A statement may declare more than one variable (`String a = "x", b;`):
/// every name is read on its own, with its own value.
fn var_decls(toks: &[Tok], i: usize, hi: usize) -> Option<Decl> {
    let mut j = i;
    let is_final = toks.get(j).is_some_and(|t| t.kind == Kind::Ident && t.text == "final");
    if is_final {
        j += 1;
    }
    let first = toks.get(j)?;
    if first.kind != Kind::Ident || is_keyword(&first.text) {
        return None;
    }
    let mut parts: Vec<String> = vec![first.text.clone()];
    j += 1;
    while j + 1 < hi && toks[j].is('.') && toks[j + 1].kind == Kind::Ident {
        parts.push(toks[j + 1].text.clone());
        j += 2;
    }
    let raw = parts.join(".");
    if j < hi && toks[j].is('<') {
        j = match_angle(toks, j, hi)? + 1;
    }
    while j + 1 < hi && toks[j].is('[') && toks[j + 1].is(']') {
        j += 2;
    }
    let mut vars: Vec<Var> = Vec::new();
    let mut equals: Vec<usize> = Vec::new();
    loop {
        let name = toks.get(j)?;
        if name.kind != Kind::Ident {
            return None;
        }
        let name = name.text.clone();
        j += 1;
        let mut value = None;
        if toks.get(j).is_some_and(|t| t.is('=')) {
            equals.push(j);
            let start = j + 1;
            let end = declarator_end(toks, start, hi);
            value = single_literal(toks, start, end);
            j = end;
        }
        vars.push(Var { raw: raw.clone(), name, value, is_final });
        // A comma starts another name of the same type.
        if !toks.get(j).is_some_and(|t| t.is(',')) {
            break;
        }
        j += 1;
    }
    Some(Decl { vars, equals, end: j })
}

fn is_modifier(t: &Tok) -> bool {
    t.kind == Kind::Ident
        && matches!(
            t.text.as_str(),
            "public"
                | "private"
                | "protected"
                | "static"
                | "final"
                | "transient"
                | "volatile"
                | "abstract"
                | "default"
                | "native"
                | "synchronized"
                | "strictfp"
        )
}

/// The Java keywords that never name a type.
fn is_keyword(text: &str) -> bool {
    matches!(
        text,
        "assert"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "continue"
            | "default"
            | "do"
            | "else"
            | "enum"
            | "extends"
            | "final"
            | "finally"
            | "for"
            | "if"
            | "implements"
            | "import"
            | "instanceof"
            | "interface"
            | "new"
            | "package"
            | "record"
            | "return"
            | "sealed"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "try"
            | "var"
            | "while"
            | "yield"
    )
}

// --- statement keys -------------------------------------------------------

/// The variables in scope for a method: their types and the string literals
/// they are initialized with.
#[derive(Default)]
struct Scope {
    types: BTreeMap<String, String>,
    consts: BTreeMap<String, String>,
}

impl Scope {
    fn of(vars: impl Iterator<Item = Var>) -> Scope {
        let mut scope = Scope::default();
        for var in vars {
            scope.declare(&var);
        }
        scope
    }

    /// A declaration: the name has the type, and holds the literal only when
    /// the declaration gives it one and the variable is `final`. A variable
    /// that is not final can still change, so its initializer is not read as
    /// a constant.
    fn declare(&mut self, var: &Var) {
        self.types.insert(var.name.clone(), simple_name(&var.raw).to_owned());
        match &var.value {
            Some(value) if var.is_final => {
                self.consts.insert(var.name.clone(), value.clone());
            }
            _ => {
                self.consts.remove(&var.name);
            }
        }
    }

    /// An assignment: what the name holds afterwards is not known, so any
    /// constant it held is dropped. An assignment never makes a constant.
    fn assign(&mut self, name: &str) {
        self.consts.remove(name);
    }
}

/// The names a block declares are gone when the block ends: the walker keeps
/// the scope of every block it enters, so the names outside it come back.
type Block = (BTreeMap<String, String>, BTreeMap<String, String>);

/// What a piece of a statement key is made of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SegKind {
    /// A string literal in the source.
    Literal,
    /// A class name (`Entity.class.getName()`), which knows no id of its own.
    Class,
    /// A variable holding a string literal.
    Const,
}

#[derive(Clone)]
struct Seg {
    text: String,
    kind: SegKind,
    /// A literal's raw text and its byte offset.
    raw: Option<(String, usize)>,
}

/// The statement key the argument at `lo..hi` spells out, and where its id is
/// written.
fn statement_of(segs: &[Seg], toks: &[Tok], lo: usize, hi: usize, positions: &mut Positions) -> Option<StatementRef> {
    let value: String = segs.iter().map(|s| s.text.as_str()).collect();
    let dot = value.rfind('.')?;
    let namespace = value[..dot].to_owned();
    let id = value[dot + 1..].to_owned();
    if namespace.is_empty() || id.is_empty() {
        return None;
    }
    // The id is written in the segment the key's last dot ends in.
    let mut offset = 0usize;
    let mut found = None;
    for seg in segs {
        let end = offset + seg.text.len();
        if dot + 1 >= offset && dot + 1 < end {
            found = Some((seg, dot + 1 - offset));
            break;
        }
        offset = end;
    }
    let (seg, local) = found?;
    if seg.kind == SegKind::Class {
        // A class name on its own is a namespace, not a statement id.
        return None;
    }
    let range = match &seg.raw {
        Some((raw, start)) => {
            // The id sits at the end of the literal; a literal that repeats
            // the id earlier is still pointed at by its offset.
            let at =
                if raw.get(local..).is_some_and(|tail| tail.starts_with(&id)) { Some(local) } else { raw.find(&id) };
            match at {
                Some(at) => positions.range(start + at, start + at + id.len()),
                None => positions.range(*start, *start + raw.len()),
            }
        }
        None => positions.range(toks[lo].start, toks[hi - 1].end),
    };
    Some(StatementRef { namespace, id, range })
}

/// What the file says about the names a statement key can be built from.
struct Resolution<'a> {
    /// The imported simple names and their fully qualified names.
    imports: &'a BTreeMap<String, String>,
    /// The packages of the wildcard imports.
    wildcards: &'a [String],
    /// The package the file itself is in.
    package: Option<&'a str>,
}

impl Resolution<'_> {
    /// The fully qualified name of the class named `name`.
    ///
    /// A name the file imports is read from the import. A name only a wildcard
    /// import can name is read from it when there is exactly one such import:
    /// several of them leave the name ambiguous, and it is not guessed.
    fn class(&self, name: &str) -> Option<String> {
        if let Some(fqn) = self.imports.get(name) {
            return Some(fqn.clone());
        }
        match self.wildcards {
            [pkg] => return Some(format!("{pkg}.{name}")),
            [] => {}
            _ => return None,
        }
        self.package.map(|p| format!("{p}.{name}"))
    }
}

/// The pieces of the statement key the argument at `lo..hi` spells out. A
/// piece the file does not spell out leaves the whole key unknown.
fn eval_expr(toks: &[Tok], lo: usize, hi: usize, scope: &Scope, res: &Resolution) -> Option<Vec<Seg>> {
    if lo >= hi {
        return None;
    }
    // `a + b`
    if let Some(pos) = top_level(toks, lo, hi, '+') {
        let mut segs = eval_expr(toks, lo, pos, scope, res)?;
        segs.extend(eval_expr(toks, pos + 1, hi, scope, res)?);
        return Some(segs);
    }
    // `a.concat(b)`
    if let Some(p) = last_paren(toks, lo, hi)
        && p >= lo + 3
        && toks[p - 1].kind == Kind::Ident
        && toks[p - 1].text == "concat"
        && toks[p - 2].is('.')
    {
        let mut segs = eval_expr(toks, lo, p - 2, scope, res)?;
        let close = match_paren(toks, p);
        let inner_end = close.filter(|c| *c < hi).unwrap_or(hi);
        segs.extend(eval_expr(toks, p + 1, inner_end, scope, res)?);
        return Some(segs);
    }
    if hi - lo == 1 {
        let t = &toks[lo];
        if t.kind == Kind::Str {
            return Some(vec![Seg { text: t.text.clone(), kind: SegKind::Literal, raw: t.raw.clone() }]);
        }
        if t.kind == Kind::Ident
            && let Some(value) = scope.consts.get(&t.text)
        {
            return Some(vec![Seg { text: value.clone(), kind: SegKind::Const, raw: None }]);
        }
        return None;
    }
    // `Entity.class.getName()`
    if hi - lo == 7 {
        let t = &toks[lo];
        if t.kind == Kind::Ident
            && toks[lo + 1].is('.')
            && toks[lo + 2].kind == Kind::Ident
            && toks[lo + 2].text == "class"
            && toks[lo + 3].is('.')
            && toks[lo + 4].kind == Kind::Ident
            && toks[lo + 4].text == "getName"
            && toks[lo + 5].is('(')
            && toks[lo + 6].is(')')
        {
            let fqn = res.class(&t.text)?;
            return Some(vec![Seg { text: fqn, kind: SegKind::Class, raw: None }]);
        }
    }
    None
}

/// The index of the `+` at the top level of `lo..hi`.
fn top_level(toks: &[Tok], lo: usize, hi: usize, ch: char) -> Option<usize> {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().take(hi).skip(lo) {
        if t.kind != Kind::Punct {
            continue;
        }
        if t.is('(') || t.is('[') {
            depth += 1;
        } else if t.is(')') || t.is(']') {
            depth -= 1;
        } else if t.is(ch) && depth == 0 {
            return Some(i);
        }
    }
    None
}

/// The index of the last `(` at the top level of `lo..hi`.
fn last_paren(toks: &[Tok], lo: usize, hi: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut found = None;
    for (i, t) in toks.iter().enumerate().take(hi).skip(lo) {
        if t.kind != Kind::Punct {
            continue;
        }
        if t.is('(') {
            if depth == 0 {
                found = Some(i);
            }
            depth += 1;
        } else if t.is(')') {
            depth -= 1;
        }
    }
    found
}

/// The index of the `)` closing the `(` at `i`.
fn match_paren(toks: &[Tok], i: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (j, t) in toks.iter().enumerate().skip(i) {
        if t.is('(') {
            depth += 1;
        } else if t.is(')') {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
    }
    None
}

/// The index of the `}` closing the `{` at `i`.
fn match_brace(toks: &[Tok], i: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (j, t) in toks.iter().enumerate().skip(i) {
        if t.is('{') {
            depth += 1;
        } else if t.is('}') {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
    }
    None
}

/// The index of the `>` closing the `<` at `i`.
fn match_angle(toks: &[Tok], i: usize, hi: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (j, t) in toks.iter().enumerate().take(hi).skip(i) {
        if t.is('<') {
            depth += 1;
        } else if t.is('>') {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
    }
    None
}

// --- the class ------------------------------------------------------------

/// The class, its methods and the statements they call.
pub fn parse_class(text: &str) -> JavaClass {
    let toks = lex(text);
    let scan = scan(&toks);
    let name = scan.class_name.clone().map(|simple| match &scan.package {
        Some(pkg) => format!("{pkg}.{simple}"),
        None => simple,
    });
    let decl = scan.class_name_at.map(|at| {
        let tok = &toks[at];
        Named { name: tok.text.clone(), range: Positions::new(text).range(tok.start, tok.end) }
    });
    let mut methods: Vec<JavaMethod> = Vec::new();
    if let Some((open, close)) = scan.body {
        let mut positions = Positions::new(text);
        let members = members(&toks, open, close);
        let fields: Vec<Var> = members
            .iter()
            .filter(|m| call_paren(&toks, &m.header).is_none())
            .flat_map(|m| declarators(&toks, &m.header))
            .collect();
        for member in &members {
            let Some(paren) = call_paren(&toks, &member.header) else { continue };
            let Some((body_open, body_close)) = member.body else { continue };
            let name_at = member.header.iter().position(|&i| i == paren).unwrap_or(0);
            if name_at == 0 {
                continue;
            }
            let name_tok = &toks[member.header[name_at - 1]];
            // A constructor is not a method of its own.
            if scan.class_name.as_deref() == Some(name_tok.text.as_str()) {
                continue;
            }
            let res =
                Resolution { imports: &scan.imports, wildcards: &scan.wildcards, package: scan.package.as_deref() };
            let statements =
                statements_in(&toks, body_open + 1, body_close, &fields, &params(&toks, paren), &res, &mut positions);
            let name = Named { name: name_tok.text.clone(), range: positions.range(name_tok.start, name_tok.end) };
            let body = positions.range(toks[body_open].start, toks[body_close].end);
            methods.push(JavaMethod { name, body, statements });
        }
    }
    JavaClass { name, decl, imports: scan.imports, methods }
}

/// The types the file declares for each name, as they are written: a field
/// of the class, a parameter of one of its methods or a local variable of
/// one of its methods.
fn declared_types(toks: &[Tok], scan: &FileScan) -> BTreeMap<String, BTreeSet<String>> {
    let mut types: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Some((open, close)) = scan.body else { return types };
    let members = members(toks, open, close);
    for member in &members {
        if call_paren(toks, &member.header).is_some() {
            continue;
        }
        for var in declarators(toks, &member.header) {
            types.entry(var.name).or_default().insert(var.raw);
        }
    }
    for member in &members {
        let Some(paren) = call_paren(toks, &member.header) else { continue };
        // A parameter shadows a field of the same name.
        for var in params(toks, paren) {
            types.entry(var.name).or_default().insert(var.raw);
        }
        let Some((body_open, body_close)) = member.body else { continue };
        for var in locals(toks, body_open + 1, body_close) {
            types.entry(var.name).or_default().insert(var.raw);
        }
    }
    types
}

/// The type of the variable `receiver` is declared with, if the file declares
/// one: a field of the class, a parameter of one of its methods or a local
/// variable of one of its methods.
///
/// A name declared with more than one type is ambiguous — the caller cannot
/// tell which declaration it is looking at — and reports no type at all.
pub fn resolve_receiver_type(text: &str, receiver: &str) -> Option<String> {
    let toks = lex(text);
    let scan = scan(&toks);
    let types = declared_types(&toks, &scan);
    let types = types.get(receiver)?;
    let names: BTreeSet<&str> = types.iter().map(|raw| simple_name(raw)).collect();
    if names.len() != 1 {
        return None;
    }
    names.into_iter().next().map(str::to_owned)
}

/// The fully qualified name of the class the variable `receiver` is declared
/// with, if the file declares one.
///
/// A qualified type is taken as it is written (`a.b.C` is `a.b.C`); a simple
/// name is resolved through the file's imports and its package, so two
/// classes of the same name in different packages are told apart.
///
/// A name declared with more than one class is ambiguous — the caller cannot
/// tell which declaration it is looking at — and reports no class at all.
pub fn resolve_receiver_class(text: &str, receiver: &str) -> Option<String> {
    let toks = lex(text);
    let scan = scan(&toks);
    let res = Resolution { imports: &scan.imports, wildcards: &scan.wildcards, package: scan.package.as_deref() };
    let types = declared_types(&toks, &scan);
    let mut classes: BTreeSet<String> = BTreeSet::new();
    for raw in types.get(receiver)? {
        let Some(class) = qualify(raw, &res) else { continue };
        classes.insert(class);
    }
    if classes.len() != 1 {
        return None;
    }
    classes.into_iter().next()
}

/// The fully qualified name of the type written as `raw`: a qualified type
/// is taken as it is written, a simple name is resolved through the file's
/// imports and its package.
fn qualify(raw: &str, res: &Resolution) -> Option<String> {
    if raw.contains('.') {
        return Some(raw.to_owned());
    }
    match res.class(raw) {
        Some(class) => Some(class),
        // The file is in no package: the class is in the default package.
        None if res.package.is_none() && res.wildcards.is_empty() => Some(raw.to_owned()),
        // Several wildcard imports leave the name ambiguous.
        None => None,
    }
}

/// The statements the method named `method_name` calls.
pub fn statement_refs(text: &str, method_name: &str) -> Vec<StatementRef> {
    parse_class(text).methods.into_iter().filter(|m| m.name.name == method_name).flat_map(|m| m.statements).collect()
}

/// A call made on a named object: the receiver's name and the method it
/// calls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallSite {
    /// The name of the object the call is made on.
    pub receiver: String,
    /// The called method's name and where it is written.
    pub method: Named,
}

/// The calls the file makes on a named object: `receiver.method(…)`.
///
/// Only a call on a plain name is reported: a call on an expression
/// (`getDao().update(…)`) names no object the file declares, and a name the
/// file does not declare is passed over by the caller, which resolves the
/// receiver's type.
pub fn calls(text: &str) -> Vec<CallSite> {
    let toks = lex(text);
    let mut positions = Positions::new(text);
    let mut out: Vec<CallSite> = Vec::new();
    for i in 0..toks.len() {
        let receiver = &toks[i];
        if receiver.kind != Kind::Ident {
            continue;
        }
        if !toks.get(i + 1).is_some_and(|t| t.is('.')) {
            continue;
        }
        let Some(method) = toks.get(i + 2).filter(|t| t.kind == Kind::Ident) else { continue };
        if !toks.get(i + 3).is_some_and(|t| t.is('(')) {
            continue;
        }
        let range = positions.range(method.start, method.end);
        out.push(CallSite { receiver: receiver.text.clone(), method: Named { name: method.text.clone(), range } });
    }
    out
}

/// The statements the calls inside `lo..hi` name.
///
/// The walk follows the method body in order: a declaration or an assignment
/// changes what the names around it hold, so a key is read with the values
/// the method has at that point. A call is read wherever it stands — also
/// inside another call's arguments and inside a declaration's initializer —
/// and every call is read once. The names a block declares are gone when the
/// block ends.
fn statements_in(
    toks: &[Tok],
    lo: usize,
    hi: usize,
    fields: &[Var],
    params: &[Var],
    res: &Resolution,
    positions: &mut Positions,
) -> Vec<StatementRef> {
    let mut scope = Scope::of(fields.iter().cloned());
    // A parameter shadows a field of the same name.
    for param in params {
        scope.declare(param);
    }
    let mut blocks: Vec<Block> = Vec::new();
    // The lambdas that are open: their parameters are in scope until their
    // body ends.
    let mut lambdas: Vec<(usize, Block)> = Vec::new();
    // The `=` tokens that initialize a declarator: they are not assignments.
    let mut declarator_equals: BTreeSet<usize> = BTreeSet::new();
    let mut out: Vec<StatementRef> = Vec::new();
    let mut i = lo;
    let mut at_start = true;
    while i < hi {
        // A lambda that has ended gives the names around it back.
        while let Some(end) = lambdas.last().map(|(end, _)| *end) {
            if end > i {
                break;
            }
            let (_, saved) = lambdas.pop().expect("the lambda is there");
            scope.types = saved.0;
            scope.consts = saved.1;
        }
        let t = &toks[i];
        if t.kind == Kind::Punct {
            if t.is('{') {
                blocks.push((scope.types.clone(), scope.consts.clone()));
                at_start = true;
                i += 1;
                continue;
            }
            if t.is('}') {
                if let Some((types, consts)) = blocks.pop() {
                    scope.types = types;
                    scope.consts = consts;
                }
                at_start = true;
                i += 1;
                continue;
            }
            if t.is(';') {
                at_start = true;
                i += 1;
                continue;
            }
        }
        // A lambda: its parameters shadow the names around them.
        if t.is('-')
            && toks.get(i + 1).is_some_and(|n| n.is('>'))
            && let Some(lambda) = lambda_at(toks, i, hi)
        {
            lambdas.push((lambda.body_end, (scope.types.clone(), scope.consts.clone())));
            for name in &lambda.params {
                scope.types.remove(name);
                scope.consts.remove(name);
            }
            // The arrow itself says nothing; the body follows it.
            i += 2;
            at_start = false;
            continue;
        }
        // A declaration at the start of a statement.
        if at_start && let Some(decl) = var_decls(toks, i, hi) {
            for var in &decl.vars {
                scope.declare(var);
            }
            // A declarator's `=` initializes the variable it belongs to; it
            // does not reassign it.
            declarator_equals.extend(decl.equals);
            // The declaration is walked on: an initializer may call a
            // helper, and that call names a statement too.
            at_start = false;
            i += 1;
            continue;
        }
        // An assignment: what the name holds afterwards is not known.
        if t.kind == Kind::Ident
            && toks.get(i + 1).is_some_and(|n| n.is('='))
            && !toks.get(i + 2).is_some_and(|n| n.is('='))
            && !declarator_equals.contains(&(i + 1))
        {
            scope.assign(&t.text);
            i += 1;
            at_start = false;
            continue;
        }
        // A call: its first argument may name a statement.
        if t.kind == Kind::Ident
            && toks.get(i + 1).is_some_and(|n| n.is('.'))
            && toks.get(i + 2).is_some_and(|n| n.kind == Kind::Ident)
            && toks.get(i + 3).is_some_and(|n| n.is('('))
        {
            let receiver = t.text.clone();
            if let Some(close) = match_paren(toks, i + 3)
                && close < hi
                && is_dao_receiver(&receiver, &scope)
            {
                let arg_lo = i + 4;
                let arg_hi = first_argument_end(toks, arg_lo, close);
                if arg_hi > arg_lo
                    && let Some(segs) = eval_expr(toks, arg_lo, arg_hi, &scope, res)
                    && let Some(statement) = statement_of(&segs, toks, arg_lo, arg_hi, positions)
                {
                    out.push(statement);
                }
            }
        }
        at_start = false;
        i += 1;
    }
    out
}

/// A lambda expression: the names its parameters bind, and where its body
/// ends.
struct Lambda {
    /// The names the parameters bind.
    params: Vec<String>,
    /// The index of the token that ends the body.
    body_end: usize,
}

/// The lambda whose arrow starts at `dash`, when the tokens around it spell
/// one out.
fn lambda_at(toks: &[Tok], dash: usize, hi: usize) -> Option<Lambda> {
    let params = lambda_params(toks, dash)?;
    let body_end = lambda_body_end(toks, dash + 2, hi);
    Some(Lambda { params, body_end })
}

/// The names the parameters of the lambda whose arrow starts at `dash` bind.
///
/// The parameters are a single name (`key ->`) or a parenthesized list
/// (`(key) ->`, `(String key, int n) ->`). The arrow of a switch case
/// (`case CONST ->`) names no parameter.
fn lambda_params(toks: &[Tok], dash: usize) -> Option<Vec<String>> {
    let before = toks.get(dash.checked_sub(1)?)?;
    if before.kind == Kind::Ident {
        if is_keyword(&before.text) {
            return None;
        }
        // `case CONST ->` is a switch case, not a lambda.
        if dash >= 2 && toks[dash - 2].kind == Kind::Ident && is_keyword(&toks[dash - 2].text) {
            return None;
        }
        return Some(vec![before.text.clone()]);
    }
    if !before.is(')') {
        return None;
    }
    let open = matching_paren(toks, dash - 1)?;
    Some(lambda_param_names(toks, open, dash - 1))
}

/// The names the parameters between `open` and `close` bind: the last name of
/// every parameter, so both `key` and `String key` bind `key`.
fn lambda_param_names(toks: &[Tok], open: usize, close: usize) -> Vec<String> {
    let mut groups: Vec<Vec<usize>> = vec![vec![]];
    let mut angle = 0i32;
    let mut paren = 0i32;
    for (i, t) in toks.iter().enumerate().take(close).skip(open + 1) {
        if t.kind == Kind::Punct {
            if t.is('<') {
                angle += 1;
            } else if t.is('>') {
                angle -= 1;
            } else if t.is('(') {
                paren += 1;
            } else if t.is(')') {
                paren -= 1;
            } else if t.is(',') && angle <= 0 && paren == 0 {
                groups.push(vec![]);
                continue;
            }
        }
        groups.last_mut().expect("a group is always open").push(i);
    }
    let mut names = Vec::new();
    for group in &groups {
        let name = group.iter().rev().find(|&&i| toks[i].kind == Kind::Ident && !is_keyword(&toks[i].text));
        if let Some(&i) = name {
            names.push(toks[i].text.clone());
        }
    }
    names
}

/// The index of the `(` that opens the parenthesis closed at `close`.
fn matching_paren(toks: &[Tok], close: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = close;
    loop {
        let t = toks.get(i)?;
        if t.is(')') {
            depth += 1;
        } else if t.is('(') {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i = i.checked_sub(1)?;
    }
}

/// The index of the token that ends the body of a lambda: the token after
/// its block, or the semicolon or comma that ends the expression it holds.
fn lambda_body_end(toks: &[Tok], body_start: usize, hi: usize) -> usize {
    if body_start >= hi {
        return hi;
    }
    if toks[body_start].is('{') {
        return match_brace(toks, body_start).map(|close| close + 1).unwrap_or(hi);
    }
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().take(hi).skip(body_start) {
        if t.kind != Kind::Punct {
            continue;
        }
        if t.is('(') || t.is('[') || t.is('{') {
            depth += 1;
        } else if t.is(')') || t.is(']') || t.is('}') {
            if depth == 0 {
                return i;
            }
            depth -= 1;
        } else if depth == 0 && (t.is(';') || t.is(',')) {
            return i;
        }
    }
    hi
}

/// The parameters a method declares: the types and names of its parameter
/// list. A parameter shadows a field of the same name.
fn params(toks: &[Tok], paren: usize) -> Vec<Var> {
    let Some(close) = match_paren(toks, paren) else { return Vec::new() };
    let mut groups: Vec<Vec<usize>> = vec![vec![]];
    let mut angle = 0i32;
    let mut paren_depth = 0i32;
    for (i, t) in toks.iter().enumerate().take(close).skip(paren + 1) {
        if t.kind == Kind::Punct {
            if t.is('<') {
                angle += 1;
            } else if t.is('>') {
                angle -= 1;
            } else if t.is('(') {
                paren_depth += 1;
            } else if t.is(')') {
                paren_depth -= 1;
            } else if t.is(',') && angle <= 0 && paren_depth == 0 {
                groups.push(vec![]);
                continue;
            }
        }
        groups.last_mut().expect("a group is always open").push(i);
    }
    groups.iter().filter_map(|g| declarator(toks, &without_annotations(toks, g), None)).collect()
}

/// The tokens of a declaration without the annotations in front of it: an
/// annotation's arguments are not part of the declaration.
fn without_annotations(toks: &[Tok], group: &[usize]) -> Vec<usize> {
    let mut k = 0;
    while k < group.len() && toks[group[k]].is('@') {
        k += 1;
        if k < group.len() && toks[group[k]].kind == Kind::Ident {
            k += 1;
        }
        if k < group.len() && toks[group[k]].is('(') {
            let mut depth = 0i32;
            while k < group.len() {
                if toks[group[k]].is('(') {
                    depth += 1;
                } else if toks[group[k]].is(')') {
                    depth -= 1;
                    if depth == 0 {
                        k += 1;
                        break;
                    }
                }
                k += 1;
            }
        }
    }
    group[k..].to_vec()
}

/// The end of the first argument of a call: the comma that ends it, or the
/// call's closing parenthesis.
fn first_argument_end(toks: &[Tok], lo: usize, close: usize) -> usize {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().take(close).skip(lo) {
        if t.kind != Kind::Punct {
            continue;
        }
        if t.is('(') || t.is('[') {
            depth += 1;
        } else if t.is(')') || t.is(']') {
            depth -= 1;
        } else if t.is(',') && depth == 0 {
            return i;
        }
    }
    close
}

/// The value of the expression at `from..end`, when it is exactly one string
/// literal. An expression that is more (`"a" + b`) is not read.
fn single_literal(toks: &[Tok], from: usize, end: usize) -> Option<String> {
    if end == from + 1 && toks[from].kind == Kind::Str {
        return Some(toks[from].text.clone());
    }
    None
}

/// The end of a declarator's value: the comma that ends it, or the
/// semicolon that ends the statement.
fn declarator_end(toks: &[Tok], from: usize, hi: usize) -> usize {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().take(hi).skip(from) {
        if t.kind != Kind::Punct {
            continue;
        }
        if t.is('(') || t.is('[') {
            depth += 1;
        } else if t.is(')') || t.is(']') {
            depth -= 1;
        } else if depth == 0 && (t.is(',') || t.is(';')) {
            return i;
        }
    }
    hi
}

/// Whether a call on `receiver` names a statement: the receiver is declared
/// with a known helper type, or is named like one.
fn is_dao_receiver(receiver: &str, scope: &Scope) -> bool {
    if scope.types.get(receiver).is_some_and(|ty| DAO_RECEIVERS.contains(&ty.as_str())) {
        return true;
    }
    let lower = receiver.to_ascii_lowercase();
    DAO_RECEIVER_NAMES.contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::{parse_class, resolve_receiver_class, resolve_receiver_type, statement_refs};

    const REPOSITORY: &str = r#"package com.dcits.cisp.repository;

import com.dcits.cisp.entity.IspSignBusiInfo;

public class IspSignBusiInfoRepository {
    private DaoSupport daoSupport;

    public void updateAfairByPkNo(IspSignBusiInfo info) {
        daoSupport.update(IspSignBusiInfo.class.getName().concat(".updateByPkNo"), info);
    }
}
"#;

    #[test]
    fn parses_dao_support_class_get_name_statement() {
        let refs = statement_refs(REPOSITORY, "updateAfairByPkNo");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.dcits.cisp.entity.IspSignBusiInfo");
        assert_eq!(refs[0].id, "updateByPkNo");
    }

    #[test]
    fn takes_the_class_name_from_the_import() {
        let source = r#"package com.acme.repository;

import com.other.entity.OtherEntity;

public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update(OtherEntity.class.getName().concat(".insertOrder"), order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.other.entity.OtherEntity");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn falls_back_to_the_file_package_without_an_import() {
        let source = r#"package com.acme.entity;

public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update(OrderEntity.class.getName().concat(".insertOrder"), order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.entity.OrderEntity");
    }

    #[test]
    fn reads_a_call_through_this() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        this.daoSupport.update("com.acme.Mapper.insertOrder", order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn parses_full_literal_statement() {
        let source = r#"public class OrderRepository {
    private SqlSession sqlSession;

    public void findById() {
        sqlSession.selectOne("com.acme.Mapper.selectById", param);
    }
}
"#;
        let refs = statement_refs(source, "findById");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "selectById");
    }

    #[test]
    fn parses_concatenated_literal_statement() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update("com.acme.Mapper." + "insertOrder", order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn resolves_a_wildcard_import() {
        let source = r#"package com.acme.repository;

import com.acme.entity.*;

public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update(OrderEntity.class.getName().concat(".insertOrder"), order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.entity.OrderEntity");
    }

    #[test]
    fn finds_a_statement_inside_a_helper_calls_arguments() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update(daoSupport.selectOne("com.acme.Mapper.selectById"), order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "selectById");
    }

    #[test]
    fn reads_a_repository_with_comments_and_annotations() {
        let source = r#"package com.acme.repository;

import com.acme.entity.OrderEntity;

/** The order repository. */
@Repository
public class OrderRepository {
    // The helper that runs the statements.
    private DaoSupport daoSupport;

    /** Saves the order. */
    @Override
    @Transactional
    public void save(OrderEntity order) {
        // The statement lives in OrderMapper.xml.
        daoSupport.update(OrderEntity.class.getName().concat(".insertOrder"), order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.entity.OrderEntity");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn ignores_unknown_dynamic_statement() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(String statementId) {
        daoSupport.update(statementId, order);
        daoSupport.update(buildKey(), order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn ignores_receivers_that_are_not_dao_helpers() {
        let source = r#"public class OrderRepository {
    private Helper helper;

    public void save() {
        helper.update("com.acme.Mapper.insertOrder", order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn finds_a_statement_in_a_nested_call() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        wrap(daoSupport.update("com.acme.Mapper.insertOrder", order));
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn drops_a_constant_that_was_reassigned() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        final String id = "insertOrder";
        id = dynamicId();
        daoSupport.update("com.acme.Mapper." + id, order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn keeps_a_constant_that_is_used_before_it_is_reassigned() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        final String id = "insertOrder";
        daoSupport.update("com.acme.Mapper." + id, order);
        id = dynamicId();
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn keeps_a_final_local_constant() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        final String id = "insertOrder";
        daoSupport.update("com.acme.Mapper." + id, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn ignores_a_local_that_is_not_final() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        String id = "insertOrder";
        daoSupport.update("com.acme.Mapper." + id, order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn ignores_a_field_that_is_not_final_and_is_reassigned_elsewhere() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;
    private String key = "com.acme.Mapper.insertOrder";

    public void save() {
        daoSupport.update(key, order);
    }

    public void refresh() {
        key = dynamicKey();
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn keeps_a_final_field_constant() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;
    private final String key = "com.acme.Mapper.insertOrder";

    public void save() {
        daoSupport.update(key, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn a_local_without_a_literal_shadows_a_field_constant() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;
    private String key = "com.acme.Mapper.insertOrder";

    public void save() {
        String key = dynamicKey();
        daoSupport.update(key, order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn resolves_receiver_type_from_field_and_local_declarations() {
        assert_eq!(resolve_receiver_type(REPOSITORY, "daoSupport").as_deref(), Some("DaoSupport"));
        let source = r#"public class OrderRepository {
    public void save() {
        SqlSession sqlSession = openSession();
        sqlSession.selectOne("com.acme.Mapper.selectById");
    }
}
"#;
        assert_eq!(resolve_receiver_type(source, "sqlSession").as_deref(), Some("SqlSession"));
    }

    #[test]
    fn reports_no_type_for_an_ambiguous_receiver() {
        let source = r#"public class MigrateStep {
    private UserRepository repo;

    public void migrate() {
        OtherRepository repo = openOther();
        repo.save();
    }

    public void refresh() {
        repo.save();
    }
}
"#;
        assert_eq!(resolve_receiver_type(source, "repo"), None);
    }

    #[test]
    fn reports_the_type_when_the_declarations_agree() {
        let source = r#"public class MigrateStep {
    private UserRepository repo;

    public void migrate() {
        UserRepository repo = openUser();
        repo.save();
    }
}
"#;
        assert_eq!(resolve_receiver_type(source, "repo").as_deref(), Some("UserRepository"));
    }

    #[test]
    fn resolves_the_receiver_class_through_the_import() {
        let source = r#"package cn.com.uccb.isp.batch.step;

import cn.com.uccb.isp.repository.IspSignBusiInfoRepository;

public class IspOrgRevamegMigrateStep {
    private IspSignBusiInfoRepository ispSignBusiInfoRepository;

    public void migrate() {
        ispSignBusiInfoRepository.updateAfairByPkNo(info);
    }
}
"#;
        assert_eq!(
            resolve_receiver_class(source, "ispSignBusiInfoRepository").as_deref(),
            Some("cn.com.uccb.isp.repository.IspSignBusiInfoRepository")
        );
        // A qualified type is taken as it is written.
        let source = r#"public class MigrateStep {
    private cn.com.uccb.isp.repository.IspSignBusiInfoRepository repo;
}
"#;
        assert_eq!(
            resolve_receiver_class(source, "repo").as_deref(),
            Some("cn.com.uccb.isp.repository.IspSignBusiInfoRepository")
        );
    }

    #[test]
    fn reports_no_class_for_an_ambiguous_receiver() {
        let source = r#"public class MigrateStep {
    private UserRepository repo;

    public void migrate() {
        OtherRepository repo = openOther();
        repo.save();
    }
}
"#;
        assert_eq!(resolve_receiver_class(source, "repo"), None);
    }

    #[test]
    fn reads_class_name_and_imports() {
        let class = parse_class(REPOSITORY);
        assert_eq!(class.name.as_deref(), Some("com.dcits.cisp.repository.IspSignBusiInfoRepository"));
        assert_eq!(
            class.imports.get("IspSignBusiInfo").map(String::as_str),
            Some("com.dcits.cisp.entity.IspSignBusiInfo")
        );
        assert_eq!(class.methods.len(), 1);
        assert_eq!(class.methods[0].name.name, "updateAfairByPkNo");
    }

    #[test]
    fn statement_range_covers_the_statement_id() {
        let refs = statement_refs(REPOSITORY, "updateAfairByPkNo");
        let range = refs[0].range;
        let start = openidea_plugin::text::offset(REPOSITORY, range.start).unwrap();
        let end = openidea_plugin::text::offset(REPOSITORY, range.end).unwrap();
        assert_eq!(&REPOSITORY[start..end], "updateByPkNo");
    }

    #[test]
    fn ignores_a_constant_that_comes_from_an_assignment() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        String key;
        key = "com.acme.Mapper.selectById";
        daoSupport.update(key, order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn a_parameter_shadows_a_field_constant() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;
    private final String key = "com.acme.Mapper.insertOrder";

    public void save(String key) {
        daoSupport.update(key, order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn a_parameter_shadows_a_field_receiver() {
        let source = r#"public class MigrateStep {
    private UserRepository repo;

    public void migrate(OtherRepository repo) {
        repo.save();
    }
}
"#;
        assert_eq!(resolve_receiver_type(source, "repo"), None);
    }

    #[test]
    fn ignores_an_initializer_that_is_not_a_single_literal() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(String suffix) {
        final String key = "com.acme.Mapper.selectById" + suffix;
        daoSupport.update(key, order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn restores_the_outer_constant_after_a_block() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;
    private final String key = "com.acme.Mapper.insertOrder";

    public void save() {
        {
            final String key = "com.acme.Mapper.otherId";
            daoSupport.update(key, order);
        }
        daoSupport.update(key, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        // The block's own constant is used inside the block; after the block
        // the field's constant is back.
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "otherId");
        assert_eq!(refs[1].namespace, "com.acme.Mapper");
        assert_eq!(refs[1].id, "insertOrder");
    }

    #[test]
    fn does_not_guess_between_two_wildcard_imports() {
        let source = r#"package com.acme.repository;

import com.a.entity.*;
import com.b.entity.*;

public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update(OrderEntity.class.getName().concat(".insertOrder"), order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn reads_the_first_top_level_class() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update("com.acme.Mapper.insertOrder", order);
    }
}

class Helper {
    private DaoSupport daoSupport;

    public void other() {
        daoSupport.update("com.acme.Mapper.otherStatement", order);
    }
}
"#;
        let class = parse_class(source);
        assert_eq!(class.name.as_deref(), Some("OrderRepository"));
        assert_eq!(statement_refs(source, "save").len(), 1);
        assert!(statement_refs(source, "other").is_empty());
    }

    #[test]
    fn reads_the_public_class_among_several_types() {
        let source = r#"class Helper {
    public void other() {
    }
}

public final class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update("com.acme.Mapper.insertOrder", order);
    }
}
"#;
        let class = parse_class(source);
        assert_eq!(class.name.as_deref(), Some("OrderRepository"));
        assert_eq!(statement_refs(source, "save").len(), 1);
        assert!(statement_refs(source, "other").is_empty());
    }

    #[test]
    fn an_annotated_parameter_shadows_a_field_constant() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;
    private final String key = "com.acme.Mapper.insertOrder";

    public void save(@Anno(value = "x") String key) {
        daoSupport.update(key, order);
    }
}
"#;
        assert!(statement_refs(source, "save").is_empty());
    }

    #[test]
    fn an_annotated_parameter_takes_part_in_the_receiver_types() {
        let source = r#"public class MigrateStep {
    private UserRepository repo;

    public void migrate(@Anno(value = "x") OtherRepository repo) {
        repo.save();
    }
}
"#;
        assert_eq!(resolve_receiver_type(source, "repo"), None);
    }

    #[test]
    fn reads_a_public_non_sealed_class() {
        let source = r#"class Helper {
}

public non-sealed class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        daoSupport.update("com.acme.Mapper.insertOrder", order);
    }
}
"#;
        let class = parse_class(source);
        assert_eq!(class.name.as_deref(), Some("OrderRepository"));
        assert_eq!(statement_refs(source, "save").len(), 1);
    }

    #[test]
    fn reads_a_multi_declarator_final_local() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        final String key = "com.acme.Mapper.selectById", other = "x";
        daoSupport.update(key, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "selectById");
    }

    #[test]
    fn reads_a_call_inside_a_local_variable_initializer() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save() {
        String value = daoSupport.selectOne("com.acme.Mapper.selectById");
        daoSupport.update(value, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "selectById");
    }

    #[test]
    fn a_declaration_is_not_a_reassignment() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;
    private final String key = "com.acme.Mapper.insertOrder";

    public void save() {
        final String key = "com.acme.Mapper.selectById";
        daoSupport.update(key, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "selectById");
    }

    #[test]
    fn a_lambda_parameter_shadows_an_outer_constant() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(OrderEntity order) {
        final String key = "com.acme.Mapper.insertOrder";
        Function<String, Object> f = key -> daoSupport.update(key, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 0);
    }

    #[test]
    fn a_parenthesized_lambda_parameter_shadows_an_outer_constant() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(OrderEntity order) {
        final String key = "com.acme.Mapper.insertOrder";
        Function<String, Object> f = (key) -> daoSupport.update(key, order);
        BiFunction<String, OrderEntity, Object> g = (String key, OrderEntity row) -> daoSupport.update(key, row);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 0);
    }

    #[test]
    fn restores_the_outer_constant_after_a_lambda() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(OrderEntity order) {
        final String key = "com.acme.Mapper.insertOrder";
        Function<String, Object> f = key -> daoSupport.update(key, order);
        daoSupport.update(key, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "insertOrder");
    }

    #[test]
    fn a_lambda_parameter_shadows_an_outer_constant_in_a_block_body() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(OrderEntity order) {
        final String key = "com.acme.Mapper.insertOrder";
        Consumer<String> f = key -> {
            daoSupport.update(key, order);
        };
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 0);
    }

    #[test]
    fn a_lambda_parameter_shadows_an_outer_constant_in_a_call_argument() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(OrderEntity order) {
        final String key = "com.acme.Mapper.insertOrder";
        orders.forEach(key -> daoSupport.update(key, order));
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 0);
    }

    #[test]
    fn a_lambda_parameter_leaves_the_other_names_alone() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(OrderEntity order) {
        final String key = "com.acme.Mapper.insertOrder";
        final String other = "com.acme.Mapper.selectById";
        Consumer<String> f = key -> daoSupport.update(other, order);
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].namespace, "com.acme.Mapper");
        assert_eq!(refs[0].id, "selectById");
    }

    #[test]
    fn a_switch_case_arrow_names_no_parameter() {
        let source = r#"public class OrderRepository {
    private DaoSupport daoSupport;

    public void save(OrderEntity order) {
        switch (order.getType()) {
            case 1 -> daoSupport.update("com.acme.Mapper.selectById", order);
            default -> daoSupport.update("com.acme.Mapper.insertOrder", order);
        }
    }
}
"#;
        let refs = statement_refs(source, "save");
        assert_eq!(refs.len(), 2);
    }
}
