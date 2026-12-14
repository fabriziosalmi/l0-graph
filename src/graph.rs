//! The graph and what is computed on it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::model::{EdgeKind, FileExtract, Language, NodeKind, RawEdge, RawNode, Workspace};
use crate::modules::{dir_of, file_stem, THIS_FILE};
use crate::resolve::{is_type, Resolver};

/// Edges one graph may hold. A call can bind to several methods, so the budget of the
/// extraction does not bound them.
const MAX_EDGES: usize = 4_000_000;
/// Uses from which a symbol is a hotspot, unless `--min-in` says otherwise.
pub const HOTSPOT_MIN_IN: usize = 3;
/// Hops for the number of tests shown next to a hotspot.
pub const HOTSPOT_DEPTH: usize = 6;

#[derive(Debug, Clone, Copy)]
pub struct ResolvedEdge {
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
    /// Index in `KnowledgeGraph::files`.
    pub file: u32,
    pub line: u32,
}

#[derive(Debug, Clone)]
pub struct KnowledgeGraph {
    pub files: Vec<Arc<str>>,
    pub total_lines: usize,
    pub lang_counts: BTreeMap<Language, usize>,
    pub nodes: Vec<RawNode>,
    /// Sorted by `from`.
    pub edges: Vec<ResolvedEdge>,
    /// Files that are only partly in the graph: read in part, or with edges left out
    /// because of `MAX_EDGES`.
    pub partial_files: usize,
    /// Those of them that were read to the end.
    pub truncated_files: usize,
    out_start: Vec<usize>,
    in_list: Vec<u32>,
    in_start: Vec<usize>,
    node_files: Vec<usize>,
    id_to_idx: HashMap<String, usize>,
    name_to_indices: HashMap<String, Vec<usize>>,
    /// Nodes that a test reaches through calls, at any distance.
    reached: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct Hotspot {
    pub node_idx: usize,
    pub in_degree: usize,
    pub out_degree: usize,
    pub pagerank: f64,
    /// Tests within `HOTSPOT_DEPTH` hops.
    pub covered_by_tests: usize,
    /// A test reaches it at some distance.
    pub covered: bool,
    /// Used `HOTSPOT_MIN_IN` times or more, and no test reaches it.
    pub uncovered: bool,
}

/// A symbol many others use and no test reaches.
#[derive(Debug, Clone)]
pub struct Uncovered {
    pub node_idx: usize,
    /// Uses, without imports: an import does not run anything, so it neither makes a
    /// symbol a hotspot nor covers it.
    pub uses: usize,
    pub out_degree: usize,
}

#[derive(Debug, Clone)]
pub struct Cycle {
    pub kind: &'static str, // "file_cycle" or "call_cycle"
    pub members: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Community {
    pub id: usize,
    pub label: String,
    pub members: Vec<usize>,
    pub internal_edges: usize,
    pub external_edges: usize,
    pub cohesion: f64,
}

#[derive(Debug, Clone)]
pub struct BlastHop {
    pub distance: usize,
    pub node_idx: usize,
    pub via_kind: EdgeKind,
}

#[derive(Debug, Clone)]
pub struct BlastReport {
    pub target_idx: usize,
    pub max_depth: usize,
    pub prod_callers: Vec<BlastHop>,
    pub reaching_tests: Vec<(usize, usize)>,
    pub risk_verdict: &'static str,
}

#[derive(Debug, Clone)]
pub struct PathStep {
    pub edge: ResolvedEdge,
    /// True when the step walks the edge backwards (`to -> from` in the graph).
    pub reversed: bool,
}

/// What a query names: the symbol that is used, and the others it could have meant.
#[derive(Debug, Clone)]
pub struct Found {
    pub idx: usize,
    pub others: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct ArchDiff {
    pub old_nodes: usize,
    pub new_nodes: usize,
    pub old_edges: usize,
    pub new_edges: usize,
    pub added_symbols: usize,
    pub removed_symbols: usize,
    pub new_cycles: Vec<Cycle>,
    pub new_uncovered_hotspots: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GateReport {
    pub passed: bool,
    pub cycles: Vec<Cycle>,
    pub uncovered_hotspots: Vec<Uncovered>,
    pub dead_symbols: Vec<usize>,
}

/// Nodes of all files, without duplicates, with the tables and variables that are only
/// referenced.
struct NodeTable {
    nodes: Vec<RawNode>,
    node_files: Vec<usize>,
    ids: HashMap<String, usize>,
}

impl NodeTable {
    fn collect(files: &mut [FileExtract]) -> Self {
        let mut table = NodeTable {
            nodes: Vec::new(),
            node_files: Vec::new(),
            ids: HashMap::new(),
        };
        for (f, ext) in files.iter_mut().enumerate() {
            for n in std::mem::take(&mut ext.nodes) {
                table.add(n, f);
            }
        }
        for (f, ext) in files.iter().enumerate() {
            for e in &ext.edges {
                for id in [&*e.from_id, e.to_target.as_str()] {
                    table.add_referenced(id, e, f, &ext.path);
                }
            }
        }
        table
    }

    fn add(&mut self, node: RawNode, file: usize) {
        if !self.ids.contains_key(&node.id) {
            self.ids.insert(node.id.clone(), self.nodes.len());
            self.nodes.push(node);
            self.node_files.push(file);
        }
    }

    fn add_referenced(&mut self, id: &str, e: &RawEdge, file: usize, path: &Arc<str>) {
        let (kind, name) = match id.split_once(':') {
            Some(("table", name)) => (NodeKind::SqlTable, name),
            Some(("env", name)) => (NodeKind::EnvVar, name),
            _ => return,
        };
        if self.ids.contains_key(id) {
            return;
        }
        let node = RawNode {
            id: id.to_string(),
            name: name.to_string(),
            kind,
            file: path.clone(),
            line: e.line,
            end_line: e.line,
            is_test: false,
        };
        self.add(node, file);
    }
}

/// Edges without repetitions, up to `cap`.
struct EdgeList {
    cap: usize,
    edges: Vec<ResolvedEdge>,
    seen: HashSet<(usize, usize, EdgeKind)>,
    full: bool,
}

impl EdgeList {
    fn add_edge(&mut self, e: ResolvedEdge) {
        if e.from == e.to || self.seen.contains(&(e.from, e.to, e.kind)) {
            return;
        }
        if self.edges.len() >= self.cap {
            self.full = true;
            return;
        }
        self.seen.insert((e.from, e.to, e.kind));
        self.edges.push(e);
    }
}

/// Links the edges of one file. `lines` beyond `u32` do not exist: a file has 2 MB.
fn link_file(
    f: usize,
    ext: &FileExtract,
    resolver: &Resolver,
    table: &NodeTable,
    out: &mut EdgeList,
) {
    let at = |from: usize, to: usize, kind: EdgeKind, line: usize| ResolvedEdge {
        from,
        to,
        kind,
        file: f as u32,
        line: line as u32,
    };
    if let Some(&file_node) = table.ids.get(&format!("file:{}", ext.path)) {
        for (i, import) in ext.imports.iter().enumerate() {
            // An export of the file itself is no dependency.
            let script = matches!(ext.lang, Language::TypeScript | Language::JavaScript);
            if import.module == THIS_FILE && script {
                continue;
            }
            if let Some(to) = resolver.import_target(f, i) {
                // `mod x;` says where a module is: a parent and its child that uses it
                // are not a cycle for that alone.
                let kind = if import.module == "mod" && ext.lang == Language::Rust {
                    EdgeKind::Defines
                } else {
                    EdgeKind::Imports
                };
                out.add_edge(at(file_node, to, kind, import.line));
            }
        }
    }

    type Question<'q> = (&'q str, Option<&'q str>, Option<&'q str>, bool, EdgeKind);
    let mut answers: HashMap<Question, Vec<usize>> = HashMap::new();
    let mut from: Option<(&Arc<str>, Option<usize>)> = None;
    for raw in &ext.edges {
        let known = from.filter(|(id, _)| Arc::ptr_eq(id, &raw.from_id));
        let (_, from_idx) = *from
            .insert(known.unwrap_or_else(|| (&raw.from_id, table.ids.get(&*raw.from_id).copied())));
        let Some(from_idx) = from_idx else {
            continue;
        };
        if let Some(&to) = table.ids.get(&raw.to_target) {
            out.add_edge(at(from_idx, to, raw.kind, raw.line));
            continue;
        }
        let question = (
            raw.to_target.as_str(),
            raw.qualifier.as_deref(),
            resolver.owner(from_idx),
            table.nodes[from_idx].is_test,
            raw.kind,
        );
        let targets = answers.entry(question).or_insert_with(|| {
            let qualifier = raw.qualifier.as_deref();
            let mut found = resolver.targets(f, from_idx, &raw.to_target, qualifier);
            if raw.kind == EdgeKind::Implements {
                found.retain(|&n| is_type(table.nodes[n].kind));
            }
            found
        });
        for &to in targets.iter() {
            out.add_edge(at(from_idx, to, raw.kind, raw.line));
        }
    }
}

/// Offsets of the edges of each node in a list ordered by node.
fn offsets(count: usize, nodes: impl Iterator<Item = usize>) -> Vec<usize> {
    let mut start = vec![0usize; count + 1];
    for n in nodes {
        start[n + 1] += 1;
    }
    for i in 0..count {
        start[i + 1] += start[i];
    }
    start
}

impl KnowledgeGraph {
    pub fn build(ws: Workspace) -> Self {
        Self::build_within(ws, MAX_EDGES)
    }

