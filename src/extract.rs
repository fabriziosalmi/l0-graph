//! Per-language extraction of declarations, imports, calls and embedded SQL.

use std::collections::HashSet;
use std::sync::Arc;

use crate::blocks::{BlockEnd, BraceIndex, Header, PythonBlocks};
use crate::homonyms::{tell_apart, Homonym, Homonyms, Place, Surroundings};
use crate::model::{
    edge_weight, import_weight, node_weight, printable, EdgeKind, FileExtract, Language, NodeKind,
    RawEdge, RawImport, RawNode,
};
use crate::modules::THIS_FILE;
use crate::sanitize::{sanitize_and_extract_strings, strings_on, StringLiteral};
use crate::scanner::{fnv1a_64, without_bom};

/// Memory one file may take in the graph. What does not fit is left out and reported.
pub const MAX_FILE_WEIGHT: usize = 16 * 1024 * 1024;
/// A line counts for the innermost functions around it, up to this many.
const MAX_OWNERS: usize = 8;
/// Open functions looked at to find those.
const MAX_OWNER_LOOKBACK: usize = 64;
/// Longer names are not names.
const MAX_NAME: usize = 256;
/// Lines joined to read one import statement. What is longer is reported as not read.
const MAX_IMPORT_LINES: usize = 10_000;
const MAX_IMPORT_BYTES: usize = 512 * 1024;
/// Names one `use` may bring in.
const MAX_USE_NAMES: usize = 10_000;
/// Lines joined to read the head of a class, of an `impl` or an attribute.
const MAX_HEAD_LINES: usize = 20;
/// Bytes read back to find where `<...>` or `(...)` opens.
const MAX_SCAN_BACK: usize = 256;

/// A function and the part of the file that is its own.
struct FnSpan {
    id: Arc<str>,
    name: String,
    /// The type it is a method of.
    owner: Option<String>,
    is_test: bool,
    line: usize,
    end_line: usize,
    /// Calls before this offset on the first line belong to the signature.
    body_col: usize,
    receiver: Option<String>,
}

/// Collects what one file yields, within its budget.
struct Sink {
    path: Arc<str>,
    file_id: Arc<str>,
    is_test: bool,
    nodes: Vec<RawNode>,
    edges: Vec<RawEdge>,
    imports: Vec<RawImport>,
    fns: Vec<FnSpan>,
    /// First and last line of every inline module (Rust).
    inline_mods: Vec<(usize, usize)>,
    /// What encloses declarations, to tell those with the same name apart.
    places: Vec<Place>,
    /// Nodes that declare a function without its body.
    bodyless: HashSet<usize>,
    /// Nodes whose body opens and never closes.
    unclosed: Vec<usize>,
    left: usize,
    partial: bool,
    /// A statement was too long to be read to its end.
    cut: bool,
}

/// A declaration about to become a node.
struct Decl<'a> {
    kind: NodeKind,
    /// Prefix of the identifier: `fn`, `class`, `interface`, `symbol`.
    space: &'a str,
    owner: Option<&'a str>,
    name: &'a str,
    line: usize,
    end: BlockEnd,
    is_test: bool,
}

impl Sink {
    fn new(rel_path: &str) -> Self {
        Sink {
            path: Arc::from(rel_path),
            file_id: Arc::from(format!("file:{rel_path}")),
            is_test: is_test_filepath(rel_path),
            nodes: Vec::new(),
            edges: Vec::new(),
            imports: Vec::new(),
            fns: Vec::new(),
            inline_mods: Vec::new(),
            places: Vec::new(),
            bodyless: HashSet::new(),
            unclosed: Vec::new(),
            left: MAX_FILE_WEIGHT,
            partial: false,
            cut: false,
        }
    }

    fn pay(&mut self, weight: usize) -> bool {
        if weight > self.left {
            self.left = 0;
            self.partial = true;
            return false;
        }
        self.left -= weight;
        true
    }

    fn node(&mut self, node: RawNode) -> bool {
        let fits = self.pay(node_weight(&node));
        if fits {
            self.nodes.push(node);
        }
        fits
    }

    fn edge(
        &mut self,
        from_id: &Arc<str>,
        to: String,
        qualifier: Option<String>,
        kind: EdgeKind,
        line: usize,
    ) {
        let edge = RawEdge {
            from_id: from_id.clone(),
            to_target: to,
            qualifier,
            kind,
            line,
        };
        if self.pay(edge_weight(&edge)) {
            self.edges.push(edge);
        }
    }

    fn import(&mut self, module: &str, symbol: &str, local: &str, line: usize) {
        if [module, symbol, local].iter().any(|s| s.len() > MAX_NAME) {
            self.cut = true;
            return;
        }
        let import = RawImport {
            module: printable(module),
            symbol: printable(symbol),
            local: printable(local),
            line,
        };
        if self.pay(import_weight(&import)) {
            self.imports.push(import);
        }
    }

    /// Adds the node and the edge that defines it; returns its identifier.
    fn declare(&mut self, d: Decl, parent: &Arc<str>) -> Option<Arc<str>> {
        let id = match d.owner {
            Some(owner) => format!("{}:{}::{owner}::{}", d.space, self.path, d.name),
            None => format!("{}:{}::{}", d.space, self.path, d.name),
        };
        let end_line = last_line(d.end).max(d.line);
        let added = self.node(RawNode {
            id: id.clone(),
            name: d.name.to_string(),
            kind: d.kind,
            file: self.path.clone(),
            line: d.line,
            end_line,
            is_test: d.is_test,
        });
        if !added {
            return None;
        }
        if end_line == usize::MAX {
            self.unclosed.push(self.nodes.len() - 1);
        }
        if matches!(d.end, BlockEnd::NoBody(_)) {
            self.bodyless.insert(self.nodes.len() - 1);
        }
        if d.kind != NodeKind::Struct {
            self.place(d.name, d.line, end_line);
        }
        self.edge(parent, id.clone(), None, EdgeKind::Defines, d.line);
        Some(Arc::from(id))
    }

    fn place(&mut self, name: &str, first: usize, last: usize) {
        let name = name.to_string();
        self.places.push(Place { name, first, last });
    }

    fn function(
        &mut self,
        d: Decl,
        parent: &Arc<str>,
        body_col: usize,
        receiver: Option<String>,
    ) -> Option<Arc<str>> {
        let (name, line, is_test) = (d.name.to_string(), d.line, d.is_test);
        let owner = d.owner.map(str::to_string);
        let id = self.declare(d, parent)?;
        self.fns.push(FnSpan {
            id: id.clone(),
            name,
            owner,
            is_test,
            line,
            end_line: self.nodes.last().map_or(line, |n| n.end_line),
            body_col,
            receiver,
        });
        Some(id)
    }

    fn endpoint(&mut self, line: usize, label: &str, handler: &Arc<str>) {
        let label: String = printable(label).chars().take(MAX_NAME).collect();
        let id = format!("endpoint:{}::{label}", self.path);
        let added = self.node(RawNode {
            id: id.clone(),
            name: label,
            kind: NodeKind::Endpoint,
            file: self.path.clone(),
            line,
            end_line: line,
            is_test: false,
        });
        if added {
            self.edge(
                &Arc::from(id),
                handler.to_string(),
                None,
                EdgeKind::Calls,
                line,
            );
        }
    }

    /// A body that never closes ends before the next declaration: one missing brace must
    /// not hand the rest of the file to every function above it.
    fn close_open_bodies(&mut self, total_lines: usize) {
        let mut starts: Vec<usize> = self
            .nodes
            .iter()
            .filter(|n| !matches!(n.kind, NodeKind::File | NodeKind::Endpoint))
            .map(|n| n.line)
            .collect();
        starts.sort_unstable();
        let end_for = |line: usize| {
            let next = starts.partition_point(|&s| s <= line);
            starts.get(next).map_or(total_lines, |s| s - 1).max(line)
        };
        for &i in &self.unclosed {
            let end = end_for(self.nodes[i].line);
            self.nodes[i].end_line = end;
        }
        for f in self.fns.iter_mut().filter(|f| f.end_line == usize::MAX) {
            f.end_line = end_for(f.line);
        }
        for p in self.places.iter_mut().filter(|p| p.last == usize::MAX) {
            p.last = end_for(p.first);
        }
    }

