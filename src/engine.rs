use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use crate::extract::extract_file;
use crate::graph::{
    ArchDiff, Cycle, Found, GateReport, KnowledgeGraph, ResolvedEdge, HOTSPOT_DEPTH,
};
use crate::json::json_escape;
use crate::model::{
    by_path, printable, read_cache, write_cache, CacheError, EdgeKind, FileExtract, NodeKind,
    RawNode, Workspace,
};
use crate::scanner::{fnv1a_64, open_regular, read_source, scan_sources, Skip};

pub const BASELINE_FILENAME: &str = ".l0-graph.baseline";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Memory the extracts of one run may take (see `FileExtract::weight`).
const MAX_RUN_WEIGHT: usize = 256 * 1024 * 1024;
/// Source read in one run.
const MAX_RUN_BYTES: usize = 1024 * 1024 * 1024;
/// Size of a cache or baseline file.
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// Per-user cache directory: `$XDG_CACHE_HOME/l0-graph`, else `$HOME/.cache/l0-graph`.
/// The shared temp dir is only a last resort, because on multi-user Linux hosts another
/// user could pre-create entries there and poison or redirect the cache.
pub fn cache_dir() -> PathBuf {
    let non_empty = |k: &str| env::var_os(k).filter(|v| !v.is_empty());
    if let Some(xdg) = non_empty("XDG_CACHE_HOME") {
        PathBuf::from(xdg).join("l0-graph")
    } else if let Some(home) = non_empty("HOME") {
        PathBuf::from(home).join(".cache").join("l0-graph")
    } else {
        env::temp_dir().join("l0-graph-cache")
    }
}

/// Creates `dir` (owner-only on Unix). Returns false when it cannot be used.
pub fn ensure_private_dir(dir: &Path) -> bool {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).is_ok() && dir.is_dir()
}

/// Writes a file through a fresh temp file and an atomic rename. The temp file is created
/// with `create_new`, so a symlink planted at its predictable name is never written
/// through, and the rename replaces a symlink at `path` instead of following it.
pub fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = opts
        .open(&tmp)
        .and_then(|f| {
            let mut out = BufWriter::new(f);
            write(&mut out)?;
            out.flush()
        })
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Identity of the running build: version plus a hash of the executable, so a rebuilt or
/// upgraded binary never reuses extracts produced by an older extractor.
fn build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let exe_hash = env::current_exe()
            .and_then(fs::read)
            .map(|bytes| format!("{:016x}", fnv1a_64(&bytes)))
            .unwrap_or_default();
        format!("{VERSION}-{exe_hash}")
    })
}

fn resolve_cache_path(root: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let key = fnv1a_64(canonical.to_string_lossy().as_bytes());
    let dir = cache_dir();
    ensure_private_dir(&dir).then(|| dir.join(format!("{key:016x}.cache")))
}

#[derive(Debug, Clone, Default)]
pub struct ScanStats {
    pub elapsed_ms: f64,
    pub total_files: usize,
    pub cache_hits: usize,
    pub reparsed: usize,
    /// Files that are in the graph only in part. They are in `total_files` and, with the
    /// reason, in `skipped`.
    pub partial: usize,
    /// Source files found without a parser, per extension: `[("swift", 20)]`.
    pub unparsed: Vec<(String, usize)>,
    /// Files in a supported language that are not, or not entirely, in the graph, per
    /// reason: `[("not-utf8", 1)]`.
    pub skipped: Vec<(String, usize)>,
}

fn total(counts: &[(String, usize)]) -> usize {
    counts.iter().map(|(_, n)| n).sum()
}

/// `swift:20 java:3`
fn list(counts: &[(String, usize)]) -> String {
    let items: Vec<String> = counts.iter().map(|(k, n)| format!("{k}:{n}")).collect();
    items.join(" ")
}

impl ScanStats {
    /// Files that are in the graph from the first line to the last.
    fn whole(&self) -> usize {
        self.total_files.saturating_sub(self.partial)
    }

    /// Nothing was read to its end, or more source files are missing from the graph, in
    /// whole or in part, than are in it: whatever the graph says about the repository, it
    /// says it about the smaller part. A file that was read in part does not count as
    /// seen, because what was left out can hold the cycle.
    pub fn mostly_unparsed(&self) -> bool {
        let whole = self.whole();
        whole == 0 || total(&self.unparsed) + total(&self.skipped) > whole
    }

