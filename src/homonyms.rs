//! Declarations of one file that share a name: two components with their own `onClick`,
//! two inline modules with a `run`. Each keeps its own node, and a call goes to the one
//! that is in scope where the call is written.
//!
//! Only names that collide get a longer identifier: the function, module, class or trait
//! around the declaration (`onClick@Pay`), and a number when that is the same too
//! (`run#2`). One that nothing encloses keeps the plain name, so adding lines, or another
//! declaration inside a function, does not rename it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::blocks::BraceIndex;
use crate::model::{Language, NodeKind, RawEdge, RawNode};

/// Declarations with the same name that one call may stand for.
const MAX_ALTERNATIVES: usize = 8;
/// Scopes looked at, from the line outwards, to find the one around it.
const MAX_LOOKBACK: usize = 64;
const MAX_LABEL: usize = 64;

/// Something with a name that encloses declarations.
pub struct Place {
    /// Empty for what has none, such as `impl Type`.
    pub name: String,
    pub first: usize,
    pub last: usize,
}

/// One of several declarations with the same name.
pub struct Homonym {
    pub id: Arc<str>,
    pub is_test: bool,
    line: usize,
    end_line: usize,
    /// Name of what encloses it.
    label: String,
    /// The lines where its name is in scope; `(0, _)` for the whole file.
    scope: (usize, usize),
}

/// By what follows the path in the identifier: `name`, or `Type::name`. In order of scope.
#[derive(Default)]
pub struct Homonyms {
    by_name: HashMap<String, Vec<Homonym>>,
    /// New identifiers by name and line.
    ids: HashMap<(String, usize), Arc<str>>,
}

impl Homonyms {
    /// Those that the name stands for on `line`: in the innermost scope, all of them when
    /// it has several (one per platform, for instance).
    pub fn in_scope(&self, name: &str, line: usize) -> &[Homonym] {
        let Some(all) = self.by_name.get(name) else {
            return &[];
        };
        let inside = |h: &Homonym| h.scope.0 < line && line <= h.scope.1;
        let after = all.partition_point(|h| h.scope.0 < line);
        let nearest = all[..after]
            .iter()
            .rev()
            .take(MAX_LOOKBACK)
            .find(|h| inside(h))
            .or_else(|| all.first().filter(|h| inside(h)));
        let Some(scope) = nearest.map(|h| h.scope) else {
            return &[];
        };
        let from = all.partition_point(|h| h.scope < scope);
        let to = all.partition_point(|h| h.scope <= scope);
        up_to_a_few(&all[from..to])
    }

    /// Those written in the module `label`.
    pub fn in_module(&self, name: &str, label: &str) -> Vec<&Homonym> {
        let all = self.by_name.get(name).map_or(&[][..], Vec::as_slice);
        let found = all.iter().filter(|h| h.label == label);
        found.take(MAX_ALTERNATIVES).collect()
    }

    /// The identifier of the one declared on `line`.
    pub fn id_of(&self, name: &str, line: usize) -> Option<Arc<str>> {
        self.ids.get(&(name.to_string(), line)).cloned()
    }

    pub fn all(&self, name: &str) -> &[Homonym] {
        up_to_a_few(self.by_name.get(name).map_or(&[], Vec::as_slice))
    }
}

/// A name with more meanings than that says nothing.
fn up_to_a_few(found: &[Homonym]) -> &[Homonym] {
    if found.len() > MAX_ALTERNATIVES {
        &[]
    } else {
        found
    }
}

/// What the new identifiers are taken from.
pub struct Surroundings<'s> {
    pub lang: Language,
    /// `path` of the file.
    pub path: &'s str,
    /// In order of their first line.
    pub places: &'s [Place],
    /// For the languages with braces.
    pub braces: Option<&'s BraceIndex>,
    /// Declarations without a body: overloads, methods of a trait.
    pub bodyless: &'s HashSet<usize>,
}

fn is_declaration(kind: NodeKind) -> bool {
    !matches!(
        kind,
        NodeKind::File | NodeKind::Endpoint | NodeKind::SqlTable | NodeKind::EnvVar
    )
}