    /// Gives the declarations that share a name their own identifiers.
    fn tell_apart(&mut self, lang: Language, braces: Option<&BraceIndex>) -> Homonyms {
        let homonyms = tell_apart(
            &mut self.nodes,
            &mut self.edges,
            &Surroundings {
                lang,
                path: &self.path,
                places: &self.places,
                braces,
                bodyless: &self.bodyless,
            },
        );
        for f in &mut self.fns {
            if let Some(id) = homonyms.id_of(&qualified(f.owner.as_deref(), &f.name), f.line) {
                f.id = id;
            }
        }
        homonyms
    }
}

fn last_line(end: BlockEnd) -> usize {
    match end {
        BlockEnd::At(line) | BlockEnd::NoBody(line) => line,
        BlockEnd::Unclosed => usize::MAX,
    }
}

fn qualified(owner: Option<&str>, name: &str) -> String {
    match owner {
        Some(owner) => format!("{owner}::{name}"),
        None => name.to_string(),
    }
}

pub fn extract_file(rel_path: &str, lang: Language, src: &str) -> FileExtract {
    let hash = fnv1a_64(src.as_bytes());
    let src = without_bom(src);
    let (clean, strings) = sanitize_and_extract_strings(src, lang);
    let total_lines = src.lines().count().max(1);
    let mut lines: Vec<&str> = Vec::with_capacity(total_lines);
    lines.extend(clean.lines());

    let mut sink = Sink::new(rel_path);
    let file_node = RawNode {
        id: sink.file_id.to_string(),
        name: rel_path.to_string(),
        kind: NodeKind::File,
        file: sink.path.clone(),
        line: 1,
        end_line: total_lines,
        is_test: sink.is_test,
    };
    sink.node(file_node);

    let mut braces = (lang != Language::Python).then(|| BraceIndex::new(&lines));
    match (lang, &mut braces) {
        (Language::Rust, Some(braces)) => extract_rust(&mut sink, braces, &lines, &strings),
        (Language::TypeScript | Language::JavaScript, Some(braces)) => {
            extract_ts_js(&mut sink, braces, &lines, &strings)
        }
        (Language::Go, Some(braces)) => extract_go(&mut sink, braces, &lines, &strings),
        (Language::Sql, _) => extract_sql(&mut sink, &lines),
        _ => extract_python(&mut sink, &lines, &strings),
    }
    sink.partial |= braces.as_ref().is_some_and(BraceIndex::exhausted);
    sink.close_open_bodies(total_lines);
    if lang != Language::Sql {
        let homonyms = sink.tell_apart(lang, braces.as_ref());
        extract_bodies(&mut sink, lang, &lines, &strings, &homonyms);
    }

    FileExtract {
        path: sink.path,
        lang,
        hash,
        lines: total_lines,
        nodes: sink.nodes,
        edges: sink.edges,
        imports: sink.imports,
        partial: sink.partial || sink.cut,
    }
}

fn is_test_filepath(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let script = name
        .rsplit_once('.')
        .and_then(|(_, ext)| Language::from_extension(ext))
        .is_some_and(|l| matches!(l, Language::TypeScript | Language::JavaScript));
    let in_dir = |dir: &str| lower.split('/').rev().skip(1).any(|seg| seg == dir);

    in_dir("tests")
        || in_dir("__tests__")
        || ["_test.rs", "_test.py", "_test.go"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || name.starts_with("test_")
        || name == "tests.rs"
        || (script && (stem.ends_with(".test") || stem.ends_with(".spec") || in_dir("test")))
}

/// Offset after the first `)` that follows `name`, where the body can begin.
fn after_params(line: &str, name: &str) -> usize {
    line.find(name)
        .and_then(|at| line[at..].find(')').map(|p| at + p + 1))
        .unwrap_or(usize::MAX)
}

/// Joins a statement that goes on over the next lines, until `done` says that a line,
/// given with its index, completes it. The flag is false when it is too long to be read.
fn join_statement(
    lines: &[&str],
    idx: usize,
    mut done: impl FnMut(&str, usize) -> bool,
) -> (String, bool) {
    let mut joined = String::new();
    for (k, line) in lines.iter().enumerate().skip(idx) {
        // A statement that never ends stops at the next one, so no line is read twice.
        let t = line.trim();
        let begins_another = ["import ", "use ", "pub use ", "export "]
            .iter()
            .any(|kw| t.starts_with(kw))
            || (t.starts_with("from ") && t.contains(" import"));
        if k > idx && begins_another {
            break;
        }
        if k - idx >= MAX_IMPORT_LINES || joined.len() + t.len() > MAX_IMPORT_BYTES {
            return (joined, false);
        }
        joined.push(' ');
        joined.push_str(t);
        if done(t, k) {
            break;
        }
    }
    (joined, true)
}

fn first_word(t: &str) -> &str {
    t.split([' ', '<', '(']).next().unwrap_or(t)
}

/// The head of a declaration or an attribute, up to the line where `done` holds.
fn join_head(lines: &[&str], idx: usize, done: impl Fn(&str) -> bool) -> String {
    let mut joined = lines[idx].trim().to_string();
    let keyword = first_word(&joined).to_string();
    for line in lines.iter().skip(idx + 1).take(MAX_HEAD_LINES) {
        // One that never ends stops at the next one, so no line is read many times.
        let t = line.trim();
        if done(&joined) || first_word(t) == keyword {
            break;
        }
        joined.push(' ');
        joined.push_str(t);
    }
    joined
}

fn extract_rust(
    sink: &mut Sink,
    braces: &mut BraceIndex,
    lines: &[&str],
    strings: &[StringLiteral],
) {
    let mut pending_test_attr = false;
    let mut pending_endpoint: Option<(usize, String)> = None;
    let mut in_test_mod_until = 0usize;
    // (type name, its id, last line)
    let mut active_impl: Option<(String, Arc<str>, usize)> = None;
    // Last lines of the inline modules around the current line.
    let mut inline_mods: Vec<usize> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        if sink.partial {
            break;
        }
        let line_no = idx + 1;
        if active_impl
            .as_ref()
            .is_some_and(|(_, _, end)| line_no > *end)
        {
            active_impl = None;
        }
        while inline_mods.last().is_some_and(|end| line_no > *end) {
            inline_mods.pop();
        }

        let t = line.trim();
        if t.is_empty() {
            continue;
        }

        if let Some(attribute) = t.strip_prefix("#[") {
            let whole = if t.starts_with("#[cfg(") && !t.contains(']') {
                join_head(lines, idx, |head| head.contains(']'))
            } else {
                t.to_string()
            };
            if is_test_cfg(&whole) {
                pending_test_attr = true;
                in_test_mod_until =
                    in_test_mod_until.max(last_line(braces.end_of(idx, Header::Free)));
            } else if is_test_attribute(t) {
                pending_test_attr = true;
            }
            // Actix / Rocket route attributes: #[get("/path")]
            for method in ["get", "post", "put", "delete", "patch"] {
                let route = attribute.strip_prefix(method);
                if route.is_some_and(|rest| rest.starts_with('(')) {
                    if let Some(s) = strings_on(strings, line_no).first() {
                        pending_endpoint =
                            Some((line_no, format!("{} {}", method.to_uppercase(), s.value)));
                    }
                }
            }
            continue;
        }

        let item = strip_rust_visibility(t);

        // `mod engine;` declares a file, `mod tests {` opens a module in this one.
        if let Some(rest) = item.strip_prefix("mod ") {
            let name = first_ident(rest.trim());
            if rest.trim_end().ends_with(';') {
                if !name.is_empty() && inline_mods.is_empty() {
                    sink.import("mod", name, name, line_no);
                }
            } else {
                let end = last_line(braces.end_of(idx, Header::Free));
                inline_mods.push(end);
                sink.inline_mods.push((line_no, end));
                sink.place(name, line_no, end);
            }
            pending_test_attr = false;
            continue;
        }

        if let Some(rest) = item.strip_prefix("use ") {
            let (joined, whole) = if rest.contains(';') {
                (rest.to_string(), true)
            } else {
                join_statement(lines, idx, |line, _| line.contains(';'))
            };
            let tree = joined.split(';').next().unwrap_or("").trim();
            let tree = strip_rust_visibility(tree);
            let tree = tree.strip_prefix("use ").unwrap_or(tree);
            let mut found = Vec::new();
            sink.cut |= !expand_rust_use("", tree, 0, &mut found) || !whole;
            for (module, symbol, local) in found {
                let module = leave_inline_mods(&module, inline_mods.len());
                if !(module == "self" && symbol == "*") {
                    sink.import(&module, &symbol, &local, line_no);
                }
            }
            pending_test_attr = false;
            continue;
        }

        // impl Trait for Struct OR impl Struct
        if let Some(rest) = item
            .strip_prefix("unsafe ")
            .unwrap_or(item)
            .strip_prefix("impl")
        {
            if rest.starts_with(|c: char| c.is_whitespace() || c == '<') {
                let head = if rest.contains(['{', ';']) {
                    rest.to_string()
                } else {
                    let head = join_head(lines, idx, |head| head.contains(['{', ';']));
                    let at = head.find("impl").map_or(0, |p| p + "impl".len());
                    head[at..].to_string()
                };
                let head = head.split('{').next().unwrap_or("");
                let target = strip_leading_generics(head.trim());
                let end = last_line(braces.end_of(idx, Header::Free));
                let (trait_part, type_part) = match target.split_once(" for ") {
                    Some((tr, ty)) => (Some(tr), ty),
                    None => (None, target),
                };
                let type_name = last_path_ident(type_part);
                if !type_name.is_empty() {
                    let id: Arc<str> = Arc::from(format!("symbol:{}::{type_name}", sink.path));
                    if let Some(tr) = trait_part.map(last_path_ident).filter(|t| !t.is_empty()) {
                        sink.edge(&id, tr.to_string(), None, EdgeKind::Implements, line_no);
                    }
                    // `From<Error>` tells one `impl` of a type from another.
                    let of_trait: String = trait_part
                        .unwrap_or("")
                        .replace("::", ".")
                        .split_whitespace()
                        .collect();
                    sink.place(&of_trait, line_no, end);
                    active_impl = Some((type_name.to_string(), id, end));
                }
            }
        }

        // struct / enum / trait
        for (kw, kind) in [
            ("struct ", NodeKind::Struct),
            ("enum ", NodeKind::Struct),
            ("trait ", NodeKind::Trait),
        ] {
            let name = strip_rust_modifiers(t)
                .strip_prefix(kw)
                .map_or("", |rest| first_ident(rest.trim()));
            if !name.is_empty() {
                let end = braces.end_of(idx, Header::Free);
                let is_test = sink.is_test || line_no <= in_test_mod_until;
                let parent = sink.file_id.clone();
                sink.declare(
                    Decl {
                        kind,
                        space: "symbol",
                        owner: None,
                        name,
                        line: line_no,
                        end,
                        is_test,
                    },
                    &parent,
                );
            }
        }

        // fn declarations
        let name = strip_rust_modifiers(t)
            .strip_prefix("fn ")
            .map_or("", |rest| first_ident(rest.trim()));
        if !name.is_empty() {
            let is_test = sink.is_test || pending_test_attr || line_no <= in_test_mod_until;
            let (owner, parent) = match &active_impl {
                Some((type_name, type_id, _)) => (Some(type_name.as_str()), type_id.clone()),
                None => (None, sink.file_id.clone()),
            };
            let id = sink.function(
                Decl {
                    kind: NodeKind::Function,
                    space: "fn",
                    owner,
                    name,
                    line: line_no,
                    end: braces.end_of(idx, Header::Free),
                    is_test,
                },
                &parent,
                after_params(line, name),
                None,
            );
            if let (Some((ep_line, label)), Some(id)) = (pending_endpoint.take(), id) {
                sink.endpoint(ep_line, &label, &id);
            }
        }
        pending_test_attr = false;
    }
}