    /// True when the graph has all the source files that were found.
    fn saw_everything(&self) -> bool {
        self.unparsed.is_empty() && self.skipped.is_empty()
    }

    fn count_skipped(&mut self, why: Skip, files: usize) {
        match self.skipped.iter_mut().find(|(k, _)| k == why.as_str()) {
            Some((_, n)) => *n += files,
            None if files > 0 => self.skipped.push((why.as_str().to_string(), files)),
            None => {}
        }
    }
}

/// Lines for the end of any answer built from a partial graph, empty otherwise. A "not
/// found" or "0 cycles" means nothing about files that were never parsed, and a reader
/// that is not told will take it as a fact about the repository.
pub fn format_footer(stats: &ScanStats) -> String {
    let mut out = String::new();
    if !stats.unparsed.is_empty() {
        let _ = writeln!(
            out,
            "NOT PARSED      | {} | no parser for these files: their symbols, calls, tests and cycles are not in this answer",
            list(&stats.unparsed)
        );
    }
    if !stats.skipped.is_empty() {
        let _ = writeln!(
            out,
            "SKIPPED         | {} | left out, in whole or in part: their symbols, calls, tests and cycles are missing from this answer",
            list(&stats.skipped)
        );
    }
    out
}

pub fn build_or_load_graph(root: &Path, use_cache: bool) -> (KnowledgeGraph, ScanStats) {
    let (ws, mut stats) = extract_workspace(root, use_cache);
    let start = Instant::now();
    let graph = KnowledgeGraph::build(ws);
    stats.count_skipped(Skip::OverBudget, graph.truncated_files);
    stats.partial = graph.partial_files;
    stats.elapsed_ms += start.elapsed().as_secs_f64() * 1000.0;
    (graph, stats)
}

/// Reads a cache or a baseline. The error says why it cannot be used.
fn read_workspace(path: &Path, expected_tag: Option<&str>) -> Result<Workspace, CacheError> {
    let file = open_regular(path, MAX_CACHE_BYTES).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => CacheError::Missing,
        _ => CacheError::Unusable(e.to_string()),
    })?;
    read_cache(
        &mut BufReader::new(file),
        expected_tag,
        MAX_RUN_WEIGHT / 2 * 3,
    )
}

/// The graph saved by `save-baseline` in `root`.
pub fn load_baseline(root: &Path) -> Result<KnowledgeGraph, String> {
    let path = root.join(BASELINE_FILENAME);
    let save = format!("Run `l0-graph save-baseline {}`", root.display());
    match read_workspace(&path, None) {
        Ok(ws) => Ok(KnowledgeGraph::build(ws)),
        Err(CacheError::Missing) => {
            Err(format!("No baseline found at {}. {save} first.", path.display()))
        }
        Err(CacheError::OtherFormat) => Err(format!(
            "The baseline at {} was saved by a release with another format, so it cannot be compared. {save} again.",
            path.display()
        )),
        Err(CacheError::Unusable(why)) => Err(format!(
            "The baseline at {} cannot be used: {why}. {save} again.",
            path.display()
        )),
    }
}

pub fn save_baseline(root: &Path, use_cache: bool) -> Result<(PathBuf, ScanStats), String> {
    let (ws, stats) = extract_workspace(root, use_cache);
    let path = root.join(BASELINE_FILENAME);
    write_atomic(&path, |out| write_cache(out, &ws, VERSION))
        .map_err(|e| format!("Failed to write baseline {}: {e}", path.display()))?;
    Ok((path, stats))
}

pub fn extract_workspace(root: &Path, use_cache: bool) -> (Workspace, ScanStats) {
    extract_within(root, use_cache, MAX_RUN_WEIGHT, MAX_RUN_BYTES)
}

