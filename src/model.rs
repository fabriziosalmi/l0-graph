use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Language {
    Rust,
    Python,
    TypeScript,
    JavaScript,
    Go,
    Sql,
}

impl Language {
    pub fn as_str(&self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::TypeScript => "typescript",
            Language::JavaScript => "javascript",
            Language::Go => "go",
            Language::Sql => "sql",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "rust" => Some(Language::Rust),
            "python" => Some(Language::Python),
            "typescript" => Some(Language::TypeScript),
            "javascript" => Some(Language::JavaScript),
            "go" => Some(Language::Go),
            "sql" => Some(Language::Sql),
            _ => None,
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext {
            "rs" => Some(Language::Rust),
            "py" => Some(Language::Python),
            "ts" | "tsx" | "mts" | "cts" => Some(Language::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(Language::JavaScript),
            "go" => Some(Language::Go),
            "sql" => Some(Language::Sql),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NodeKind {
    File,
    Function,
    Struct,
    Class,
    Trait,
    Interface,
    SqlTable,
    EnvVar,
    Endpoint,
}

impl NodeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            NodeKind::File => "file",
            NodeKind::Function => "fn",
            NodeKind::Struct => "struct",
            NodeKind::Class => "class",
            NodeKind::Trait => "trait",
            NodeKind::Interface => "interface",
            NodeKind::SqlTable => "table",
            NodeKind::EnvVar => "env",
            NodeKind::Endpoint => "endpoint",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "file" => Some(NodeKind::File),
            "fn" => Some(NodeKind::Function),
            "struct" => Some(NodeKind::Struct),
            "class" => Some(NodeKind::Class),
            "trait" => Some(NodeKind::Trait),
            "interface" => Some(NodeKind::Interface),
            "table" => Some(NodeKind::SqlTable),
            "env" => Some(NodeKind::EnvVar),
            "endpoint" => Some(NodeKind::Endpoint),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EdgeKind {
    Defines,
    Imports,
    Calls,
    Implements,
    ReadsTable,
    WritesTable,
    UsesEnv,
    ForeignKey,
}

impl EdgeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EdgeKind::Defines => "DEFINES",
            EdgeKind::Imports => "IMPORTS",
            EdgeKind::Calls => "CALLS",
            EdgeKind::Implements => "IMPLEMENTS",
            EdgeKind::ReadsTable => "READS_TABLE",
            EdgeKind::WritesTable => "WRITES_TABLE",
            EdgeKind::UsesEnv => "USES_ENV",
            EdgeKind::ForeignKey => "FOREIGN_KEY",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "DEFINES" => Some(EdgeKind::Defines),
            "IMPORTS" => Some(EdgeKind::Imports),
            "CALLS" => Some(EdgeKind::Calls),
            "IMPLEMENTS" => Some(EdgeKind::Implements),
            "READS_TABLE" => Some(EdgeKind::ReadsTable),
            "WRITES_TABLE" => Some(EdgeKind::WritesTable),
            "USES_ENV" => Some(EdgeKind::UsesEnv),
            "FOREIGN_KEY" => Some(EdgeKind::ForeignKey),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawNode {
    pub id: String,
    pub name: String,
    pub kind: NodeKind,
    pub file: Arc<str>,
    pub line: usize,
    pub end_line: usize,
    pub is_test: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEdge {
    /// Shared by every edge that leaves the same node.
    pub from_id: Arc<str>,
    pub to_target: String,
    pub qualifier: Option<String>,
    pub kind: EdgeKind,
    pub line: usize,
}

/// One name bound by an import, as the source writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawImport {
    /// Module path as written: `.a.b`, `./x`, `crate::a`, `example.com/m/pkg`. `.` alone
    /// with `local` and `symbol` in JS is an export of the file itself.
    pub module: String,
    /// Name taken from the module: empty for the module itself, `*` for everything.
    pub symbol: String,
    /// Name it has in this file, empty when it binds none.
    pub local: String,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct FileExtract {
    pub path: Arc<str>,
    pub lang: Language,
    pub hash: u64,
    pub lines: usize,
    pub nodes: Vec<RawNode>,
    pub edges: Vec<RawEdge>,
    pub imports: Vec<RawImport>,
    /// The file went over its budget: what is here is the first part of it.
    pub partial: bool,
}

impl FileExtract {
    /// Approximate memory held, the unit of the graph budget.
    pub fn weight(&self) -> usize {
        self.nodes.iter().map(node_weight).sum::<usize>()
            + self.edges.iter().map(edge_weight).sum::<usize>()
            + self.imports.iter().map(import_weight).sum::<usize>()
    }
}

pub fn node_weight(n: &RawNode) -> usize {
    160 + 2 * n.id.len() + 2 * n.name.len()
}

pub fn edge_weight(e: &RawEdge) -> usize {
    160 + e.to_target.len() + e.qualifier.as_ref().map_or(0, String::len)
}

pub fn import_weight(i: &RawImport) -> usize {
    160 + i.module.len() + i.symbol.len() + i.local.len()
}

/// Where the modules of a repository live, read from its manifests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectRoots {
    /// `(directory, crate name as written in code)` per `Cargo.toml` with a package.
    pub crates: Vec<(String, String)>,
    /// `(directory, module path)` per `go.mod`.
    pub go_modules: Vec<(String, String)>,
}

/// Everything the graph is built from.
#[derive(Debug, Clone, Default)]
pub struct Workspace {
    pub files: Vec<FileExtract>,
    pub roots: ProjectRoots,
}

/// Control and text-direction characters of names that come from the repository, escaped:
/// a file name must not be able to write to a terminal or to add a line to an answer.
pub fn printable(s: &str) -> String {
    let hidden =
        |c: char| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    if !s.chars().any(hidden) {
        return s.to_string();
    }
    s.chars()
        .map(|c| {
            if hidden(c) {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

const CACHE_FAMILY: &str = "L0GRAPH_CACHE_";
const CACHE_MAGIC: &str = "L0GRAPH_CACHE_V4";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheError {
    Missing,
    /// Written by a release with another format.
    OtherFormat,
    /// Not a file of l0-graph, damaged, or larger than a graph may be.
    Unusable(String),
}

/// Deterministic line-oriented serialization, used for the incremental cache and for
/// baselines. `tag` identifies the build that produced the extracts. Names carry no tab
/// or newline: the scanner and the extractors escape them.
pub fn write_cache(out: &mut dyn Write, ws: &Workspace, tag: &str) -> io::Result<()> {
    writeln!(out, "{CACHE_MAGIC}\t{tag}")?;
    for (dir, name) in &ws.roots.crates {
        writeln!(out, "CRATE\t{dir}\t{name}")?;
    }
    for (dir, module) in &ws.roots.go_modules {
        writeln!(out, "GOMOD\t{dir}\t{module}")?;
    }
    for ext in &ws.files {
        writeln!(
            out,
            "FILE\t{}\t{}\t{:016x}\t{}\t{}",
            ext.path,
            ext.lang.as_str(),
            ext.hash,
            ext.lines,
            u8::from(ext.partial)
        )?;
        for n in &ext.nodes {
            writeln!(
                out,
                "NODE\t{}\t{}\t{}\t{}\t{}\t{}",
                n.id,
                n.name,
                n.kind.as_str(),
                n.line,
                n.end_line,
                u8::from(n.is_test)
            )?;
        }
        let mut from: &str = "";
        for e in &ext.edges {
            if &*e.from_id != from {
                from = &e.from_id;
                writeln!(out, "FROM\t{from}")?;
            }
            writeln!(
                out,
                "EDGE\t{}\t{}\t{}\t{}",
                e.to_target,
                e.qualifier.as_deref().unwrap_or(""),
                e.kind.as_str(),
                e.line
            )?;
        }
        for i in &ext.imports {
            writeln!(
                out,
                "IMPORT\t{}\t{}\t{}\t{}",
                i.module, i.symbol, i.local, i.line
            )?;
        }
        writeln!(out, "ENDFILE")?;
    }
    Ok(())
}

/// Reads what `write_cache` wrote, up to `max_weight`. With `expected_tag`, content
/// written by another build is refused.
pub fn read_cache(
    input: &mut dyn BufRead,
    expected_tag: Option<&str>,
    max_weight: usize,
) -> Result<Workspace, CacheError> {
    let unusable = |why: &str| CacheError::Unusable(why.to_string());
    let damaged = || unusable("it is damaged");
    let mut lines = input.lines();
    let header = match lines.next() {
        Some(Ok(h)) => h,
        _ => return Err(unusable("it is not a file of l0-graph")),
    };
    let (magic, tag) = header.split_once('\t').unwrap_or((&header, ""));
    if magic != CACHE_MAGIC {
        return Err(if magic.starts_with(CACHE_FAMILY) {
            CacheError::OtherFormat
        } else {
            unusable("it is not a file of l0-graph")
        });
    }
    if expected_tag.is_some_and(|t| t != tag) {
        return Err(CacheError::OtherFormat);
    }

    let mut ws = Workspace::default();
    let mut current: Option<FileExtract> = None;
    let mut from: Arc<str> = Arc::from("");
    let mut weight = 0usize;
    for line in lines {
        let line = line.map_err(|_| damaged())?;
        weight += 32;
        if weight > max_weight {
            return Err(unusable("it is larger than a graph may be"));
        }
        let parts: Vec<&str> = line.splitn(8, '\t').collect();
        let number = |i: usize| parts[i].parse::<usize>().map_err(|_| damaged());
        match (parts[0], parts.len(), current.as_mut()) {
            ("CRATE", 3, None) => ws
                .roots
                .crates
                .push((parts[1].to_string(), parts[2].to_string())),
            ("GOMOD", 3, None) => ws
                .roots
                .go_modules
                .push((parts[1].to_string(), parts[2].to_string())),
            ("FILE", 6, None) => {
                current = Some(FileExtract {
                    path: Arc::from(parts[1]),
                    lang: Language::from_str(parts[2]).ok_or_else(damaged)?,
                    hash: u64::from_str_radix(parts[3], 16).map_err(|_| damaged())?,
                    lines: number(4)?,
                    nodes: Vec::new(),
                    edges: Vec::new(),
                    imports: Vec::new(),
                    partial: parts[5] == "1",
                });
            }
            ("NODE", 7, Some(ext)) => {
                let node = RawNode {
                    id: parts[1].to_string(),
                    name: parts[2].to_string(),
                    kind: NodeKind::from_str(parts[3]).ok_or_else(damaged)?,
                    file: ext.path.clone(),
                    line: number(4)?,
                    end_line: number(5)?,
                    is_test: parts[6] == "1",
                };
                weight += node_weight(&node);
                ext.nodes.push(node);
            }
            ("FROM", 2, Some(_)) => from = Arc::from(parts[1]),
            ("EDGE", 5, Some(ext)) => {
                let edge = RawEdge {
                    from_id: from.clone(),
                    to_target: parts[1].to_string(),
                    qualifier: Some(parts[2].to_string()).filter(|q| !q.is_empty()),
                    kind: EdgeKind::from_str(parts[3]).ok_or_else(damaged)?,
                    line: number(4)?,
                };
                weight += edge_weight(&edge);
                ext.edges.push(edge);
            }
            ("IMPORT", 5, Some(ext)) => {
                let import = RawImport {
                    module: parts[1].to_string(),
                    symbol: parts[2].to_string(),
                    local: parts[3].to_string(),
                    line: number(4)?,
                };
                weight += import_weight(&import);
                ext.imports.push(import);
            }
            ("ENDFILE", 1, Some(_)) => ws.files.extend(current.take()),
            _ => return Err(damaged()),
        }
    }
    if current.is_some() {
        return Err(damaged());
    }
    Ok(ws)
}

/// Nodes and edges per file, by path: the cache as a lookup table.
pub fn by_path(ws: Workspace) -> HashMap<Arc<str>, FileExtract> {
    ws.files.into_iter().map(|f| (f.path.clone(), f)).collect()
}