    /// `build` with another limit on the number of edges.
    pub fn build_within(ws: Workspace, max_edges: usize) -> Self {
        let Workspace { mut files, roots } = ws;
        let mut lang_counts = BTreeMap::new();
        let mut total_lines = 0usize;
        for ext in &files {
            *lang_counts.entry(ext.lang).or_insert(0) += 1;
            total_lines += ext.lines;
        }

        let table = NodeTable::collect(&mut files);
        let paths: Vec<(&str, Language)> = files.iter().map(|f| (&*f.path, f.lang)).collect();
        let resolver = Resolver::new(
            &files,
            &paths,
            &roots,
            &table.nodes,
            &table.node_files,
            &table.ids,
        );
        let mut list = EdgeList {
            cap: max_edges,
            edges: Vec::new(),
            seen: HashSet::new(),
            full: false,
        };
        let (mut partial_files, mut truncated_files) = (0, 0);
        for (f, ext) in files.iter().enumerate() {
            list.full = false;
            link_file(f, ext, &resolver, &table, &mut list);
            partial_files += usize::from(list.full || ext.partial);
            truncated_files += usize::from(list.full && !ext.partial);
        }
        drop(resolver);

        let mut edges = list.edges;
        edges.sort_by_key(|e| (e.from, e.file, e.line, e.to, e.kind));
        let count = table.nodes.len();
        let out_start = offsets(count, edges.iter().map(|e| e.from));
        let in_start = offsets(count, edges.iter().map(|e| e.to));
        let mut in_list: Vec<u32> = (0..edges.len() as u32).collect();
        in_list.sort_by_key(|&i| (edges[i as usize].to, i));

        let mut name_to_indices: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, n) in table.nodes.iter().enumerate() {
            name_to_indices.entry(n.name.clone()).or_default().push(i);
        }
        let mut graph = KnowledgeGraph {
            files: files.iter().map(|f| f.path.clone()).collect(),
            total_lines,
            lang_counts,
            nodes: table.nodes,
            edges,
            partial_files,
            truncated_files,
            out_start,
            in_list,
            in_start,
            node_files: table.node_files,
            id_to_idx: table.ids,
            name_to_indices,
            reached: Vec::new(),
        };
        graph.reached = graph.reached_by_tests();
        graph
    }