/// `extract_workspace` with other limits on the memory and on the source of the run.
pub fn extract_within(
    root: &Path,
    use_cache: bool,
    max_weight: usize,
    max_bytes: usize,
) -> (Workspace, ScanStats) {
    let start = Instant::now();
    // A file root is scanned alone and keyed by its own path, so it neither walks its
    // directory nor overwrites the directory's cache entry.
    let cache_path = resolve_cache_path(root).filter(|_| use_cache);
    let mut cached = cache_path
        .as_ref()
        .and_then(|path| read_workspace(path, Some(build_id())).ok())
        .map(by_path)
        .unwrap_or_default();
    let cached_files = cached.len();

    let mut scan = scan_sources(root);
    let mut stats = ScanStats::default();
    let mut files = Vec::with_capacity(scan.files.len());
    let (mut weight, mut bytes) = (0usize, 0usize);
    for sf in std::mem::take(&mut scan.files) {
        if bytes > max_bytes || weight > max_weight {
            scan.skip(Skip::OverBudget);
            continue;
        }
        let src = match read_source(&sf.abs_path) {
            Ok(src) => src,
            Err(why) => {
                scan.skip(why);
                continue;
            }
        };
        bytes += src.len();
        let hash = fnv1a_64(src.as_bytes());
        let known = cached
            .remove(sf.rel_path.as_str())
            .filter(|c| c.hash == hash && c.lang == sf.lang);
        let ext: FileExtract = match known {
            Some(known) => {
                stats.cache_hits += 1;
                known
            }
            None => {
                stats.reparsed += 1;
                extract_file(&sf.rel_path, sf.lang, &src)
            }
        };
        if ext.partial {
            scan.skip(Skip::OverBudget);
        }
        weight += ext.weight();
        files.push(ext);
    }
    let ws = Workspace {
        files,
        roots: scan.roots,
    };
    if let Some(path) = &cache_path {
        if stats.reparsed > 0 || cached_files != ws.files.len() {
            let _ = write_atomic(path, |out| write_cache(out, &ws, build_id()));
        }
    }

    stats.total_files = ws.files.len();
    stats.unparsed = scan.unparsed.into_iter().collect();
    for (why, files) in scan.skipped {
        stats.count_skipped(why, files);
    }
    stats.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    (ws, stats)
}

pub fn format_report(g: &KnowledgeGraph, stats: &ScanStats, top_n: usize) -> String {
    let mut out = String::new();
    let langs: Vec<String> = g
        .lang_counts
        .iter()
        .map(|(l, c)| format!("{}:{c}", l.as_str()))
        .collect();

    let fn_count = g
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Function)
        .count();
    let type_count = g
        .nodes
        .iter()
        .filter(|n| {
            matches!(
                n.kind,
                NodeKind::Struct | NodeKind::Class | NodeKind::Trait | NodeKind::Interface
            )
        })
        .count();
    let test_count = g
        .nodes
        .iter()
        .filter(|n| n.is_test && n.kind != NodeKind::File)
        .count();
    let sql_tables = g
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::SqlTable)
        .count();
    let env_vars = g
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::EnvVar)
        .count();
    let endpoints = g
        .nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Endpoint)
        .count();

    let _ = writeln!(
        out,
        "L0-GRAPH REPORT | files:{} lines:{} nodes:{} edges:{} | {:.2}ms (cache:{}/{} reparsed:{})",
        g.files.len(),
        g.total_lines,
        g.nodes.len(),
        g.edges.len(),
        stats.elapsed_ms,
        stats.cache_hits,
        stats.total_files,
        stats.reparsed
    );
    let _ = writeln!(
        out,
        "LANGUAGES       | {}",
        if langs.is_empty() {
            "none".to_string()
        } else {
            langs.join(" ")
        }
    );
    out.push_str(&format_footer(stats));
    let _ = writeln!(
        out,
        "SYMBOLS         | fn:{fn_count} types:{type_count} tests:{test_count} endpoints:{endpoints} sql_tables:{sql_tables} env_vars:{env_vars}"
    );
    out.push('\n');
    out.push_str(&format_hotspots(g, top_n));
    out.push('\n');
    out.push_str(&format_cycles(g));
    out.push('\n');
    out.push_str(&format_communities(g, top_n.min(6)));
    out
}

fn short_qualified_name(n: &RawNode) -> &str {
    n.id.split_once("::")
        .map(|(_, after_file)| after_file)
        .unwrap_or(n.name.as_str())
}