/// `#[test]`, `#[tokio::test(...)]`, `#[rstest]`, `#[test_case(...)]`, `#[bench]`.
fn is_test_attribute(t: &str) -> bool {
    let path = t[2..].split(['(', ']', ' ']).next().unwrap_or("");
    let name = path.rsplit("::").next().unwrap_or(path);
    matches!(
        name,
        "test" | "rstest" | "test_case" | "bench" | "quickcheck"
    ) || name.ends_with("_test")
}

/// True for a `#[cfg(...)]` that only holds in a test build: `test`, `all(test, unix)`,
/// not `any(test, feature = "x")`.
fn is_test_cfg(t: &str) -> bool {
    t.strip_prefix("#[cfg(")
        .and_then(|rest| rest.rsplit_once(")]"))
        .is_some_and(|(predicate, _)| needs_test(predicate, true, 0))
}

/// Whether `predicate` being `value` takes a test build.
fn needs_test(predicate: &str, value: bool, depth: usize) -> bool {
    let predicate = predicate.trim();
    if predicate == "test" {
        return value;
    }
    let Some((name, inner)) = predicate
        .strip_suffix(')')
        .and_then(|p| p.split_once('('))
        .filter(|_| depth < 16)
    else {
        return false;
    };
    let mut level = 0usize;
    let mut parts = inner
        .split(|c| {
            match c {
                '(' => level += 1,
                ')' => level = level.saturating_sub(1),
                _ => {}
            }
            c == ',' && level == 0
        })
        .filter(|p| !p.trim().is_empty())
        .map(|p| needs_test(p, value, depth + 1))
        .peekable();
    match (name.trim(), value) {
        ("not", _) => needs_test(inner, !value, depth + 1),
        // One part is enough when all must hold, and it takes every part when any does.
        ("all", true) | ("any", false) => parts.any(|p| p),
        ("any", true) | ("all", false) => parts.peek().is_some() && parts.all(|p| p),
        _ => false,
    }
}

/// Flattens `a::{b, c as d, e::{self, f}}` into `(module, symbol, local name)`. False when
/// there is more than it reads.
fn expand_rust_use(
    prefix: &str,
    tree: &str,
    depth: usize,
    out: &mut Vec<(String, String, String)>,
) -> bool {
    if depth > 16 || out.len() >= MAX_USE_NAMES {
        return false;
    }
    let join = |a: &str, b: &str| {
        let b = b.trim().trim_matches(':');
        match (a.is_empty(), b.is_empty()) {
            (true, _) => b.to_string(),
            (_, true) => a.to_string(),
            _ => format!("{a}::{b}"),
        }
    };
    if let Some((base, rest)) = tree.split_once('{') {
        let inner = rest.rsplit_once('}').map_or(rest, |(inner, _)| inner);
        let base = join(prefix, base);
        let mut level = 0usize;
        let mut from = 0usize;
        let mut whole = true;
        for (i, b) in inner.bytes().enumerate() {
            match b {
                b'{' => level += 1,
                b'}' => level = level.saturating_sub(1),
                b',' if level == 0 => {
                    whole &= expand_rust_use(&base, &inner[from..i], depth + 1, out);
                    if !whole {
                        return false;
                    }
                    from = i + 1;
                }
                _ => {}
            }
        }
        return expand_rust_use(&base, &inner[from..], depth + 1, out);
    }
    let (path, alias) = match tree.split_once(" as ") {
        Some((path, alias)) => (path.trim(), Some(alias.trim())),
        None => (tree.trim(), None),
    };
    if path.is_empty() {
        return true;
    }
    let mut full = join(prefix, path);
    if path == "self" || path.ends_with("::self") {
        full.truncate(full.len().saturating_sub("::self".len()));
    }
    let (module, symbol) = full.rsplit_once("::").unwrap_or(("", &full));
    let local = match alias.unwrap_or(symbol) {
        "_" | "*" => "",
        name => name,
    };
    out.push((module.to_string(), symbol.to_string(), local.to_string()));
    true
}

/// Inside `mod tests {`, the first `super` is this file.
fn leave_inline_mods(path: &str, inline_depth: usize) -> String {
    let mut segs: Vec<&str> = path.split("::").collect();
    let supers = segs.iter().take_while(|s| **s == "super").count();
    let here = supers.min(inline_depth);
    if here > 0 {
        segs.drain(..here);
        if supers == here {
            segs.insert(0, "self");
        }
    }
    segs.join("::")
}

fn strip_leading_generics(s: &str) -> &str {
    if !s.starts_with('<') {
        return s;
    }
    let mut depth = 0i32;
    let mut prev = ' ';
    for (i, ch) in s.char_indices() {
        if ch == '<' {
            depth += 1;
        } else if ch == '>' && prev != '-' {
            depth -= 1;
            if depth == 0 {
                return s[i + 1..].trim();
            }
        }
        prev = ch;
    }
    s
}

