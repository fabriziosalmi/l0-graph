//! Links names to nodes. One table per file says what every imported name stands for;
//! imports, plain calls and qualified calls are all decided by it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::extract::{is_builtin_name, RECEIVER_EXPR};
use crate::model::{FileExtract, Language, NodeKind, ProjectRoots, RawNode};
use crate::modules::{dir_of, Module, ModuleIndex};

/// Methods one call may bind to. A name that fits more of them says nothing.
const MAX_METHODS: usize = 8;
/// Methods with the same name that are compared for one call.
const MAX_CANDIDATES: usize = 128;
/// Imports of one file that bind the same name.
const MAX_SAME_NAME: usize = 16;
/// Files whose names a file sees through `*` imports, directly or not.
const MAX_STARS: usize = 64;
/// Packages whose methods are considered for a file.
const MAX_PACKAGES: usize = 256;
/// Re-exports followed one after the other.
const MAX_REEXPORTS: usize = 8;

/// What an import stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Binding<'a> {
    /// Standard library, third-party package, or a path that leads nowhere.
    External,
    File(usize),
    Package(&'a str),
    Symbol(usize),
    /// A name of this file that is not a declaration l0-graph knows, such as a variable.
    Unknown(usize),
}

/// What the imports of one file bring in scope.
#[derive(Default)]
struct Scope<'a> {
    names: HashMap<&'a str, Vec<usize>>,
    /// `*` imports.
    stars: Vec<usize>,
    /// Files they lead to, through others too.
    star_files: Vec<usize>,
}

/// The types whose methods a variable of a file may have.
#[derive(Default)]
struct Reach<'a> {
    types: HashSet<usize>,
    packages: Vec<&'a str>,
}

/// Methods with one name that a variable of one file may have.
#[derive(Default)]
struct Methods {
    /// Of the same file or Go package: the receiver decides.
    nearby: Vec<usize>,
    /// Of a type the file imports.
    imported: Vec<usize>,
}