pub fn format_hotspots(g: &KnowledgeGraph, top_n: usize) -> String {
    let mut out = String::new();
    let spots = g.hotspots(top_n);
    let _ = writeln!(
        out,
        "HOTSPOTS (top {} by coupling & PageRank):",
        spots.len()
    );
    if spots.is_empty() {
        out.push_str("  (none)\n");
        return out;
    }
    for (rank, h) in spots.iter().enumerate() {
        let n = &g.nodes[h.node_idx];
        let cov_tag = if h.covered_by_tests > 0 {
            format!("tests:{}", h.covered_by_tests)
        } else if h.covered {
            format!("tests:0 within {HOTSPOT_DEPTH} hops, reached from farther")
        } else if h.uncovered {
            "UNCOVERED!".to_string()
        } else {
            "tests:0".to_string()
        };
        let _ = writeln!(
            out,
            "  {}. [{}] {} ({}:{}) | in:{} out:{} pr:{:.4} | {}",
            rank + 1,
            n.kind.as_str(),
            short_qualified_name(n),
            n.file,
            n.line,
            h.in_degree,
            h.out_degree,
            h.pagerank,
            cov_tag
        );
    }
    out
}

pub fn format_cycles(g: &KnowledgeGraph) -> String {
    let mut out = String::new();
    let cycles = g.find_cycles();
    let _ = writeln!(out, "CYCLES (Tarjan SCC): {}", cycles.len());
    if cycles.is_empty() {
        out.push_str("  0 dependency or call cycles detected.\n");
    } else {
        for c in &cycles {
            let _ = writeln!(out, "  - [{}] {}", c.kind, c.members.join(" <-> "));
        }
    }
    out
}

pub fn format_communities(g: &KnowledgeGraph, top_n: usize) -> String {
    let mut out = String::new();
    let comms = g.communities();
    let _ = writeln!(
        out,
        "COMMUNITIES (top {} of {} clusters):",
        top_n.min(comms.len()),
        comms.len()
    );
    for c in comms.iter().take(top_n) {
        let sample: Vec<&str> = c
            .members
            .iter()
            .take(5)
            .map(|&i| g.nodes[i].name.as_str())
            .collect();
        let _ = writeln!(
            out,
            "  - C{} [{}] size:{} cohesion:{:.2} (in:{} ext:{}) | {}",
            c.id,
            c.label,
            c.members.len(),
            c.cohesion,
            c.internal_edges,
            c.external_edges,
            sample.join(", ")
        );
    }
    out
}

/// An answer about a symbol, or the statement that there is none.
pub type Answer = Result<String, String>;

pub fn format_symbol(g: &KnowledgeGraph, query: &str) -> Answer {
    let mut out = String::new();
    let matches = g.match_nodes(query, 5);
    if matches.is_empty() {
        return Err(format!("No symbol matching '{}'.\n", printable(query)));
    }

    for idx in matches {
        let n = &g.nodes[idx];
        let _ = writeln!(
            out,
            "SYMBOL [{}] {} (id: {}) @ {}:{}-{} {}",
            n.kind.as_str(),
            n.name,
            n.id,
            n.file,
            n.line,
            n.end_line,
            if n.is_test { "[TEST]" } else { "" }
        );
        let uses = |e: &&ResolvedEdge| e.kind != EdgeKind::Defines;
        let callers: Vec<&ResolvedEdge> = g.incoming(idx).filter(uses).collect();
        let callees: Vec<&ResolvedEdge> = g.outgoing(idx).iter().filter(uses).collect();
        let ends = [
            ("INCOMING", "<-", callers, true),
            ("OUTGOING", "->", callees, false),
        ];
        for (title, arrow, edges, incoming) in ends {
            let _ = writeln!(out, "  {title} ({}):", edges.len());
            for e in edges.iter().take(MAX_LISTED_LINKS) {
                let other = if incoming { e.from } else { e.to };
                let _ = writeln!(
                    out,
                    "    {arrow} [{}] {} ({}:{})",
                    e.kind.as_str(),
                    g.nodes[other].id,
                    g.edge_file(e),
                    e.line
                );
            }
        }
    }
    Ok(out)
}