/// `fmt::Display` -> `Display`, `&'a mut Foo<T>` -> `Foo`.
fn last_path_ident(s: &str) -> &str {
    let mut s = s.trim();
    while let Some(rest) = s.strip_prefix(['&', '!']) {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix('\'') {
        s = rest.split_once(' ').map_or("", |(_, after)| after.trim());
    }
    s = s.strip_prefix("mut ").unwrap_or(s);
    s = s.strip_prefix("dyn ").unwrap_or(s);
    let path = s
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
        .next()
        .unwrap_or("");
    first_ident(path.rsplit("::").next().unwrap_or(path))
}

fn strip_rust_visibility(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("pub ") {
        return rest.trim_start();
    }
    match s.strip_prefix("pub(").and_then(|rest| rest.split_once(')')) {
        Some((_, after)) => after.trim_start(),
        None => s,
    }
}

fn strip_rust_modifiers(s: &str) -> &str {
    let mut s = strip_rust_visibility(s);
    loop {
        let before = s;
        for m in ["default ", "async ", "const ", "unsafe ", "extern "] {
            if let Some(r) = s.strip_prefix(m) {
                s = r.trim_start();
            }
        }
        // extern "C": the sanitizer leaves the quotes.
        if let Some(r) = s.strip_prefix('"').and_then(|r| r.split_once('"')) {
            s = r.1.trim_start();
        }
        if s == before {
            return s;
        }
    }
}

fn extract_python(sink: &mut Sink, lines: &[&str], strings: &[StringLiteral]) {
    let mut blocks = PythonBlocks::new(lines);
    let mut pending_endpoint: Option<(usize, String)> = None;
    // The classes around the current line: (name, id, last line).
    let mut classes: Vec<(String, Arc<str>, usize)> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        if sink.partial {
            break;
        }
        let line_no = idx + 1;
        while classes.last().is_some_and(|(_, _, end)| line_no > *end) {
            classes.pop();
        }

        let t = line.trim();
        if t.is_empty() {
            continue;
        }

        // FastAPI / Flask route decorators: @app.get("/...") or @router.post("/...")
        if t.starts_with('@') {
            for method in ["get", "post", "put", "delete", "patch", "route"] {
                if !t.contains(&format!(".{method}(")) {
                    continue;
                }
                let here = strings_on(strings, line_no);
                let next = strings_on(strings, line_no + 1);
                let path = here
                    .first()
                    .or_else(|| next.first().filter(|_| t.ends_with('(')));
                // A path starts with `/`: `@mock.patch("app.db")` is not a route. A route
                // on the empty path has no literal to look at.
                let path = match path {
                    Some(s) if s.value.starts_with('/') => s.value.as_str(),
                    None if method != "patch" => "/",
                    _ => continue,
                };
                pending_endpoint = Some((line_no, format!("{} {path}", method.to_uppercase())));
            }
            continue;
        }

        if let Some(rest) = t.strip_prefix("from ") {
            if let Some((module, _)) = rest.split_once(" import") {
                let mut open = false;
                let (joined, whole) = join_statement(lines, idx, |line, _| {
                    open = (open || line.contains('(')) && !line.contains(')');
                    !open && !line.ends_with('\\')
                });
                sink.cut |= !whole;
                let names = joined.split_once(" import").map_or("", |(_, names)| names);
                for item in names.split(';').next().unwrap_or("").split(',') {
                    let item = item.trim_matches(|c: char| c.is_whitespace() || "()\\".contains(c));
                    let (symbol, local) = item.split_once(" as ").unwrap_or((item, item));
                    let local = if symbol == "*" { "" } else { local.trim() };
                    if !symbol.is_empty() {
                        sink.import(module.trim(), symbol.trim(), local, line_no);
                    }
                }
                continue;
            }
        } else if let Some(rest) = t.strip_prefix("import ") {
            for item in rest.split(';').next().unwrap_or("").split(',') {
                let (module, alias) = item.split_once(" as ").unwrap_or((item, ""));
                let module = module.trim();
                let local = match alias.trim() {
                    "" => module.rsplit('.').next().unwrap_or(module),
                    alias => alias,
                };
                if !module.is_empty() {
                    sink.import(module, "", local, line_no);
                }
            }
            continue;
        }

        // class Name(Base):
        if let Some(rest) = t.strip_prefix("class ") {
            let name = first_ident(rest.trim());
            if name.is_empty() {
                continue;
            }
            let end_line = blocks.end_of(idx);
            let is_test = sink.is_test || name.starts_with("Test");
            let parent = sink.file_id.clone();
            let id = sink.declare(
                Decl {
                    kind: NodeKind::Class,
                    space: "class",
                    owner: None,
                    name,
                    line: line_no,
                    end: BlockEnd::At(end_line),
                    is_test,
                },
                &parent,
            );
            let Some(id) = id else {
                break;
            };
            let head = if rest.contains('(') && !rest.contains(')') {
                join_head(lines, idx, |head| head.contains(')'))
            } else {
                rest.to_string()
            };
            let bases = head
                .split_once('(')
                .and_then(|(_, after)| after.split_once(')'))
                .map_or("", |(bases, _)| bases);
            for base in bases.split(',').filter(|b| !b.contains('=')) {
                let path = base.trim();
                let path = path.split('[').next().unwrap_or(path);
                let (module, base) = path.rsplit_once('.').unwrap_or(("", path));
                let base = first_ident(base);
                if !base.is_empty() && base != "object" {
                    let module = module.rsplit('.').next().unwrap_or(module);
                    let qualifier = Some(module.to_string()).filter(|m| !m.is_empty());
                    sink.edge(
                        &id,
                        base.to_string(),
                        qualifier,
                        EdgeKind::Implements,
                        line_no,
                    );
                }
            }
            classes.push((name.to_string(), id, end_line));
            continue;
        }

        // def / async def
        let name = t
            .strip_prefix("def ")
            .or_else(|| t.strip_prefix("async def "))
            .map_or("", |rest| first_ident(rest.trim()));
        if !name.is_empty() {
            let (owner, parent) = match classes.last() {
                Some((class, id, _)) => (Some(class.as_str()), id.clone()),
                None => (None, sink.file_id.clone()),
            };
            let is_test = sink.is_test
                || name.starts_with("test_")
                || owner.is_some_and(|class| class.starts_with("Test"));
            let id = sink.function(
                Decl {
                    kind: NodeKind::Function,
                    space: "fn",
                    owner,
                    name,
                    line: line_no,
                    end: BlockEnd::At(blocks.end_of(idx)),
                    is_test,
                },
                &parent,
                after_params(line, name),
                None,
            );
            if let (Some((ep_line, label)), Some(id)) = (pending_endpoint.take(), id) {
                sink.endpoint(ep_line, &label, &id);
            }
        }
    }
    sink.partial |= blocks.exhausted();
}

fn extract_ts_js(
    sink: &mut Sink,
    braces: &mut BraceIndex,
    lines: &[&str],
    strings: &[StringLiteral],
) {
    for (idx, line) in lines.iter().enumerate() {
        if sink.partial {
            break;
        }
        let line_no = idx + 1;
        let t = line.trim();
        if t.is_empty() {
            continue;
        }

        let import = ["import ", "import{", "import*", "import\""]
            .iter()
            .any(|p| t.starts_with(p));
        let export = [
            "export {",
            "export{",
            "export *",
            "export*",
            "export type {",
        ]
        .iter()
        .any(|p| t.starts_with(p));
        if import || export {
            extract_js_import(sink, lines, strings, idx);
            continue;
        }
        extract_js_require(sink, t, strings_on(strings, line_no), line_no);

        let default = t
            .strip_prefix("export default ")
            .map(|rest| rest.trim_start());
        let s = strip_ts_modifiers(t);
        let (kind, space, rest) = if let Some(rest) = s.strip_prefix("function") {
            let rest = rest.trim_start_matches([' ', '*']);
            (NodeKind::Function, "fn", rest)
        } else if let Some(rest) = s.strip_prefix("class ") {
            (NodeKind::Class, "class", rest)
        } else if let Some(rest) = s.strip_prefix("interface ") {
            (NodeKind::Interface, "interface", rest)
        } else {
            let declared = ["const ", "let ", "var "]
                .iter()
                .find_map(|kw| s.strip_prefix(kw))
                .map_or("", str::trim_start);
            let name = first_ident(declared);
            let value = if name.is_empty() {
                None
            } else {
                let col = declared.as_ptr() as usize - line.as_ptr() as usize + name.len();
                let value = braces.function_value(idx, col);
                match value {
                    Some(value) => Some(braces.value_end(idx, &value)),
                    // A value that is made with a function: `items.map((i) => ...)`.
                    None if declared.contains("=>") => {
                        let body_col = line.find("=>").map_or(0, |p| p + 2);
                        Some((braces.arrow_end(idx), body_col))
                    }
                    None => None,
                }
            };
            if let Some((end, body_col)) = value {
                let parent = sink.file_id.clone();
                let is_test = sink.is_test;
                sink.function(
                    Decl {
                        kind: NodeKind::Function,
                        space: "fn",
                        owner: None,
                        name,
                        line: line_no,
                        end,
                        is_test,
                    },
                    &parent,
                    body_col,
                    None,
                );
            } else if let Some(name) = default.map(first_ident).filter(|n| !n.is_empty()) {
                sink.import(THIS_FILE, name, "default", line_no);
            }
            continue;
        };

        let name = first_ident(rest.trim());
        if name.is_empty() {
            continue;
        }
        let parent = sink.file_id.clone();
        let decl = Decl {
            kind,
            space,
            owner: None,
            name,
            line: line_no,
            end: braces.end_of(idx, Header::Free),
            is_test: sink.is_test,
        };
        if kind == NodeKind::Function {
            sink.function(decl, &parent, after_params(line, name), None);
        } else {
            sink.declare(decl, &parent);
        }
        if default.is_some() {
            sink.import(THIS_FILE, name, "default", line_no);
        }
    }
}