    pub fn outgoing(&self, idx: usize) -> &[ResolvedEdge] {
        &self.edges[self.out_start[idx]..self.out_start[idx + 1]]
    }

    pub fn incoming(&self, idx: usize) -> impl Iterator<Item = &ResolvedEdge> {
        self.in_list[self.in_start[idx]..self.in_start[idx + 1]]
            .iter()
            .map(|&i| &self.edges[i as usize])
    }

    pub fn edge_file(&self, e: &ResolvedEdge) -> &str {
        &self.files[e.file as usize]
    }

    /// Every node a test reaches. Imports do not count: a test that imports a module does
    /// not run what it does not call.
    fn reached_by_tests(&self) -> Vec<bool> {
        let mut reached: Vec<bool> = self.nodes.iter().map(|n| n.is_test).collect();
        let mut queue: Vec<usize> = (0..self.nodes.len()).filter(|&i| reached[i]).collect();
        while let Some(u) = queue.pop() {
            for e in self.outgoing(u) {
                if is_use(e.kind) && !reached[e.to] {
                    reached[e.to] = true;
                    queue.push(e.to);
                }
            }
        }
        reached
    }

    /// What a type or a file is made of: its methods, or its declarations and theirs.
    fn parts(&self, idx: usize) -> Vec<usize> {
        let mut parts: Vec<usize> = Vec::new();
        let mut next = vec![idx];
        while let Some(u) = next.pop() {
            if !is_type(self.nodes[u].kind) && self.nodes[u].kind != NodeKind::File {
                continue;
            }
            for e in self.outgoing(u) {
                if e.kind == EdgeKind::Defines && self.nodes[e.to].kind != NodeKind::File {
                    parts.push(e.to);
                    next.push(e.to);
                }
            }
        }
        parts.sort_unstable();
        parts.dedup();
        parts
    }