/// Gives every declaration its own identifier, and every edge written so far the one it
/// means.
pub fn tell_apart(
    nodes: &mut Vec<RawNode>,
    edges: &mut [RawEdge],
    around: &Surroundings,
) -> Homonyms {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for n in nodes.iter().filter(|n| is_declaration(n.kind)) {
        *count.entry(&n.id).or_insert(0) += 1;
    }
    let repeated: HashSet<String> = count
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(id, _)| id.to_string())
        .collect();
    if repeated.is_empty() {
        return Homonyms::default();
    }

    // Old identifier -> the declarations that had it, by line.
    let mut groups: HashMap<String, Vec<Homonym>> = HashMap::new();
    let mut taken: HashMap<String, usize> = HashMap::new();
    // The first declaration of a symbol, by identifier and scope.
    let mut symbols: HashMap<(String, (usize, usize)), (usize, String)> = HashMap::new();
    let mut dropped: HashSet<usize> = HashSet::new();
    let mut open: Vec<usize> = Vec::new();
    let mut next = 0;
    for (i, node) in nodes.iter_mut().enumerate() {
        while around.places.get(next).is_some_and(|p| p.first < node.line) {
            open.push(next);
            next += 1;
        }
        while open
            .last()
            .is_some_and(|&p| around.places[p].last < node.line)
        {
            open.pop();
        }
        if !is_declaration(node.kind) || !repeated.contains(&node.id) {
            continue;
        }
        let enclosing: Vec<&Place> = open
            .iter()
            .rev()
            .take(MAX_LOOKBACK)
            .map(|&p| &around.places[p])
            .filter(|p| p.last >= node.line)
            .collect();
        let owner = name_in(&node.id, around.path).split_once("::").map(|o| o.0);
        let label: String = enclosing
            .iter()
            .map(|p| p.name.as_str())
            .find(|name| !name.is_empty() && Some(*name) != owner)
            .unwrap_or("")
            .chars()
            .take(MAX_LABEL)
            .collect();
        let scope = match around.braces {
            Some(braces) => braces.block_around(node.line),
            None => enclosing.first().map(|p| (p.first, p.last)),
        }
        .unwrap_or((0, usize::MAX));
        let old = node.id.clone();
        if !label.is_empty() {
            node.id = format!("{old}@{label}");
        }
        // A name is one symbol for its scope in Python, whatever defines it again (an
        // overload, a setter, the other branch of an `if`). So is a type, and so are the
        // overloads of a function and the function.
        let one_symbol = around.lang == Language::Python || node.kind != NodeKind::Function;
        let symbol = (node.id.clone(), scope);
        match symbols.get(&symbol) {
            Some((first, id))
                if one_symbol
                    || around.bodyless.contains(&i)
                    || around.bodyless.contains(first) =>
            {
                dropped.insert(i);
                node.id.clone_from(id);
            }
            _ => {
                let number = taken.entry(node.id.clone()).or_insert(0);
                *number += 1;
                if *number > 1 {
                    node.id = format!("{}#{number}", node.id);
                }
                symbols
                    .entry(symbol)
                    .or_insert_with(|| (i, node.id.clone()));
            }
        }
        groups.entry(old).or_default().push(Homonym {
            id: Arc::from(node.id.as_str()),
            is_test: node.is_test,
            line: node.line,
            end_line: node.end_line,
            label,
            scope,
        });
    }

    for e in edges.iter_mut() {
        if let Some(group) = groups.get(&e.to_target) {
            // A definition is on the line of what it defines, a route right above it.
            let at = group.partition_point(|h| h.line < e.line);
            if let Some(h) = group.get(at) {
                e.to_target = h.id.to_string();
            }
        }
        if let Some(h) = groups.get(&*e.from_id).and_then(|g| around_line(g, e.line)) {
            e.from_id = h.id.clone();
        }
    }

    let mut by_name: HashMap<String, Vec<Homonym>> = HashMap::new();
    let mut ids = HashMap::new();
    for (id, group) in groups {
        let name = name_in(&id, around.path).to_string();
        for h in &group {
            ids.insert((name.clone(), h.line), h.id.clone());
        }
        by_name.entry(name).or_default().extend(group);
    }
    // The same name in another namespace: a type `Run` next to two functions `Run`.
    for n in nodes.iter().filter(|n| is_declaration(n.kind)) {
        let Some(same) = by_name.get_mut(name_in(&n.id, around.path)) else {
            continue;
        };
        if same.len() <= MAX_ALTERNATIVES && !same.iter().any(|h| *h.id == *n.id) {
            same.push(Homonym {
                id: Arc::from(n.id.as_str()),
                is_test: n.is_test,
                line: n.line,
                end_line: n.end_line,
                label: String::new(),
                scope: (0, usize::MAX),
            });
        }
    }
    for same in by_name.values_mut() {
        same.sort_by(|a, b| (a.scope, &a.id, a.line).cmp(&(b.scope, &b.id, b.line)));
        same.dedup_by(|a, b| a.id == b.id && a.scope == b.scope);
    }
    let mut at = 0..nodes.len();
    nodes.retain(|_| at.next().is_some_and(|i| !dropped.contains(&i)));
    Homonyms { by_name, ids }
}

/// The declaration that contains `line`, else the one in scope there. `group` is in order
/// of lines.
fn around_line(group: &[Homonym], line: usize) -> Option<&Homonym> {
    let before = group.partition_point(|h| h.line <= line);
    let near = || group[..before].iter().rev().take(MAX_LOOKBACK);
    near()
        .find(|h| h.end_line >= line)
        .or_else(|| near().find(|h| h.scope.0 < line && line <= h.scope.1))
        .or_else(|| group.first())
}

/// `name` or `Type::name` in `fn:path::Type::name`.
fn name_in<'i>(id: &'i str, path: &str) -> &'i str {
    id.split_once(':')
        .and_then(|(_, rest)| rest.strip_prefix(path))
        .and_then(|rest| rest.strip_prefix("::"))
        .unwrap_or(id)
}