/// `import ... from "m"`, `export ... from "m"` and `export { a as b }`.
fn extract_js_import(sink: &mut Sink, lines: &[&str], strings: &[StringLiteral], idx: usize) {
    let line_no = idx + 1;
    let mut module = None;
    let (joined, whole) = join_statement(lines, idx, |line, k| {
        // The statement ends on the line of its module name.
        module = strings_on(strings, k + 1).first().map(|s| s.value.as_str());
        module.is_some() || line.contains('}') || line.contains(';')
    });
    sink.cut |= !whole;
    let exported = joined.trim_start().starts_with("export");
    let clause = joined
        .trim_start()
        .trim_start_matches(if exported { "export" } else { "import" })
        .trim_start();
    let clause = clause.strip_prefix("type ").unwrap_or(clause);
    let clause = clause.split('"').next().unwrap_or(clause).trim();
    let clause = clause.strip_suffix("from").unwrap_or(clause);

    // Without a module, `export { a as b }` renames what this file declares.
    let module = match module {
        Some(m) => m,
        None if exported => THIS_FILE,
        None => return,
    };
    let (head, named) = match clause.split_once('{') {
        Some((head, rest)) => (head, rest.split('}').next().unwrap_or(rest)),
        None => (clause, ""),
    };
    let mut bound = false;
    for item in named.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        let item = item.strip_prefix("type ").unwrap_or(item);
        let (symbol, local) = item.split_once(" as ").unwrap_or((item, item));
        let (symbol, local) = (first_js_ident(symbol.trim()), first_js_ident(local.trim()));
        if !symbol.is_empty() && !(module == THIS_FILE && symbol == local) {
            sink.import(module, symbol, local, line_no);
        }
        bound = true;
    }
    for item in head.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        if let Some(rest) = item.strip_prefix('*') {
            match rest.trim().strip_prefix("as ") {
                Some(local) => sink.import(module, "", first_js_ident(local.trim()), line_no),
                None => sink.import(module, "*", "", line_no),
            }
            bound = true;
        } else if !first_js_ident(item).is_empty() {
            sink.import(module, "default", first_js_ident(item), line_no);
            bound = true;
        }
    }
    if !bound && module != THIS_FILE {
        sink.import(module, "", "", line_no);
    }
}

/// `const x = require("m")`, `const { a, b: c } = require("m")`, `import("m")`. Only the
/// only literal of a line is certain to be the module name.
fn extract_js_require(sink: &mut Sink, t: &str, strings: &[StringLiteral], line_no: usize) {
    let [only] = strings else {
        return;
    };
    let Some(at) = t.find("require(\"").or_else(|| t.find("import(\"")) else {
        return;
    };
    let module = only.value.as_str();
    let bindings = strip_ts_modifiers(&t[..at]);
    let target = ["const ", "let ", "var "]
        .iter()
        .find_map(|kw| bindings.strip_prefix(kw))
        .and_then(|rest| rest.rsplit_once('='))
        .filter(|(_, between)| matches!(between.trim(), "" | "await"))
        .map(|(target, _)| target.trim());
    match target {
        Some(target) if target.starts_with('{') => {
            for item in target.trim_matches(['{', '}', ' ']).split(',') {
                let (symbol, local) = item.split_once(':').unwrap_or((item, item));
                let symbol = first_js_ident(symbol.trim());
                if !symbol.is_empty() {
                    sink.import(module, symbol, first_js_ident(local.trim()), line_no);
                }
            }
        }
        Some(target) => sink.import(module, "", first_js_ident(target), line_no),
        None => sink.import(module, "", "", line_no),
    }
}

fn strip_ts_modifiers(mut s: &str) -> &str {
    for kw in ["export ", "default ", "declare ", "abstract ", "async "] {
        if let Some(r) = s.strip_prefix(kw) {
            s = r.trim_start();
        }
    }
    s
}

fn extract_go(sink: &mut Sink, braces: &mut BraceIndex, lines: &[&str], strings: &[StringLiteral]) {
    let mut in_import_block = false;
    for (idx, line) in lines.iter().enumerate() {
        if sink.partial {
            break;
        }
        let line_no = idx + 1;
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let spec = if in_import_block {
            if t.starts_with(')') {
                in_import_block = false;
                continue;
            }
            Some(t)
        } else if let Some(rest) = t.strip_prefix("import") {
            let rest = rest.trim_start();
            if rest.starts_with('(') {
                in_import_block = !rest.contains(')');
                continue;
            }
            Some(rest)
        } else {
            None
        };
        if let Some(spec) = spec {
            if let Some(s) = strings_on(strings, line_no).first() {
                let alias = spec.split('"').next().unwrap_or("").trim();
                let local = match alias {
                    "" => go_package_name(&s.value),
                    "_" | "." => "",
                    alias => alias,
                };
                let symbol = if alias == "." { "*" } else { "" };
                sink.import(&s.value, symbol, local, line_no);
            }
            continue;
        }

        if let Some(rest) = t.strip_prefix("func ") {
            let rest = rest.trim();
            let (receiver, after) = match rest
                .strip_prefix('(')
                .and_then(|inner| inner.split_once(')'))
            {
                Some((receiver, after)) => (receiver.trim(), after.trim()),
                None => ("", rest),
            };
            let type_part = receiver.split('[').next().unwrap_or("");
            let mut words = type_part.split_whitespace();
            let owner = words.next_back().unwrap_or("").trim_start_matches('*');
            let owner = first_ident(owner);
            let variable = words.next().map(str::to_string);
            let name = first_ident(after);
            if !name.is_empty() {
                let parent = if owner.is_empty() {
                    sink.file_id.clone()
                } else {
                    Arc::from(format!("symbol:{}::{owner}", sink.path))
                };
                let skip = line.len() - line.trim_start().len() + (t.len() - after.len());
                let body_col = match line.get(skip..) {
                    Some(tail) => after_params(tail, name).saturating_add(skip),
                    None => usize::MAX,
                };
                let is_test = sink.is_test;
                sink.function(
                    Decl {
                        kind: NodeKind::Function,
                        space: "fn",
                        owner: Some(owner).filter(|o| !o.is_empty()),
                        name,
                        line: line_no,
                        end: braces.end_of(idx, Header::OneLine),
                        is_test,
                    },
                    &parent,
                    body_col,
                    variable,
                );
            }
            continue;
        }

        if let Some(rest) = t.strip_prefix("type ") {
            let name = first_ident(rest.trim());
            if !name.is_empty() {
                let body = rest.trim()[name.len()..].trim_start();
                let kind = if body.starts_with("interface") {
                    NodeKind::Interface
                } else {
                    NodeKind::Struct
                };
                let parent = sink.file_id.clone();
                let is_test = sink.is_test;
                sink.declare(
                    Decl {
                        kind,
                        space: "symbol",
                        owner: None,
                        name,
                        line: line_no,
                        end: braces.end_of(idx, Header::OneLine),
                        is_test,
                    },
                    &parent,
                );
            }
        }
    }
}