    /// True when a test reaches the symbol, or a part of it, at any distance.
    pub fn is_covered(&self, idx: usize) -> bool {
        self.reached[idx] || self.parts(idx).iter().any(|&p| self.reached[p])
    }

    pub fn coupling_in_degree(&self, idx: usize) -> usize {
        self.in_degree(idx, |kind| kind != EdgeKind::Defines)
    }

    fn in_degree(&self, idx: usize, counts: fn(EdgeKind) -> bool) -> usize {
        let uses = |i: usize| self.incoming(i).filter(|e| counts(e.kind)).count();
        // A type is used through its methods too.
        let methods: usize = if is_type(self.nodes[idx].kind) {
            self.outgoing(idx)
                .iter()
                .filter(|e| e.kind == EdgeKind::Defines)
                .map(|e| uses(e.to))
                .sum()
        } else {
            0
        };
        uses(idx) + methods
    }

    pub fn coupling_out_degree(&self, idx: usize) -> usize {
        self.outgoing(idx)
            .iter()
            .filter(|e| e.kind != EdgeKind::Defines)
            .count()
    }

    /// The node a query names: an identifier, else an exact name, else a part of either.
    /// Among several, the one with most links.
    pub fn find(&self, query: &str) -> Option<Found> {
        if let Some(&idx) = self.id_to_idx.get(query) {
            let others = Vec::new();
            return Some(Found { idx, others });
        }
        let mut matches = match self.name_to_indices.get(query) {
            Some(same_name) => same_name.clone(),
            None => {
                let q = query.to_ascii_lowercase();
                let contain = self.nodes.iter().enumerate().filter(|(_, n)| {
                    n.name.to_ascii_lowercase().contains(&q)
                        || n.id.to_ascii_lowercase().contains(&q)
                });
                let all: Vec<usize> = contain.map(|(i, _)| i).collect();
                let same_but_case: Vec<usize> = all
                    .iter()
                    .copied()
                    .filter(|&i| self.nodes[i].name.eq_ignore_ascii_case(query))
                    .collect();
                if same_but_case.is_empty() {
                    all
                } else {
                    same_but_case
                }
            }
        };
        matches.sort_by_cached_key(|&i| (std::cmp::Reverse(self.links(i)), i));
        let mut matches = matches.into_iter();
        let idx = matches.next()?;
        let others = matches.collect();
        Some(Found { idx, others })
    }

    fn links(&self, idx: usize) -> usize {
        self.coupling_in_degree(idx) + self.coupling_out_degree(idx)
    }

    pub fn match_nodes(&self, query: &str, limit: usize) -> Vec<usize> {
        let q_lower = query.to_ascii_lowercase();
        let mut matches: Vec<(bool, usize, usize)> = Vec::new();
        for (i, n) in self.nodes.iter().enumerate() {
            let name = n.name.to_ascii_lowercase();
            let id = n.id.to_ascii_lowercase();
            if name.contains(&q_lower) || id.contains(&q_lower) {
                matches.push((name == q_lower || id == q_lower, self.links(i), i));
            }
        }
        matches.sort_by_key(|&(exact, links, i)| (!exact, std::cmp::Reverse(links), i));
        matches.into_iter().take(limit).map(|m| m.2).collect()
    }