/// Finds what a query names. When it could name others too, `notes` says so: an answer
/// about one of three functions called `run` must not look like the answer about all.
fn find_or_say(
    g: &KnowledgeGraph,
    query: &str,
    role: &str,
    notes: &mut String,
) -> Result<usize, String> {
    let Some(Found { idx, others }) = g.find(query) else {
        return Err(format!(
            "{role} '{}' not found in the graph.\n",
            printable(query)
        ));
    };
    if !others.is_empty() {
        let ids: Vec<&str> = others
            .iter()
            .take(MAX_LISTED_OTHERS)
            .map(|&i| g.nodes[i].id.as_str())
            .collect();
        let _ = writeln!(
            notes,
            "AMBIGUOUS    | '{}' also matches {} other symbols: {}{} | this answer is about {}; pass a full id to choose",
            printable(query),
            others.len(),
            ids.join(", "),
            more(others.len(), MAX_LISTED_OTHERS),
            g.nodes[idx].id
        );
    }
    Ok(idx)
}

pub fn format_blast(g: &KnowledgeGraph, target_query: &str, max_depth: usize) -> Answer {
    let mut notes = String::new();
    let idx = find_or_say(g, target_query, "Target", &mut notes)?;
    let mut out = String::new();
    let rep = g.blast_radius(idx, max_depth);
    let target = &g.nodes[rep.target_idx];

    let _ = writeln!(
        out,
        "BLAST RADIUS | target: {} ({}:{}) | depth:{} | verdict: {}",
        target.id, target.file, target.line, rep.max_depth, rep.risk_verdict
    );
    out.push_str(&notes);
    let _ = writeln!(
        out,
        "IMPACT       | prod_callers: {} | reaching_tests: {}",
        rep.prod_callers.len(),
        rep.reaching_tests.len()
    );

    // Lists are capped so one MCP answer on a hub does not flood an agent's context; the
    // counts above stay exact and the nearest hops are printed first (BFS order).
    if !rep.prod_callers.is_empty() {
        out.push_str("  PRODUCTION CALLERS:\n");
        for hop in rep.prod_callers.iter().take(MAX_LISTED_CALLERS) {
            let n = &g.nodes[hop.node_idx];
            let _ = writeln!(
                out,
                "    [hop {} via {}] {} ({}:{})",
                hop.distance,
                hop.via_kind.as_str(),
                n.id,
                n.file,
                n.line
            );
        }
        push_more(&mut out, rep.prod_callers.len(), MAX_LISTED_CALLERS);
    }

    if !rep.reaching_tests.is_empty() {
        out.push_str("  COVERING TESTS:\n");
        for (dist, tidx) in rep.reaching_tests.iter().take(MAX_LISTED_TESTS) {
            let tn = &g.nodes[*tidx];
            let _ = writeln!(out, "    [hop {dist}] {} ({}:{})", tn.id, tn.file, tn.line);
        }
        push_more(&mut out, rep.reaching_tests.len(), MAX_LISTED_TESTS);
    }
    Ok(out)
}

const MAX_LISTED_CALLERS: usize = 50;
const MAX_LISTED_TESTS: usize = 20;
const MAX_LISTED_LINKS: usize = 15;
const MAX_LISTED_OTHERS: usize = 5;
/// Cycles, hotspots and dead symbols named by the gate, each.
const MAX_LISTED_FAILURES: usize = 50;
const MAX_LISTED_MEMBERS: usize = 40;

fn push_more(out: &mut String, total: usize, listed: usize) {
    if total > listed {
        let _ = writeln!(
            out,
            "    ... +{} more (lower --depth to narrow)",
            total - listed
        );
    }
}

/// ` (+3 more)`, or nothing when everything was listed.
fn more(total: usize, listed: usize) -> String {
    match total.saturating_sub(listed) {
        0 => String::new(),
        rest => format!(" (+{rest} more)"),
    }
}

fn cycle_members(c: &Cycle) -> String {
    let shown = c.members.len().min(MAX_LISTED_MEMBERS);
    c.members[..shown].join(" <-> ") + &more(c.members.len(), shown)
}

/// Adds one line per failure, up to `MAX_LISTED_FAILURES`.
fn push_failures(out: &mut String, lines: impl ExactSizeIterator<Item = String>) {
    let rest = more(lines.len(), MAX_LISTED_FAILURES);
    for line in lines.take(MAX_LISTED_FAILURES) {
        let _ = writeln!(out, "  ! {line}");
    }
    if !rest.is_empty() {
        let _ = writeln!(out, "  !{rest}");
    }
}