/// Name a Go import binds without an alias: the last element, not a version.
fn go_package_name(path: &str) -> &str {
    let is_version = |s: &str| {
        s.strip_prefix('v')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut parts = path.rsplit('/');
    let mut last = parts.next().unwrap_or(path);
    if is_version(last) {
        last = parts.next().unwrap_or(last);
    }
    match last.rsplit_once('.') {
        Some((name, version)) if is_version(version) => name,
        _ => last,
    }
}

fn extract_sql(sink: &mut Sink, lines: &[&str]) {
    let file_id = sink.file_id.clone();
    let mut current_table: Option<Arc<str>> = None;

    for (idx, line) in lines.iter().enumerate() {
        if sink.partial {
            break;
        }
        let line_no = idx + 1;
        for (n, statement) in line.split(';').enumerate() {
            if n > 0 {
                current_table = None;
            }
            let upper = statement.to_ascii_uppercase();
            for (prefix, creates) in [
                ("CREATE TABLE IF NOT EXISTS ", true),
                ("CREATE TABLE ", true),
                ("CREATE VIEW IF NOT EXISTS ", true),
                ("CREATE VIEW ", true),
                ("ALTER TABLE IF EXISTS ONLY ", false),
                ("ALTER TABLE IF EXISTS ", false),
                ("ALTER TABLE ONLY ", false),
                ("ALTER TABLE ", false),
            ] {
                let Some(pos) = upper.find(prefix) else {
                    continue;
                };
                let name = sql_table_name(&statement[pos + prefix.len()..]);
                if name.is_empty() {
                    break;
                }
                let id = format!("table:{name}");
                current_table = Some(Arc::from(id.as_str()));
                if creates {
                    sink.node(RawNode {
                        id: id.clone(),
                        name,
                        kind: NodeKind::SqlTable,
                        file: sink.path.clone(),
                        line: line_no,
                        end_line: line_no,
                        is_test: false,
                    });
                    sink.edge(&file_id, id, None, EdgeKind::Defines, line_no);
                }
                break;
            }

            for (pos, word) in upper.match_indices("REFERENCES ") {
                let target = sql_table_name(&statement[pos + word.len()..]);
                if !target.is_empty() {
                    let from = current_table.as_ref().unwrap_or(&file_id).clone();
                    sink.edge(
                        &from,
                        format!("table:{target}"),
                        None,
                        EdgeKind::ForeignKey,
                        line_no,
                    );
                }
            }
        }
    }
}

/// Last part of `name`, `schema.name`, `"schema"."name"`, `` `name` `` or `[dbo].[name]`,
/// in lower case.
fn sql_table_name(s: &str) -> String {
    let mut rest = s.trim_start();
    let mut last = "";
    loop {
        let close = match rest.bytes().next() {
            Some(b'"') => Some(b'"'),
            Some(b'`') => Some(b'`'),
            Some(b'[') => Some(b']'),
            _ => None,
        };
        let part = match close {
            Some(close) => {
                let inner = &rest[1..];
                let end = inner.bytes().take(MAX_NAME).position(|b| b == close);
                let Some(end) = end else {
                    break;
                };
                rest = &inner[end + 1..];
                &inner[..end]
            }
            None => {
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
                    .unwrap_or(rest.len());
                let part = &rest[..end];
                rest = &rest[end..];
                part
            }
        };
        last = part;
        match rest.strip_prefix('.') {
            Some(after) => rest = after,
            None => break,
        }
    }
    if last.len() > MAX_NAME {
        return String::new();
    }
    printable(&last.to_ascii_lowercase())
}

/// Calls, environment variables and SQL tables of every function body, in one pass over
/// the lines.
fn extract_bodies(
    sink: &mut Sink,
    lang: Language,
    lines: &[&str],
    strings: &[StringLiteral],
    homonyms: &Homonyms,
) {
    let fns = std::mem::take(&mut sink.fns);
    let file_id = sink.file_id.clone();
    // Code outside functions runs too: initialisers, decorators, callbacks passed to
    // top-level calls, `var db = store.Open()` in Go. Those calls are attributed to the
    // file node so the callee counts as referenced. Rust has no top-level statements.
    let module_level = lang != Language::Rust;
    let covered = covered_lines(sink, lang, lines.len());
    let modules: HashSet<String> = sink
        .imports
        .iter()
        .map(|i| i.local.clone())
        .filter(|l| !l.is_empty())
        .collect();
    let mut names = modules.clone();
    names.extend(fns.iter().map(|f| f.name.clone()));

    let mut seen: HashSet<(usize, EdgeKind, u64)> = HashSet::new();
    let mut seen_nodes: HashSet<String> = HashSet::new();
    let mut open: Vec<usize> = Vec::new();
    let mut next_fn = 0usize;
    let mods = std::mem::take(&mut sink.inline_mods);
    // (first line, last line)
    let mut open_mods: Vec<(usize, usize)> = Vec::new();
    let mut next_mod = 0usize;
    const MODULE: usize = usize::MAX;

    for (idx, line) in lines.iter().enumerate() {
        if sink.partial {
            break;
        }
        let line_no = idx + 1;
        while open.last().is_some_and(|&f| fns[f].end_line < line_no) {
            open.pop();
        }
        while fns.get(next_fn).is_some_and(|f| f.line <= line_no) {
            open.push(next_fn);
            next_fn += 1;
        }
        while open_mods.last().is_some_and(|(_, end)| *end < line_no) {
            open_mods.pop();
        }
        while let Some(&inline) = mods.get(next_mod).filter(|(start, _)| *start <= line_no) {
            open_mods.push(inline);
            next_mod += 1;
        }
        let mut owners: Vec<usize> = open
            .iter()
            .rev()
            .take(MAX_OWNER_LOOKBACK)
            .copied()
            .filter(|&f| fns[f].end_line >= line_no)
            .take(MAX_OWNERS)
            .collect();
        if owners.is_empty() {
            if !module_level || covered[idx] {
                continue;
            }
            owners.push(MODULE);
        }

        let calls = scan_calls(line, lang, &names);
        let params = if calls.is_empty() {
            HashSet::new()
        } else {
            closure_params(line, lang)
        };
        for call in calls {
            let mut qual = call.qualifier;
            if qual.as_deref() == Some(RECEIVER_CONTINUED) {
                let prev = idx.checked_sub(1).map_or("", |p| lines[p]);
                qual = Some(continued_receiver(prev));
            }
            let in_module = match qual.as_deref() {
                Some(path) if path.ends_with("::") => {
                    homonyms_in_module(homonyms, &call.callee, path, line_no, &open_mods)
                }
                _ => Vec::new(),
            };
            if let Some(path) = qual.as_ref().filter(|q| q.starts_with("super::")) {
                qual = Some(leave_inline_mods(path, open_mods.len()));
            }
            if qual.as_deref().is_some_and(|q| params.contains(q)) {
                qual = Some(RECEIVER_EXPR.to_string());
            }
            for &owner in &owners {
                let mut qual = qual.clone();
                let from = if owner == MODULE {
                    &file_id
                } else {
                    &fns[owner].id
                };
                if owner != MODULE && fns[owner].line == line_no && call.at < fns[owner].body_col {
                    continue;
                }
                // Several declarations of this file have the name: the place of the call
                // says which one it is.
                let caller = fns.get(owner);
                let receiver = caller.and_then(|f| f.receiver.as_ref());
                let on_self = qual.as_deref() == Some("self")
                    || (qual.is_some() && qual.as_ref() == receiver);
                let type_name = caller.and_then(|f| f.owner.as_deref());
                let mut meant: Vec<&Homonym> = in_module.clone();
                if qual.is_none() || (on_self && type_name.is_none()) {
                    meant.extend(homonyms.in_scope(&call.callee, line_no));
                }
                if let Some(type_name) = type_name.filter(|_| meant.is_empty()) {
                    let method = qualified(Some(type_name), &call.callee);
                    if qual.is_none() || on_self {
                        meant.extend(homonyms.in_scope(&method, line_no));
                    }
                    if on_self && meant.is_empty() {
                        meant.extend(homonyms.all(&method));
                    }
                }
                if !meant.is_empty() {
                    let from_test = caller.map_or(sink.is_test, |f| f.is_test);
                    for h in meant {
                        // Production code that seems to call a test has met its name.
                        let possible = *h.id != **from && (from_test || !h.is_test);
                        let new = || (owner, EdgeKind::Calls, fnv1a_64(h.id.as_bytes()));
                        if possible && seen.insert(new()) {
                            sink.edge(from, h.id.to_string(), None, EdgeKind::Calls, line_no);
                        }
                    }
                    continue;
                }
                if let Some(f) = caller {
                    // A wrapper named after what it wraps (`utils.save()` inside `save`)
                    // is a call; the rest is recursion or a method of something else.
                    if call.callee == f.name
                        && !qual
                            .as_ref()
                            .is_some_and(|q| modules.contains(q.split("::").next().unwrap_or(q)))
                    {
                        continue;
                    }
                    if qual.is_some() && qual == f.receiver {
                        qual = Some("self".to_string());
                    }
                }
                let key = format!("{}\t{}", qual.as_deref().unwrap_or(""), call.callee);
                if seen.insert((owner, EdgeKind::Calls, fnv1a_64(key.as_bytes()))) {
                    sink.edge(from, call.callee.clone(), qual, EdgeKind::Calls, line_no);
                }
            }
        }

        // Links to tables and variables start from functions only.
        if owners[0] == MODULE {
            continue;
        }
        let here = strings_on(strings, line_no);
        let mut links: Vec<(EdgeKind, NodeKind, String)> = env_vars(line, here)
            .into_iter()
            .map(|v| (EdgeKind::UsesEnv, NodeKind::EnvVar, v))
            .collect();
        for lit in here {
            links.extend(
                sql_tables(&lit.value)
                    .into_iter()
                    .map(|(kind, table)| (kind, NodeKind::SqlTable, table)),
            );
        }
        for (kind, node_kind, name) in links {
            let id = format!("{}:{name}", node_kind.as_str());
            let creates = matches!(kind, EdgeKind::Defines | EdgeKind::UsesEnv);
            if creates && seen_nodes.insert(id.clone()) {
                sink.node(RawNode {
                    id: id.clone(),
                    name,
                    kind: node_kind,
                    file: sink.path.clone(),
                    line: line_no,
                    end_line: line_no,
                    is_test: false,
                });
            }
            let kind = if kind == EdgeKind::Defines {
                EdgeKind::WritesTable
            } else {
                kind
            };
            for &owner in &owners {
                if seen.insert((owner, kind, fnv1a_64(id.as_bytes()))) {
                    sink.edge(&fns[owner].id, id.clone(), None, kind, line_no);
                }
            }
        }
    }
}

/// The functions that `a::name()`, `self::name()` or `super::name()` stands for, among
/// those of this file that share the name.
fn homonyms_in_module<'h>(
    homonyms: &'h Homonyms,
    name: &str,
    path: &str,
    line: usize,
    open_mods: &[(usize, usize)],
) -> Vec<&'h Homonym> {
    let segs: Vec<&str> = path.split("::").filter(|s| !s.is_empty()).collect();
    let supers = segs.iter().take_while(|s| **s == "super").count();
    match &segs[supers..] {
        // Outside this file, or the module around the innermost ones.
        [] | ["self"] if supers <= open_mods.len() => {
            let line = match supers {
                0 => line,
                n => open_mods[open_mods.len() - n].0,
            };
            homonyms.in_scope(name, line).iter().collect()
        }
        [module] | ["self", module] if supers <= open_mods.len() => {
            homonyms.in_module(name, module)
        }
        _ => Vec::new(),
    }
}