    pub fn compute_pagerank(&self) -> Vec<f64> {
        let n = self.nodes.len();
        if n == 0 {
            return Vec::new();
        }
        let damping = 0.85;
        let mut ranks = vec![1.0 / (n as f64); n];
        let mut next_ranks = vec![0.0; n];

        let out_deg: Vec<usize> = (0..n).map(|i| self.coupling_out_degree(i)).collect();

        for _ in 0..25 {
            let mut sink_sum = 0.0;
            for i in 0..n {
                if out_deg[i] == 0 {
                    sink_sum += ranks[i];
                }
            }
            let base = (1.0 - damping) / (n as f64) + damping * sink_sum / (n as f64);
            next_ranks.fill(base);
            for u in 0..n {
                if out_deg[u] == 0 {
                    continue;
                }
                let share = damping * ranks[u] / (out_deg[u] as f64);
                for e in self.outgoing(u) {
                    if e.kind != EdgeKind::Defines {
                        next_ranks[e.to] += share;
                    }
                }
            }
            std::mem::swap(&mut ranks, &mut next_ranks);
        }
        ranks
    }

    /// Symbols that can be a hotspot.
    fn production_symbols(&self) -> impl Iterator<Item = usize> + '_ {
        let nodes = self.nodes.iter().enumerate();
        nodes
            .filter(|(_, n)| n.kind != NodeKind::File && !n.is_test)
            .map(|(i, _)| i)
    }

    pub fn hotspots(&self, top_n: usize) -> Vec<Hotspot> {
        let ranks = self.compute_pagerank();
        let mut spots: Vec<(f64, Hotspot)> = self
            .production_symbols()
            .map(|i| {
                let (ins, outs) = (self.coupling_in_degree(i), self.coupling_out_degree(i));
                let score = (ins as f64) * 2.0 + (outs as f64) * 0.5 + ranks[i] * 100.0;
                let spot = Hotspot {
                    node_idx: i,
                    in_degree: ins,
                    out_degree: outs,
                    pagerank: ranks[i],
                    covered_by_tests: 0,
                    covered: false,
                    uncovered: false,
                };
                (score, spot)
            })
            .filter(|(_, h)| h.in_degree + h.out_degree > 0)
            .collect();
        spots.sort_by(|(a, x), (b, y)| b.total_cmp(a).then_with(|| x.node_idx.cmp(&y.node_idx)));
        spots.truncate(top_n);
        spots
            .into_iter()
            .map(|(_, mut h)| {
                let blast = self.blast_radius(h.node_idx, HOTSPOT_DEPTH);
                h.covered_by_tests = blast.reaching_tests.len();
                h.covered = self.is_covered(h.node_idx);
                h.uncovered = !h.covered && self.in_degree(h.node_idx, is_use) >= HOTSPOT_MIN_IN;
                h
            })
            .collect()
    }

    /// Every symbol with at least `min_in` uses that no test reaches, at any distance,
    /// most used first.
    pub fn uncovered_hotspots(&self, min_in: usize) -> Vec<Uncovered> {
        let mut out: Vec<Uncovered> = self
            .production_symbols()
            .map(|node_idx| Uncovered {
                node_idx,
                uses: self.in_degree(node_idx, is_use),
                out_degree: self.coupling_out_degree(node_idx),
            })
            .filter(|c| c.uses + c.out_degree > 0 && c.uses >= min_in)
            .filter(|c| !self.is_covered(c.node_idx))
            .collect();
        out.sort_by_key(|c| (std::cmp::Reverse(c.uses), c.node_idx));
        out
    }

    /// True for an edge between two files that makes one depend on the other.
    fn is_file_dependency(&self, e: &ResolvedEdge) -> bool {
        let shared = |n: usize| {
            matches!(
                self.nodes[n].kind,
                NodeKind::SqlTable | NodeKind::EnvVar | NodeKind::Endpoint
            )
        };
        let (a, b) = (self.node_files[e.from], self.node_files[e.to]);
        if e.kind == EdgeKind::Defines || a == b || shared(e.from) || shared(e.to) {
            return false;
        }
        // In Go, the files of one directory are a single package.
        let (a, b) = (&self.files[a], &self.files[b]);
        !(a.ends_with(".go") && b.ends_with(".go") && dir_of(a) == dir_of(b))
    }