pub struct Resolver<'a> {
    files: &'a [FileExtract],
    nodes: &'a [RawNode],
    ids: &'a HashMap<String, usize>,
    index: ModuleIndex<'a>,
    /// File and enclosing type of each node.
    places: Vec<(usize, Option<&'a str>)>,
    top: HashMap<(usize, &'a str), usize>,
    /// Those with a name that others in their file have, declared inside something.
    nested: HashMap<(usize, &'a str), Vec<usize>>,
    /// Other definitions of a function that `top` has: one per platform, for instance.
    variants: HashMap<usize, Vec<usize>>,
    methods: HashMap<(usize, &'a str), Vec<usize>>,
    /// Methods by file, type and name.
    of_type: HashMap<(usize, &'a str, &'a str), Vec<usize>>,
    by_method: HashMap<&'a str, Vec<usize>>,
    by_owner: HashMap<(&'a str, &'a str), Vec<usize>>,
    go_top: HashMap<(&'a str, &'a str), usize>,
    go_methods: HashMap<(&'a str, &'a str), Vec<usize>>,
    scripts: HashMap<(&'a str, &'a str), usize>,
    /// Every name that stands for a symbol in some file: a call to another name is known
    /// to lead nowhere without asking each `*` import.
    known: HashSet<&'a str>,
    scopes: Vec<Scope<'a>>,
    reach: Vec<Reach<'a>>,
    /// What each import of each file stands for.
    bindings: Vec<Vec<Binding<'a>>>,
    /// For the file whose calls are being resolved.
    by_name: RefCell<(usize, HashMap<String, Rc<Methods>>)>,
}

pub fn is_type(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Struct | NodeKind::Class | NodeKind::Trait | NodeKind::Interface
    )
}

impl<'a> Resolver<'a> {
    /// `places[i]` is the file of node `i`; nodes of no file (tables) come with any.
    pub fn new(
        files: &'a [FileExtract],
        paths: &'a [(&'a str, Language)],
        roots: &'a ProjectRoots,
        nodes: &'a [RawNode],
        node_files: &[usize],
        ids: &'a HashMap<String, usize>,
    ) -> Self {
        let mut r = Resolver {
            files,
            nodes,
            ids,
            index: ModuleIndex::new(paths, roots),
            places: Vec::with_capacity(nodes.len()),
            top: HashMap::new(),
            nested: HashMap::new(),
            variants: HashMap::new(),
            methods: HashMap::new(),
            of_type: HashMap::new(),
            by_method: HashMap::new(),
            by_owner: HashMap::new(),
            go_top: HashMap::new(),
            go_methods: HashMap::new(),
            scripts: HashMap::new(),
            known: HashSet::new(),
            scopes: Vec::with_capacity(files.len()),
            reach: Vec::new(),
            bindings: Vec::with_capacity(files.len()),
            by_name: RefCell::new((usize::MAX, HashMap::new())),
        };
        for (i, (n, &file)) in nodes.iter().zip(node_files).enumerate() {
            r.add_node(i, n, file);
        }
        for ext in files {
            let mut scope = Scope::default();
            let mut star_modules: HashSet<&str> = HashSet::new();
            for (i, import) in ext.imports.iter().enumerate() {
                if import.symbol == "*" {
                    if scope.stars.len() < MAX_STARS && star_modules.insert(&import.module) {
                        scope.stars.push(i);
                    }
                } else if !import.local.is_empty() {
                    let same: &mut Vec<usize> = scope.names.entry(&import.local).or_default();
                    let known = same.iter().any(|&k| {
                        let other = &ext.imports[k];
                        (&other.module, &other.symbol) == (&import.module, &import.symbol)
                    });
                    if !known && same.len() < MAX_SAME_NAME {
                        same.push(i);
                    }
                }
            }
            r.scopes.push(scope);
            r.bindings.push(vec![Binding::External; ext.imports.len()]);
        }
        r.follow_imports();
        r.reach = (0..files.len()).map(|f| r.reach_of(f)).collect();
        r
    }

    fn add_node(&mut self, i: usize, n: &'a RawNode, file: usize) {
        let scoped = is_type(n.kind) || n.kind == NodeKind::Function;
        let path = &self.files[file].path;
        let local =
            n.id.split_once(':')
                .and_then(|(_, rest)| rest.strip_prefix(&**path))
                .and_then(|rest| rest.strip_prefix("::"))
                .unwrap_or("");
        let owner = local
            .split_once("::")
            .map(|(owner, _)| owner)
            .filter(|_| scoped);
        self.places.push((file, owner));
        if !scoped {
            return;
        }
        let lang = self.files[file].lang;
        let dir = dir_of(path);
        let name = n.name.as_str();
        match owner {
            Some(owner) => {
                self.methods.entry((file, name)).or_default().push(i);
                self.by_method.entry(name).or_default().push(i);
                self.by_owner.entry((owner, name)).or_default().push(i);
                let same = self.of_type.entry((file, owner, name)).or_default();
                same.push(i);
                if lang == Language::Go {
                    self.go_methods.entry((dir, name)).or_default().push(i);
                }
            }
            None if label_of(local).is_some() => {
                self.nested.entry((file, name)).or_default().push(i);
            }
            None => {
                self.known.insert(name);
                if let Some(&first) = self.top.get(&(file, name)) {
                    if local.contains('#') {
                        self.variants.entry(first).or_default().push(i);
                    }
                }
                self.top.entry((file, name)).or_insert(i);
                if lang == Language::Go {
                    self.go_top.entry((dir, name)).or_insert(i);
                } else if self.files[file].imports.is_empty() {
                    self.scripts.entry((dir, name)).or_insert(i);
                }
            }
        }
    }

    fn lang(&self, file: usize) -> Language {
        self.files[file].lang
    }

    fn reach_of(&self, file: usize) -> Reach<'a> {
        let mut reach = Reach::default();
        for binding in &self.bindings[file] {
            match *binding {
                Binding::Symbol(n) if is_type(self.nodes[n].kind) => {
                    reach.types.insert(n);
                }
                Binding::Package(dir) => reach.packages.push(dir),
                _ => {}
            }
        }
        reach.packages.sort_unstable();
        reach.packages.dedup();
        reach.packages.truncate(MAX_PACKAGES);
        reach
    }

    /// Finds what every import stands for. A name that a module only re-exports is known
    /// when the import of that module is, so this goes over the open ones until nothing
    /// changes, and each time only over those that depend on something that did.
    fn follow_imports(&mut self) {
        let mut open: Vec<(usize, usize)> = Vec::new();
        for (f, ext) in self.files.iter().enumerate() {
            open.extend((0..ext.imports.len()).map(|i| (f, i)));
        }
        // Files where the last round found the meaning of an import.
        let mut news = vec![true; self.files.len()];
        for _ in 0..=MAX_REEXPORTS {
            let mut found = vec![false; self.files.len()];
            let mut stars_changed = false;
            open.retain(|&(file, i)| {
                let waits_for = match self.bindings[file][i] {
                    Binding::Unknown(f) => f,
                    _ => file,
                };
                if !news[waits_for] && !news[file] {
                    return true;
                }
                let binding = self.follow(file, i);
                if binding != self.bindings[file][i] {
                    found[file] = true;
                    stars_changed |= self.files[file].imports[i].symbol == "*";
                    if matches!(binding, Binding::Symbol(_)) {
                        self.known.insert(&self.files[file].imports[i].local);
                    }
                    self.bindings[file][i] = binding.clone();
                }
                match binding {
                    Binding::External => self.begins_with_an_import(file, i),
                    Binding::Unknown(_) => true,
                    _ => false,
                }
            });
            if !found.contains(&true) {
                break;
            }
            if stars_changed {
                self.follow_stars();
            }
            // A name can come through the `*` imports of a file too.
            news = (0..self.files.len())
                .map(|f| found[f] || self.scopes[f].star_files.iter().any(|&s| found[s]))
                .collect();
        }
    }

    /// In Rust a path can begin with a name that another import of the file binds.
    fn begins_with_an_import(&self, file: usize, import: usize) -> bool {
        let i = &self.files[file].imports[import];
        let path = if i.module.is_empty() {
            &i.symbol
        } else {
            &i.module
        };
        let first = path.split("::").next().unwrap_or(path);
        let bound = self.scopes[file].names.get(first);
        self.lang(file) == Language::Rust
            && bound.is_some_and(|b| b.iter().any(|&other| other != import))
    }

    fn follow_stars(&mut self) {
        for file in 0..self.files.len() {
            let mut reached: Vec<usize> = Vec::new();
            let mut next = 0;
            let mut from = file;
            loop {
                for &i in &self.scopes[from].stars {
                    if let Binding::File(f) = self.bindings[from][i] {
                        if f != file && reached.len() < MAX_STARS && !reached.contains(&f) {
                            reached.push(f);
                        }
                    }
                }
                let Some(&f) = reached.get(next) else {
                    break;
                };
                (from, next) = (f, next + 1);
            }
            self.scopes[file].star_files = reached;
        }
    }

    /// The node an import edge points at: the symbol where it is declared, else the file.
    pub fn import_target(&self, file: usize, import: usize) -> Option<usize> {
        let target = match self.bindings[file][import] {
            Binding::External => return None,
            Binding::Symbol(n) => return Some(n),
            Binding::File(f) | Binding::Unknown(f) => f,
            Binding::Package(dir) => self.index.package_file(dir)?,
        };
        self.ids
            .get(&format!("file:{}", self.files[target].path))
            .copied()
    }

    fn follow(&self, file: usize, import: usize) -> Binding<'a> {
        let i = &self.files[file].imports[import];
        let symbol_in = |f: usize, name: &str| {
            self.symbol(f, name)
                .map_or(Binding::Unknown(f), Binding::Symbol)
        };
        match self.lang(file) {
            Language::Rust => {
                let path = match (i.module.as_str(), i.symbol.as_str()) {
                    ("mod", name) => format!("self::{name}"),
                    ("", name) => name.to_string(),
                    (module, "*") => module.to_string(),
                    (module, name) => format!("{module}::{name}"),
                };
                match self.rust_path(file, &path, Some(import)) {
                    None => Binding::External,
                    Some((f, rest)) => match rest.as_slice() {
                        [] => Binding::File(f),
                        [.., module, last] if self.in_module(f, module, last).is_some() => self
                            .in_module(f, module, last)
                            .map_or(Binding::Unknown(f), Binding::Symbol),
                        [first, .., last] | [first @ last] => match symbol_in(f, last) {
                            Binding::Unknown(_) if first != last => symbol_in(f, first),
                            found => found,
                        },
                    },
                }
            }
            Language::Python if !matches!(i.symbol.as_str(), "" | "*") => {
                let dot = if i.module.ends_with('.') { "" } else { "." };
                let submodule = format!("{}{dot}{}", i.module, i.symbol);
                let in_module = match self.index.resolve(file, &i.module) {
                    Some(Module::File(f, _)) => symbol_in(f, &i.symbol),
                    _ => Binding::External,
                };
                match (in_module, self.index.resolve(file, &submodule)) {
                    (Binding::Symbol(n), _) => Binding::Symbol(n),
                    (_, Some(Module::File(f, _))) => Binding::File(f),
                    (other, _) => other,
                }
            }
            _ => match self.index.resolve(file, &i.module) {
                None => Binding::External,
                Some(Module::Package(dir)) => Binding::Package(dir),
                Some(Module::File(f, _)) => match i.symbol.as_str() {
                    "" | "*" => Binding::File(f),
                    name => symbol_in(f, name),
                },
            },
        }
    }

    /// A Rust path to a file and what follows it. Its first element may be a name that
    /// another `use` of the file binds to a module.
    fn rust_path(
        &self,
        file: usize,
        path: &str,
        except: Option<usize>,
    ) -> Option<(usize, Vec<String>)> {
        let (first, rest) = path.split_once("::").unwrap_or((path, ""));
        if except.is_none() || !rest.is_empty() {
            let bound = self.scopes[file].names.get(first);
            for &i in bound.into_iter().flatten().filter(|i| Some(**i) != except) {
                match self.bindings[file][i] {
                    Binding::File(f) => {
                        return match self.index.resolve(f, &format!("self::{rest}")) {
                            Some(Module::File(f, rest)) => Some((f, rest)),
                            _ => None,
                        }
                    }
                    Binding::Symbol(n) => {
                        let mut segs = vec![self.nodes[n].name.clone()];
                        segs.extend(rest.split("::").filter(|s| !s.is_empty()).map(String::from));
                        return Some((self.places[n].0, segs));
                    }
                    _ => {}
                }
            }
            if bound.is_some_and(|b| b.iter().any(|i| Some(*i) != except)) {
                return None;
            }
        }
        match self.index.resolve(file, path) {
            Some(Module::File(f, rest)) => Some((f, rest)),
            _ => None,
        }
    }

    /// The top-level symbol that `file` gives the name `name`: its own, one it imports by
    /// name, or one that a `*` import brings in.
    fn symbol(&self, file: usize, name: &str) -> Option<usize> {
        if !self.known.contains(name) {
            return None;
        }
        let stars = self.scopes[file].star_files.iter().copied();
        std::iter::once(file)
            .chain(stars)
            .find_map(|f| self.own_symbol(f, name))
    }

    fn own_symbol(&self, file: usize, name: &str) -> Option<usize> {
        if let Some(&n) = self.top.get(&(file, name)) {
            return Some(n);
        }
        let bound = self.scopes[file].names.get(name)?;
        bound.iter().find_map(|&i| match self.bindings[file][i] {
            Binding::Symbol(n) => Some(n),
            _ => None,
        })
    }

    /// The type a method belongs to.
    pub fn owner(&self, node: usize) -> Option<&'a str> {
        self.places[node].1
    }

    /// Nodes that a call or a reference to `name`, written in `from`, leads to.
    pub fn targets(
        &self,
        file: usize,
        from: usize,
        name: &str,
        qualifier: Option<&str>,
    ) -> Vec<usize> {
        let owner = self.places[from].1;
        let found: Vec<usize> = match qualifier {
            None => self.unqualified(file, name, owner).into_iter().collect(),
            Some("self") => self.own_method(file, name, owner).into_iter().collect(),
            Some(RECEIVER_EXPR) => self.receiver(file, name, RECEIVER_EXPR),
            Some(path) if path.ends_with("::") => {
                let path = path.trim_end_matches("::");
                self.rust_call(file, path, name).into_iter().collect()
            }
            Some(q) => self.member(file, q, name),
        };
        let mut all: Vec<usize> = Vec::with_capacity(found.len());
        for n in found {
            let same = self.same_symbol(n).iter();
            let others = same.filter(|&&other| other != n).take(MAX_METHODS);
            // More than a few alternatives say nothing about which one is meant.
            if others.clone().count() < MAX_METHODS {
                all.push(n);
                all.extend(others);
            }
        }
        all.sort_unstable();
        all.dedup();
        // Production code that seems to call a test has met a test of the same name.
        let from_test = self.nodes[from].is_test;
        all.retain(|&n| from_test || !self.nodes[n].is_test);
        all
    }

    /// The definitions that a call to `node` cannot tell from it: a function written once
    /// per platform, the same method in several `impl` of one type.
    fn same_symbol(&self, node: usize) -> &[usize] {
        let (file, owner) = self.places[node];
        let same = match owner {
            Some(owner) => self
                .of_type
                .get(&(file, owner, self.nodes[node].name.as_str())),
            None => self.variants.get(&node),
        };
        same.map_or(&[][..], Vec::as_slice)
    }

    /// `name` in the inline module `module` of a file, when others share its name.
    fn in_module(&self, file: usize, module: &str, name: &str) -> Option<usize> {
        let nested = self.nested.get(&(file, name))?;
        let there = |n: &&usize| label_of(&self.nodes[**n].id) == Some(module);
        nested.iter().take(MAX_CANDIDATES).find(there).copied()
    }

    /// The declaration a bare name stands for in `file`.
    fn unqualified(&self, file: usize, name: &str, owner: Option<&str>) -> Option<usize> {
        if let Some(&n) = self.top.get(&(file, name)) {
            return Some(n);
        }
        if self.scopes[file].names.contains_key(name) {
            return self.own_symbol(file, name);
        }
        // A function declared inside a method carries the name of the class.
        if let Some(n) = owner.and_then(|o| self.method_of(file, o, name)) {
            return Some(n);
        }
        if let Some(n) = self.symbol(file, name) {
            return Some(n);
        }
        let dir = dir_of(&self.files[file].path);
        match self.lang(file) {
            Language::Go => self.go_top.get(&(dir, name)).copied(),
            // Scripts without imports or exports share one scope in a page.
            Language::JavaScript | Language::TypeScript if self.files[file].imports.is_empty() => {
                self.scripts
                    .get(&(dir, name))
                    .copied()
                    .filter(|&n| self.same_family(file, n))
            }
            _ => None,
        }
    }

    fn method_of(&self, file: usize, owner: &str, name: &str) -> Option<usize> {
        let same = self.of_type.get(&(file, owner, name))?;
        same.first().copied()
    }

    /// The method `name` of a type that is known, wherever its methods are written.
    fn method_of_type(&self, node: usize, name: &str) -> Option<usize> {
        if !is_type(self.nodes[node].kind) {
            return None;
        }
        let file = self.places[node].0;
        let owner = self.nodes[node].name.as_str();
        self.method_of(file, owner, name)
            .or_else(|| self.method_elsewhere(file, owner, name))
    }

    /// Go and Rust may keep the methods of a type in other files than the type.
    fn method_elsewhere(&self, file: usize, owner: &str, name: &str) -> Option<usize> {
        let lang = self.lang(file);
        let dir = dir_of(&self.files[file].path);
        let same = self.by_owner.get(&(owner, name))?;
        if same.len() > MAX_CANDIDATES {
            return None;
        }
        let fits = same.iter().copied().filter(|&n| {
            let other = self.places[n].0;
            self.lang(other) == lang
                && match lang {
                    Language::Go => dir_of(&self.files[other].path) == dir,
                    Language::Rust => true,
                    _ => false,
                }
        });
        // In one file they are the same method, written more than once.
        let mut files = fits.map(|n| (self.places[n].0, n));
        let (file, first) = files.next()?;
        files.all(|(other, _)| other == file).then_some(first)
    }

    /// `Type::name()` or `Type.name()`. A method that is not written anywhere is derived,
    /// inherited or a variant of an enum: the call is a use of the type.
    fn member_of_type(&self, node: usize, name: &str) -> Option<usize> {
        self.method_of_type(node, name)
            .or_else(|| is_type(self.nodes[node].kind).then_some(node))
    }

    fn own_method(&self, file: usize, name: &str, owner: Option<&str>) -> Option<usize> {
        if let Some(owner) = owner {
            let own = self
                .method_of(file, owner, name)
                .or_else(|| self.method_elsewhere(file, owner, name));
            if own.is_some() {
                return own;
            }
        }
        // The methods written in a Rust trait have no owner: they are functions here.
        if owner.is_none() {
            if let Some(&n) = self.top.get(&(file, name)) {
                return Some(n);
            }
        }
        // Probably inherited from a class of the same file.
        if is_generic_method_name(name) {
            return None;
        }
        self.methods
            .get(&(file, name))
            .and_then(|m| m.first())
            .copied()
    }

    /// `a::b::name()`, with `path` = `a::b`.
    fn rust_call(&self, file: usize, path: &str, name: &str) -> Option<usize> {
        if let Some((f, rest)) = self.rust_path(file, path, None) {
            let found = match rest.as_slice() {
                [] => self.symbol(f, name),
                [.., owner] if self.in_module(f, owner, name).is_some() => {
                    self.in_module(f, owner, name)
                }
                [before @ .., owner] => match before
                    .last()
                    .and_then(|module| self.in_module(f, module, owner))
                    .or_else(|| self.symbol(f, owner))
                {
                    Some(node) => self.member_of_type(node, name),
                    // An inline module of that file.
                    None => self.top.get(&(f, name)).copied(),
                },
            };
            return found;
        }
        // A type of this file, or one that a glob import brings in.
        if path.contains("::") || self.scopes[file].names.contains_key(path) {
            return None;
        }
        if let Some(node) = self.symbol(file, path) {
            return self.member_of_type(node, name);
        }
        self.method_of(file, path, name)
    }

    /// `q.name()`: a member of a module or of a class, else a method of a variable.
    fn member(&self, file: usize, q: &str, name: &str) -> Vec<usize> {
        if self.lang(file) != Language::Rust {
            let mut known = false;
            for &i in self.scopes[file].names.get(q).into_iter().flatten() {
                let found = match self.bindings[file][i] {
                    Binding::File(f) => self.symbol(f, name),
                    Binding::Package(dir) => self.go_top.get(&(dir, name)).copied(),
                    Binding::Symbol(n) => self.member_of_type(n, name),
                    Binding::External => None,
                    Binding::Unknown(_) => continue,
                };
                if let Some(n) = found {
                    return vec![n];
                }
                known = true;
            }
            if known {
                return Vec::new();
            }
            if let Some(n) = self.symbol(file, q) {
                if let Some(n) = self.member_of_type(n, name) {
                    return vec![n];
                }
            }
        }
        self.receiver(file, name, q)
    }

    /// Variable/field receiver (`store.Get()`, `graph.hotspots()`, `cache.get()`).
    /// Without type inference the receiver's type is unknown. A method is accepted when
    /// its type is imported by the calling file, or when it lives in the same file/Go
    /// package and the receiver is a local-looking variable. A receiver expression
    /// (`foo().bar()`) or a capitalised field (`r.ResponseWriter.WriteHeader()`) only
    /// binds when it reads like the method's type, so it no longer produces false calls
    /// into an unrelated same-file method.
    fn receiver(&self, file: usize, name: &str, q: &str) -> Vec<usize> {
        let methods = self.methods_named(file, name);
        let ql = q.to_ascii_lowercase();
        let names_type = |n: usize| {
            let tl = self.places[n].1.unwrap_or("").to_ascii_lowercase();
            ql.len() >= 3 && !tl.is_empty() && (tl.contains(&ql) || ql.contains(&tl))
        };
        let variable = q != RECEIVER_EXPR && q.starts_with(|c: char| c.is_ascii_lowercase());
        let generic = is_generic_method_name(name) || is_builtin_name(name);

        let mut found: Vec<usize> = methods.nearby.clone();
        found.retain(|&n| names_type(n) || (variable && !generic));
        found.extend(&methods.imported);
        found.sort_unstable();
        found.dedup();
        if found.len() > MAX_METHODS {
            found.clear();
        }
        found
    }

    fn methods_named(&self, file: usize, name: &str) -> Rc<Methods> {
        let mut cache = self.by_name.borrow_mut();
        if cache.0 != file {
            *cache = (file, HashMap::new());
        }
        if let Some(known) = cache.1.get(name) {
            return known.clone();
        }
        let methods = Rc::new(self.find_methods(file, name));
        cache.1.insert(name.to_string(), methods.clone());
        methods
    }

    fn find_methods(&self, file: usize, name: &str) -> Methods {
        let Some(same_name) = self.by_method.get(name) else {
            return Methods::default();
        };
        let reach = &self.reach[file];
        let dir = dir_of(&self.files[file].path);
        let mut nearby: Vec<usize> = Vec::new();
        if self.lang(file) != Language::Go {
            nearby.extend(self.methods.get(&(file, name)).into_iter().flatten());
        } else if same_name.len() <= reach.packages.len() {
            nearby.extend(same_name.iter().filter(|&&n| {
                let other = &self.files[self.places[n].0];
                let place = dir_of(&other.path);
                other.lang == Language::Go
                    && (place == dir || reach.packages.binary_search(&place).is_ok())
            }));
        } else {
            for dir in reach.packages.iter().chain([&dir]) {
                nearby.extend(self.go_methods.get(&(dir, name)).into_iter().flatten());
            }
        }
        if nearby.len() > MAX_CANDIDATES {
            nearby.clear();
        }

        let mut imported: Vec<usize> = Vec::new();
        let star_files = &self.scopes[file].star_files;
        if same_name.len() <= star_files.len() {
            let from_star = |n: &&usize| star_files.contains(&self.places[**n].0);
            imported.extend(same_name.iter().filter(from_star));
        } else {
            for &f in star_files {
                imported.extend(self.methods.get(&(f, name)).into_iter().flatten());
            }
        }
        if reach.types.len() <= same_name.len() {
            for &t in &reach.types {
                imported.extend(self.method_of_type(t, name));
            }
        } else {
            imported.extend(same_name.iter().filter(|&&n| {
                let (f, owner) = self.places[n];
                let named = owner.and_then(|o| self.top.get(&(f, o)));
                named.is_some_and(|t| reach.types.contains(t))
            }));
        }
        imported.retain(|&n| self.same_family(file, n));
        imported.sort_unstable();
        imported.dedup();
        imported.truncate(MAX_METHODS + 1);
        Methods { nearby, imported }
    }

    fn same_family(&self, file: usize, node: usize) -> bool {
        let script = |l| matches!(l, Language::TypeScript | Language::JavaScript);
        let (a, b) = (self.lang(file), self.lang(self.places[node].0));
        a == b || (script(a) && script(b))
    }
}

/// What encloses a declaration, when its identifier says it: `Pay` in `onClick@Pay#2`.
fn label_of(id: &str) -> Option<&str> {
    let (_, label) = id.rsplit_once("::").unwrap_or(("", id)).1.split_once('@')?;
    Some(label.split('#').next().unwrap_or(label))
}

fn is_generic_method_name(name: &str) -> bool {
    matches!(
        name,
        "get"
            | "post"
            | "put"
            | "delete"
            | "patch"
            | "head"
            | "options"
            | "json"
            | "text"
            | "set"
            | "pop"
            | "add"
            | "update"
            | "clear"
            | "copy"
            | "items"
            | "keys"
            | "values"
            | "split"
            | "strip"
            | "replace"
            | "join"
            | "format"
            | "encode"
            | "decode"
            | "read"
            | "write"
            | "open"
            | "close"
            | "exists"
            | "clone"
            | "len"
            | "is_empty"
            | "iter"
            | "map"
            | "filter"
            | "collect"
            | "unwrap"
            | "expect"
            | "push"
            | "insert"
            | "remove"
            | "contains"
    )
}