pub fn format_path(g: &KnowledgeGraph, from_q: &str, to_q: &str) -> Answer {
    let mut notes = String::new();
    let from_idx = find_or_say(g, from_q, "Source", &mut notes)?;
    let to_idx = find_or_say(g, to_q, "Target", &mut notes)?;
    let mut out = String::new();
    let (from, to) = (&g.nodes[from_idx].id, &g.nodes[to_idx].id);

    match g.shortest_path(from_idx, to_idx) {
        Some((steps, _)) if steps.is_empty() => {
            let _ = writeln!(out, "PATH (0 hops): {from}");
        }
        Some((steps, directed)) => {
            let title = if directed {
                "SHORTEST PATH"
            } else {
                "NO DIRECTED PATH; UNDIRECTED CONNECTION"
            };
            let _ = writeln!(out, "{title} ({} hops): {from} -> {to}", steps.len());
            for (i, s) in steps.iter().enumerate() {
                let (left, right) = if s.reversed {
                    ("<--", "--")
                } else {
                    ("--", "-->")
                };
                let _ = writeln!(
                    out,
                    "  {}. {} {left}[{} @ {}:{}]{right} {}",
                    i + 1,
                    g.nodes[s.start()].id,
                    s.edge.kind.as_str(),
                    g.edge_file(&s.edge),
                    s.edge.line,
                    g.nodes[s.end()].id
                );
            }
        }
        None => {
            let _ = writeln!(out, "NO PATH found between {from} and {to}.");
        }
    }
    Ok(out + &notes)
}

pub fn format_dead(g: &KnowledgeGraph) -> String {
    let mut out = String::new();
    let dead = g.dead_symbols();
    let _ = writeln!(
        out,
        "UNREFERENCED SYMBOLS (in-degree 0): {} | static candidates: framework callbacks, \
         trait/interface impls and dynamic calls are not seen; confirm with a text search \
         before deleting",
        dead.len()
    );
    if dead.is_empty() {
        out.push_str("  0 unreferenced symbols.\n");
    } else {
        for idx in dead {
            let n = &g.nodes[idx];
            let _ = writeln!(
                out,
                "  - [{}] {} ({}:{})",
                n.kind.as_str(),
                n.id,
                n.file,
                n.line
            );
        }
    }
    out
}

/// The gate's verdict. A failure stands whatever was not parsed: the cycle or hotspot it
/// names is real. A pass over a graph that saw the smaller part of the repository proves
/// nothing, so it is INCONCLUSIVE instead.
pub fn check_verdict(rep: &GateReport, stats: &ScanStats) -> &'static str {
    if !rep.passed {
        "FAIL"
    } else if stats.mostly_unparsed() {
        "INCONCLUSIVE"
    } else {
        "PASS"
    }
}

pub fn format_check(
    rep: &GateReport,
    g: &KnowledgeGraph,
    stats: &ScanStats,
    quiet: bool,
    strict: bool,
) -> String {
    let verdict = check_verdict(rep, stats);
    if quiet && verdict == "PASS" && stats.saw_everything() {
        return String::new();
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "L0-GRAPH GATE | verdict:{verdict} | cycles:{} | uncovered_hotspots:{} | dead_symbols:{}",
        rep.cycles.len(),
        rep.uncovered_hotspots.len(),
        rep.dead_symbols.len()
    );
    let cycle = |c: &Cycle| format!("CYCLE [{}]: {}", c.kind, cycle_members(c));
    push_failures(&mut out, rep.cycles.iter().map(cycle));
    let hotspots = rep.uncovered_hotspots.iter().map(|h| {
        let n = &g.nodes[h.node_idx];
        format!(
            "UNCOVERED HOTSPOT: {} ({}:{}) in:{} out:{} tests:0",
            n.id, n.file, n.line, h.uses, h.out_degree
        )
    });
    push_failures(&mut out, hotspots);
    // Unreferenced symbols only fail the gate in strict mode; listing them otherwise
    // buries the actual failure under hundreds of low-precision candidates.
    if strict && !rep.passed {
        let dead = rep.dead_symbols.iter().map(|&idx| {
            let n = &g.nodes[idx];
            format!("DEAD SYMBOL: {} ({}:{})", n.id, n.file, n.line)
        });
        push_failures(&mut out, dead);
    }
    if !stats.unparsed.is_empty() {
        let _ = writeln!(
            out,
            "  ? NOT PARSED: {} source files ({}) against {} read in full; the gate did not see them",
            total(&stats.unparsed),
            list(&stats.unparsed),
            stats.whole()
        );
    }
    if !stats.skipped.is_empty() {
        let _ = writeln!(
            out,
            "  ? SKIPPED: {} source files ({}) against {} read in full; the gate did not see all of them",
            total(&stats.skipped),
            list(&stats.skipped),
            stats.whole()
        );
    }
    if stats.total_files == 0 {
        out.push_str("  ? NOTHING PARSED: there is no graph to judge\n");
    }
    out
}