    /// Detects both file-level dependency cycles and function-level call cycles using Tarjan's SCC.
    pub fn find_cycles(&self) -> Vec<Cycle> {
        let mut file_adj: Vec<Vec<usize>> = vec![Vec::new(); self.files.len()];
        let mut call_adj: Vec<Vec<usize>> = vec![Vec::new(); self.nodes.len()];
        for e in &self.edges {
            if self.is_file_dependency(e) {
                file_adj[self.node_files[e.from]].push(self.node_files[e.to]);
            }
            if e.kind == EdgeKind::Calls {
                call_adj[e.from].push(e.to);
            }
        }
        let mut cycles = Vec::new();
        let mut add = |kind: &'static str, adj: &[Vec<usize>], name: &dyn Fn(usize) -> String| {
            for scc in tarjan_scc(adj).into_iter().filter(|scc| scc.len() > 1) {
                let mut members: Vec<String> = scc.into_iter().map(name).collect();
                members.sort();
                cycles.push(Cycle { kind, members });
            }
        };
        add("file_cycle", &file_adj, &|i| self.files[i].to_string());
        add("call_cycle", &call_adj, &|i| self.nodes[i].id.clone());
        cycles
    }

    pub fn communities(&self) -> Vec<Community> {
        let n = self.nodes.len();
        if n == 0 {
            return Vec::new();
        }

        let mut file_labels: HashMap<&str, usize> = HashMap::new();
        let mut next_label = 0usize;
        let mut labels = vec![0usize; n];
        for (i, node) in self.nodes.iter().enumerate() {
            let lbl = *file_labels.entry(&*node.file).or_insert_with(|| {
                let l = next_label;
                next_label += 1;
                l
            });
            labels[i] = lbl;
        }

        let mut neighbors: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
        for e in &self.edges {
            let weight = if e.kind == EdgeKind::Defines { 1 } else { 3 };
            neighbors[e.from].push((e.to, weight));
            neighbors[e.to].push((e.from, weight));
        }

        for _iter in 0..8 {
            let mut changed = false;
            for i in 0..n {
                if neighbors[i].is_empty() {
                    continue;
                }
                let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
                for &(nb, w) in &neighbors[i] {
                    *counts.entry(labels[nb]).or_insert(0) += w;
                }
                if let Some((&best_lbl, _)) = counts
                    .iter()
                    .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                {
                    if best_lbl != labels[i] {
                        labels[i] = best_lbl;
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }

        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (idx, &lbl) in labels.iter().enumerate() {
            if self.nodes[idx].kind != NodeKind::File {
                groups.entry(lbl).or_default().push(idx);
            }
        }

        let mut result = Vec::new();
        for (cid, members) in groups.into_values().enumerate() {
            if members.is_empty() {
                continue;
            }
            let member_set: HashSet<usize> = members.iter().copied().collect();
            let mut internal = 0usize;
            let mut external = 0usize;
            for &m in &members {
                for e in self.outgoing(m) {
                    if e.kind == EdgeKind::Defines {
                        continue;
                    }
                    if member_set.contains(&e.to) {
                        internal += 1;
                    } else {
                        external += 1;
                    }
                }
            }
            let total = internal + external;
            let cohesion = if total == 0 {
                1.0
            } else {
                (internal as f64) / (total as f64)
            };

            let hub = *members
                .iter()
                .max_by_key(|&&i| self.coupling_in_degree(i) + self.coupling_out_degree(i))
                .unwrap_or(&members[0]);
            let label = format!(
                "{}::{}",
                file_stem(&self.nodes[hub].file),
                self.nodes[hub].name
            );

            result.push(Community {
                id: cid,
                label,
                members,
                internal_edges: internal,
                external_edges: external,
                cohesion,
            });
        }

        result.sort_by_key(|b| std::cmp::Reverse(b.members.len()));
        result
    }

    /// Who uses the target, directly or not, up to `max_depth` hops, and which tests do.
    /// A type or a file is used through its parts. Imports bring the users of a file, but
    /// a test that only imports it does not cover it.
    pub fn blast_radius(&self, target_idx: usize, max_depth: usize) -> BlastReport {
        let target = &self.nodes[target_idx];
        let mut visited: HashSet<usize> = HashSet::from([target_idx]);
        let mut queue: VecDeque<BlastHop> = VecDeque::new();
        let parts = self.parts(target_idx);
        visited.extend(&parts);
        for &part in std::iter::once(&target_idx).chain(&parts) {
            for e in self.incoming(part) {
                let importer = target.kind == NodeKind::File
                    && e.kind == EdgeKind::Imports
                    && !self.nodes[e.from].is_test;
                if (is_use(e.kind) || importer) && visited.insert(e.from) {
                    queue.push_back(BlastHop {
                        distance: 1,
                        node_idx: e.from,
                        via_kind: e.kind,
                    });
                }
            }
        }

        let mut prod_callers = Vec::new();
        let mut reaching_tests = Vec::new();
        if target.is_test {
            reaching_tests.push((0, target_idx));
        }
        while let Some(hop) = queue.pop_front() {
            if hop.distance < max_depth {
                for e in self.incoming(hop.node_idx) {
                    if is_use(e.kind) && visited.insert(e.from) {
                        queue.push_back(BlastHop {
                            distance: hop.distance + 1,
                            node_idx: e.from,
                            via_kind: e.kind,
                        });
                    }
                }
            }
            if self.nodes[hop.node_idx].is_test {
                reaching_tests.push((hop.distance, hop.node_idx));
            } else {
                prod_callers.push(hop);
            }
        }

        let risk_verdict = if !reaching_tests.is_empty() {
            "COVERED"
        } else if self.is_covered(target_idx) {
            "COVERED_BEYOND_DEPTH"
        } else if !prod_callers.is_empty() {
            "UNCOVERED_HIGH_RISK"
        } else {
            "UNREFERENCED_OR_ENTRYPOINT"
        };
        BlastReport {
            target_idx,
            max_depth,
            prod_callers,
            reaching_tests,
            risk_verdict,
        }
    }

    /// Shortest directed path; when none exists, the shortest path ignoring edge direction.
    /// The flag is true for a directed path.
    pub fn shortest_path(&self, start: usize, goal: usize) -> Option<(Vec<PathStep>, bool)> {
        let directed = self.bfs_path(start, goal, false).map(|p| (p, true));
        directed.or_else(|| self.bfs_path(start, goal, true).map(|p| (p, false)))
    }

    fn bfs_path(&self, start: usize, goal: usize, undirected: bool) -> Option<Vec<PathStep>> {
        let mut prev: HashMap<usize, PathStep> = HashMap::new();
        let mut queue = VecDeque::from([start]);
        while let Some(u) = queue.pop_front() {
            if u == goal {
                let mut steps = Vec::new();
                let mut curr = goal;
                while curr != start {
                    let step = prev.remove(&curr)?;
                    curr = step.start();
                    steps.push(step);
                }
                steps.reverse();
                return Some(steps);
            }
            let forward = self.outgoing(u).iter().map(|e| (e, false));
            let back = self.incoming(u).filter(|_| undirected).map(|e| (e, true));
            for (&edge, reversed) in forward.chain(back) {
                let step = PathStep { edge, reversed };
                let next = step.end();
                if next != start && !prev.contains_key(&next) {
                    prev.insert(next, step);
                    queue.push_back(next);
                }
            }
        }
        None
    }

    /// Finds unreferenced non-test symbols (dead code / orphans)
    pub fn dead_symbols(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.is_test {
                continue;
            }
            if !matches!(
                node.kind,
                NodeKind::Function
                    | NodeKind::Struct
                    | NodeKind::Class
                    | NodeKind::Trait
                    | NodeKind::Interface
            ) {
                continue;
            }
            if matches!(
                node.name.as_str(),
                "main" | "init" | "fmt" | "from" | "default" | "new"
            ) || (node.name.starts_with("__") && node.name.ends_with("__"))
            {
                continue;
            }
            if self.coupling_in_degree(idx) == 0 {
                out.push(idx);
            }
        }
        out
    }

    /// Evaluates draconian architectural invariants
    pub fn check_gate(&self, max_cycles: usize, min_hotspot_in_deg: usize) -> GateReport {
        let cycles = self.find_cycles();
        let uncovered_hotspots = self.uncovered_hotspots(min_hotspot_in_deg);
        let dead_symbols = self.dead_symbols();
        let passed = cycles.len() <= max_cycles && uncovered_hotspots.is_empty();
        GateReport {
            passed,
            cycles,
            uncovered_hotspots,
            dead_symbols,
        }
    }

    fn symbol_ids(&self) -> BTreeSet<&str> {
        self.nodes
            .iter()
            .filter(|n| n.kind != NodeKind::File)
            .map(|n| n.id.as_str())
            .collect()
    }

    pub fn diff_against(&self, baseline: &KnowledgeGraph) -> ArchDiff {
        let (old_syms, new_syms) = (baseline.symbol_ids(), self.symbol_ids());

        let key = |c: Cycle| (c.kind, c.members);
        let old_cycles: HashSet<_> = baseline.find_cycles().into_iter().map(key).collect();
        let mut new_cycles = self.find_cycles();
        new_cycles.retain(|c| !old_cycles.contains(&key(c.clone())));

        let old_uncovered: HashSet<&str> = baseline
            .uncovered_hotspots(HOTSPOT_MIN_IN)
            .into_iter()
            .map(|h| baseline.nodes[h.node_idx].id.as_str())
            .collect();
        let new_uncovered_hotspots: Vec<String> = self
            .uncovered_hotspots(HOTSPOT_MIN_IN)
            .into_iter()
            .map(|h| self.nodes[h.node_idx].id.clone())
            .filter(|id| !old_uncovered.contains(id.as_str()))
            .collect();

        ArchDiff {
            old_nodes: baseline.nodes.len(),
            new_nodes: self.nodes.len(),
            old_edges: baseline.edges.len(),
            new_edges: self.edges.len(),
            added_symbols: new_syms.difference(&old_syms).count(),
            removed_symbols: old_syms.difference(&new_syms).count(),
            new_cycles,
            new_uncovered_hotspots,
        }
    }
}

impl PathStep {
    pub fn start(&self) -> usize {
        if self.reversed {
            self.edge.to
        } else {
            self.edge.from
        }
    }

    pub fn end(&self) -> usize {
        if self.reversed {
            self.edge.from
        } else {
            self.edge.to
        }
    }
}

/// True for an edge that runs, reads or extends its target. A definition and an import do
/// not.
fn is_use(kind: EdgeKind) -> bool {
    !matches!(kind, EdgeKind::Defines | EdgeKind::Imports)
}

/// Tarjan's SCC with an explicit call stack, so long call chains cannot overflow the
/// thread stack (the release profile aborts on panic, which would kill the MCP server).
fn tarjan_scc(adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = adj.len();
    let mut index = 0usize;
    let mut indices: Vec<Option<usize>> = vec![None; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack: Vec<usize> = Vec::new();
    let mut sccs = Vec::new();
    // (node, position of the next neighbour to visit)
    let mut work: Vec<(usize, usize)> = Vec::new();

    for root in 0..n {
        if indices[root].is_some() {
            continue;
        }
        work.push((root, 0));
        while let Some(&(v, next)) = work.last() {
            if next == 0 && indices[v].is_none() {
                indices[v] = Some(index);
                lowlink[v] = index;
                index += 1;
                stack.push(v);
                on_stack[v] = true;
            }
            if let Some(&w) = adj[v].get(next) {
                if let Some(top) = work.last_mut() {
                    top.1 += 1;
                }
                match indices[w] {
                    None => work.push((w, 0)),
                    Some(w_idx) if on_stack[w] => lowlink[v] = lowlink[v].min(w_idx),
                    Some(_) => {}
                }
                continue;
            }
            work.pop();
            if Some(lowlink[v]) == indices[v] {
                let mut scc = Vec::new();
                while let Some(w) = stack.pop() {
                    on_stack[w] = false;
                    scc.push(w);
                    if w == v {
                        break;
                    }
                }
                sccs.push(scc);
            }
            if let Some(&(parent, _)) = work.last() {
                lowlink[parent] = lowlink[parent].min(lowlink[v]);
            }
        }
    }
    sccs
}