/// Lines inside a function or a type that has no code, by line index.
fn covered_lines(sink: &Sink, lang: Language, count: usize) -> Vec<bool> {
    let mut change = vec![0i64; count + 2];
    for n in &sink.nodes {
        if matches!(n.kind, NodeKind::Function | NodeKind::Interface)
            || (lang == Language::Go && n.kind == NodeKind::Struct)
        {
            change[n.line.min(count) - usize::from(count > 0)] += 1;
            change[n.end_line.min(count)] -= 1;
        }
    }
    let mut depth = 0i64;
    change
        .iter()
        .map(|c| {
            depth += c;
            depth > 0
        })
        .collect()
}

struct Call {
    /// Offset of the bracket that makes it a call.
    at: usize,
    qualifier: Option<String>,
    callee: String,
}

/// Start of the name that ends at `end`, or `end` when there is none or it is too long.
fn name_start(bytes: &[u8], end: usize) -> usize {
    let mut start = end;
    while start > 0 && is_name_byte(bytes[start - 1]) {
        start -= 1;
        if end - start > MAX_NAME {
            return end;
        }
    }
    start
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Offset of the `<` that matches the `>` before `end`, within `MAX_SCAN_BACK` bytes.
fn generics_start(bytes: &[u8], end: usize) -> Option<usize> {
    let mut depth = 0i32;
    for k in (end.saturating_sub(MAX_SCAN_BACK)..end).rev() {
        if bytes[k] == b'>' {
            depth += 1;
        } else if bytes[k] == b'<' {
            depth -= 1;
            if depth == 0 {
                return Some(k);
            }
        }
    }
    None
}

fn scan_calls(line: &str, lang: Language, names: &HashSet<String>) -> Vec<Call> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let first = len - line.trim_start().len();
    // `struct A {`, `if x {`: the word before the brace is not a constructor.
    let literals = matches!(lang, Language::Rust | Language::Go) && {
        let t = strip_rust_visibility(&line[first..]);
        ![
            "struct ", "enum ", "trait ", "impl", "match ", "if ", "for ", "while ",
        ]
        .iter()
        .any(|kw| t.starts_with(kw))
    };
    let mut push = |at: usize, start: usize, end: usize| {
        let ident = &line[start..end];
        if !is_not_a_callee(ident) && (!is_builtin_name(ident) || names.contains(ident)) {
            out.push(Call {
                at,
                qualifier: qualifier_before(line, start, first),
                callee: ident.to_string(),
            });
        }
    };

    for i in 1..len {
        match bytes[i] {
            b'(' => {
                let mut end = i;
                while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
                // Handle turbofish `foo::<Bar>(` in Rust/TS
                if end > 0 && bytes[end - 1] == b'>' {
                    end = generics_start(bytes, end).unwrap_or(0);
                    if lang == Language::Rust && line[..end].ends_with("::") {
                        end -= 2;
                    }
                }
                let start = name_start(bytes, end);
                // `func(` opens a literal in Go.
                if start < end && !(lang == Language::Go && &line[start..end] == "func") {
                    push(i, start, end);
                }
            }
            b'{' if literals => {
                let mut end = i;
                while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                    end -= 1;
                }
                let start = name_start(bytes, end);
                if start < end && bytes[start].is_ascii_uppercase() {
                    push(i, start, end);
                }
            }
            b':' if lang == Language::Rust && bytes.get(i + 1) == Some(&b':') => {
                // Capture Type::method references passed as function pointers (e.g. `.map(JsonValue::to_json_string)`)
                let owner = name_start(bytes, i);
                let start = i + 2;
                let mut end = start;
                while end < len && end - start <= MAX_NAME && is_name_byte(bytes[end]) {
                    end += 1;
                }
                if owner < i
                    && bytes[owner].is_ascii_uppercase()
                    && start < end
                    && bytes[start].is_ascii_lowercase()
                {
                    push(i, start, end);
                }
            }
            _ => {}
        }
    }
    out
}

/// Qualifier recorded for a method call whose receiver is an expression of unknown type.
pub const RECEIVER_EXPR: &str = "<expr>";
/// Marker for a call that starts a line with `.`; the receiver ends the previous line.
const RECEIVER_CONTINUED: &str = "<cont>";

/// What precedes the name at `start`: a Rust path (`crate::json::`), the word before a `.`,
/// or `self` for the type of the caller. `first` is
/// the offset of the first character of the line that is not blank.
fn qualifier_before(line: &str, start: usize, first: usize) -> Option<String> {
    let bytes = line.as_bytes();
    if line[..start].ends_with("::") {
        let mut segs: Vec<&str> = Vec::new();
        let mut end = start - 2;
        loop {
            if end > 0 && bytes[end - 1] == b'>' {
                end = generics_start(bytes, end).unwrap_or(0);
                if line[..end].ends_with("::") {
                    end -= 2;
                }
            }
            let seg = name_start(bytes, end);
            if seg == end || segs.len() >= MAX_OWNERS {
                return Some(RECEIVER_EXPR.to_string());
            }
            segs.push(&line[seg..end]);
            if !line[..seg].ends_with("::") {
                break;
            }
            end = seg - 2;
        }
        segs.reverse();
        return Some(match segs.as_slice() {
            ["Self"] => "self".to_string(),
            ["Self", ..] => RECEIVER_EXPR.to_string(),
            // The trailing `::` tells a path from a variable: `fs::read` and `fs.read`.
            _ => segs.join("::") + "::",
        });
    }
    if start == 0 || bytes[start - 1] != b'.' {
        return None;
    }
    let mut end = start - 1;
    while end > first && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    // A method call whose receiver is not a plain identifier is never an unqualified call
    // to a same-file function: either the chain continues from the previous line
    // (resolved by the caller) or the receiver is an expression (`foo().bar()`).
    if end <= first {
        return Some(RECEIVER_CONTINUED.to_string());
    }
    let seg = name_start(bytes, end);
    Some(receiver_name(&line[seg..end]))
}