/// Like `check_verdict`: what is new is real, and nothing new in a graph that saw the
/// smaller part of the repository proves nothing.
pub fn diff_verdict(diff: &ArchDiff, stats: &ScanStats) -> &'static str {
    if !diff.new_cycles.is_empty() || !diff.new_uncovered_hotspots.is_empty() {
        "FAIL"
    } else if stats.mostly_unparsed() {
        "INCONCLUSIVE"
    } else {
        "PASS"
    }
}

pub fn format_diff(diff: &ArchDiff, stats: &ScanStats) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "ARCH DIFF | gate:{} | nodes:{}->{} edges:{}->{}",
        diff_verdict(diff, stats),
        diff.old_nodes,
        diff.new_nodes,
        diff.old_edges,
        diff.new_edges
    );
    let _ = writeln!(
        out,
        "DELTA     | added_symbols:{} removed_symbols:{} new_cycles:{} new_uncovered_hotspots:{}",
        diff.added_symbols,
        diff.removed_symbols,
        diff.new_cycles.len(),
        diff.new_uncovered_hotspots.len()
    );
    let cycle = |c: &Cycle| format!("NEW CYCLE [{}]: {}", c.kind, cycle_members(c));
    push_failures(&mut out, diff.new_cycles.iter().map(cycle));
    let hotspot = |id: &String| format!("NEW UNCOVERED HOTSPOT: {id}");
    push_failures(&mut out, diff.new_uncovered_hotspots.iter().map(hotspot));
    out + &format_footer(stats)
}

/// Writes the whole graph as one JSON object.
pub fn write_graph_json(
    out: &mut dyn Write,
    g: &KnowledgeGraph,
    stats: &ScanStats,
) -> io::Result<()> {
    let object = |counts: &[(String, usize)]| {
        let members: Vec<String> = counts
            .iter()
            .map(|(k, n)| format!("\"{}\":{n}", json_escape(k)))
            .collect();
        format!("{{{}}}", members.join(","))
    };
    write!(
        out,
        "{{\"files\":{},\"lines\":{},\"elapsed_ms\":{:.2},\"cache_hits\":{},\"unparsed\":{},\"skipped\":{},\"nodes\":[",
        g.files.len(),
        g.total_lines,
        stats.elapsed_ms,
        stats.cache_hits,
        object(&stats.unparsed),
        object(&stats.skipped)
    )?;
    for (i, n) in g.nodes.iter().enumerate() {
        write!(
            out,
            "{}{{\"id\":\"{}\",\"name\":\"{}\",\"kind\":\"{}\",\"file\":\"{}\",\"line\":{},\"end_line\":{},\"is_test\":{}}}",
            if i > 0 { "," } else { "" },
            json_escape(&n.id),
            json_escape(&n.name),
            n.kind.as_str(),
            json_escape(&n.file),
            n.line,
            n.end_line,
            n.is_test
        )?;
    }
    write!(out, "],\"edges\":[")?;
    for (i, e) in g.edges.iter().enumerate() {
        write!(
            out,
            "{}{{\"from\":\"{}\",\"to\":\"{}\",\"kind\":\"{}\",\"file\":\"{}\",\"line\":{}}}",
            if i > 0 { "," } else { "" },
            json_escape(&g.nodes[e.from].id),
            json_escape(&g.nodes[e.to].id),
            e.kind.as_str(),
            json_escape(g.edge_file(e)),
            e.line
        )?;
    }
    writeln!(out, "]}}")
}