fn receiver_name(word: &str) -> String {
    match word {
        "" | "await" => RECEIVER_EXPR.to_string(),
        "self" | "Self" | "this" | "cls" => "self".to_string(),
        w if w.starts_with(|c: char| c.is_ascii_digit()) => RECEIVER_EXPR.to_string(),
        w => w.to_string(),
    }
}

/// Receiver of a chain continued on the next line (`self` / `channel` before a newline).
fn continued_receiver(prev_line: &str) -> String {
    let t = prev_line.trim_end();
    receiver_name(&t[name_start(t.as_bytes(), t.len())..])
}

/// Parameters of the closures written on this line (`|s| s.exec()`, `s => s.save()`,
/// `lambda s: s.run()`) and bindings of match arms: their type is unknown, so a call on
/// one is not a call on a variable of the same name.
fn closure_params(line: &str, lang: Language) -> HashSet<&str> {
    let mut out = HashSet::new();
    let mut add = |list: &'_ str| {
        // Offsets, not the slice itself, keep the lifetime of `line`.
        let base = list.as_ptr() as usize - line.as_ptr() as usize;
        let mut from = base;
        for item in list.split(',') {
            let word = item.trim_start();
            let skip = item.len() - word.len();
            let word = word.trim_start_matches(['&', '*']);
            let word = word.strip_prefix("mut ").unwrap_or(word);
            let at = from + skip + (item.len() - skip - word.len());
            let name = first_ident(word);
            if !name.is_empty() {
                out.insert(&line[at..at + name.len()]);
            }
            from += item.len() + 1;
        }
    };
    if lang == Language::Rust {
        let mut bars = line.match_indices('|').map(|(i, _)| i).peekable();
        while let Some(open) = bars.next() {
            if let Some(&close) = bars.peek() {
                if close - open <= MAX_SCAN_BACK && close > open + 1 {
                    add(&line[open + 1..close]);
                    bars.next();
                }
            }
        }
    }
    if lang == Language::Python {
        for (i, word) in line.match_indices("lambda ") {
            let from = i + word.len();
            let end = line[from..]
                .bytes()
                .take(MAX_SCAN_BACK)
                .position(|b| b == b':');
            if let Some(len) = end {
                add(&line[from..from + len]);
            }
        }
        return out;
    }
    for (i, _) in line.match_indices("=>") {
        let before = line[..i].trim_end();
        let start = match before.strip_suffix(')') {
            Some(inner) => inner
                .bytes()
                .rev()
                .take(MAX_SCAN_BACK)
                .position(|b| b == b'(')
                .map(|p| (inner.len() - p, inner.len())),
            None => Some((name_start(before.as_bytes(), before.len()), before.len())),
        };
        if let Some((from, to)) = start {
            add(&line[from..to]);
        }
    }
    out
}

/// Words before a bracket that are not a call.
fn is_not_a_callee(word: &str) -> bool {
    matches!(
        word,
        "if" | "for"
            | "while"
            | "loop"
            | "match"
            | "switch"
            | "catch"
            | "return"
            | "sizeof"
            | "typeof"
            | "super"
    )
}

/// Names of the languages and their standard types, and names of one letter. A call to one
/// is recorded only in a file that declares or imports a function with that name.
pub fn is_builtin_name(ident: &str) -> bool {
    ident.len() <= 1
        || matches!(
            ident,
            "Some"
                | "None"
                | "Ok"
                | "Err"
                | "Box"
                | "Vec"
                | "String"
                | "HashMap"
                | "HashSet"
                | "BTreeMap"
                | "BTreeSet"
                | "Option"
                | "Result"
                | "Default"
                | "clone"
                | "to_string"
                | "to_owned"
                | "as_bytes"
                | "into"
                | "from"
                | "iter"
                | "into_iter"
                | "collect"
                | "map"
                | "filter"
                | "filter_map"
                | "and_then"
                | "unwrap"
                | "unwrap_or"
                | "unwrap_or_else"
                | "expect"
                | "is_empty"
                | "len"
                | "push"
                | "push_str"
                | "insert"
                | "contains"
                | "split"
                | "split_once"
                | "trim"
                | "format"
                | "write"
                | "writeln"
                | "print"
                | "println"
                | "eprintln"
                | "panic"
                | "assert"
                | "assert_eq"
                | "assert_ne"
                | "range"
                | "enumerate"
                | "isinstance"
                | "getattr"
                | "setattr"
                | "hasattr"
                | "list"
                | "dict"
                | "set"
                | "tuple"
                | "int"
                | "float"
                | "str"
                | "bool"
                | "append"
                | "extend"
                | "join"
                | "strip"
                | "replace"
                | "make"
                | "new"
                | "require"
                | "console"
                | "log"
                | "import"
        )
}

/// Environment variables read on this line, given the literals that start on it.
fn env_vars(line: &str, strings: &[StringLiteral]) -> Vec<String> {
    let mut out = Vec::new();
    let reads_env = [
        "env::var(",
        "env::var_os(",
        "env!(",
        "os.getenv(",
        "os.environ.get(",
        "os.environ[",
        "os.Getenv(",
        "os.LookupEnv(",
    ]
    .iter()
    .any(|call| line.contains(call));
    if reads_env {
        out.extend(
            strings
                .iter()
                .filter(|s| is_valid_env_name(&s.value))
                .map(|s| s.value.clone()),
        );
    }
    for (pos, word) in line.match_indices("process.env.") {
        let name = first_ident(&line[pos + word.len()..]);
        if is_valid_env_name(name) {
            out.push(name.to_string());
        }
    }
    out
}

fn is_valid_env_name(s: &str) -> bool {
    (2..=MAX_NAME).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_uppercase())
        && s.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Tables a string literal names, when it reads like SQL.
fn sql_tables(literal: &str) -> Vec<(EdgeKind, String)> {
    let tokens: Vec<&str> = literal.split_whitespace().collect();
    let is = |i: usize, word: &str| tokens.get(i).is_some_and(|t| t.eq_ignore_ascii_case(word));
    let has = |words: &[&str]| {
        tokens
            .iter()
            .any(|t| words.iter().any(|w| t.eq_ignore_ascii_case(w)))
    };
    if tokens.len() < 3
        || !has(&["SELECT", "INSERT", "UPDATE", "DELETE", "CREATE"])
        || !has(&["FROM", "INTO", "JOIN", "SET", "TABLE"])
    {
        return Vec::new();
    }

    let mut out = Vec::new();
    for i in 0..tokens.len() {
        let (kind, at) = if is(i, "FROM") || is(i, "JOIN") {
            let kind = if is(0, "DELETE") {
                EdgeKind::WritesTable
            } else {
                EdgeKind::ReadsTable
            };
            (kind, i + 1)
        } else if is(i, "UPDATE") || (is(i, "INTO") && i > 0 && is(i - 1, "INSERT")) {
            (EdgeKind::WritesTable, i + 1)
        } else if is(i, "TABLE") && i > 0 && (is(i - 1, "CREATE") || is(i - 1, "VIRTUAL")) {
            let guarded = is(i + 1, "IF") && is(i + 2, "NOT") && is(i + 3, "EXISTS");
            (EdgeKind::Defines, if guarded { i + 4 } else { i + 1 })
        } else {
            continue;
        };
        let table = tokens.get(at).map_or(String::new(), |t| sql_table_name(t));
        if is_plausible_sql_table(&table) {
            out.push((kind, table));
        }
    }
    out
}

fn is_plausible_sql_table(name: &str) -> bool {
    name.len() >= 2
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && !matches!(
            name,
            "select" | "where" | "set" | "values" | "null" | "stdin" | "dual"
        )
}

/// The identifier at the start of `s`, empty when there is none or it is too long.
fn first_ident(s: &str) -> &str {
    ident_with(s, |c| c.is_ascii_alphanumeric() || c == '_')
}

/// The same for JavaScript, where `$` is a letter.
fn first_js_ident(s: &str) -> &str {
    ident_with(s, |c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn ident_with(s: &str, part_of: impl Fn(char) -> bool) -> &str {
    let end = s.find(|c| !part_of(c)).unwrap_or(s.len());
    if end > MAX_NAME {
        ""
    } else {
        &s[..end]
    }
}
