//! From the module path an import is written with to the file it names.
//!
//! Everything that does not lead to a file of the repository is external. An import is
//! never matched on its last word alone: `import logging` next to `app/logging.py` is the
//! standard library, and a false link there is a false cycle.

use std::collections::HashMap;

use crate::model::{Language, ProjectRoots};

/// Files that end with the same path. An import that fits more of them says nothing.
const MAX_SUFFIX_CANDIDATES: usize = 64;
const MAX_SEGMENTS: usize = 64;

/// The module of an `export` without `from`: the file that contains it.
pub const THIS_FILE: &str = "";

const JS_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];

/// Top-level modules of the Python standard library (3.8 to 3.15). `test` is left out: it
/// is a common name for a local package.
const PYTHON_STDLIB: &[&str] = &[
    "__future__",
    "_thread",
    "abc",
    "aifc",
    "annotationlib",
    "argparse",
    "array",
    "ast",
    "asynchat",
    "asyncio",
    "asyncore",
    "atexit",
    "audioop",
    "base64",
    "bdb",
    "binascii",
    "binhex",
    "bisect",
    "builtins",
    "bz2",
    "cProfile",
    "calendar",
    "cgi",
    "cgitb",
    "chunk",
    "cmath",
    "cmd",
    "code",
    "codecs",
    "codeop",
    "collections",
    "colorsys",
    "compileall",
    "compression",
    "concurrent",
    "configparser",
    "contextlib",
    "contextvars",
    "copy",
    "copyreg",
    "crypt",
    "csv",
    "ctypes",
    "curses",
    "dataclasses",
    "datetime",
    "dbm",
    "decimal",
    "difflib",
    "dis",
    "distutils",
    "doctest",
    "dummy_threading",
    "email",
    "encodings",
    "ensurepip",
    "enum",
    "errno",
    "faulthandler",
    "fcntl",
    "filecmp",
    "fileinput",
    "fnmatch",
    "formatter",
    "fractions",
    "ftplib",
    "functools",
    "gc",
    "genericpath",
    "getopt",
    "getpass",
    "gettext",
    "glob",
    "graphlib",
    "grp",
    "gzip",
    "hashlib",
    "heapq",
    "hmac",
    "html",
    "http",
    "imaplib",
    "imghdr",
    "imp",
    "importlib",
    "inspect",
    "io",
    "ipaddress",
    "itertools",
    "json",
    "keyword",
    "lib2to3",
    "linecache",
    "locale",
    "logging",
    "lzma",
    "macpath",
    "mailbox",
    "mailcap",
    "marshal",
    "math",
    "mimetypes",
    "mmap",
    "modulefinder",
    "msilib",
    "msvcrt",
    "multiprocessing",
    "netrc",
    "nis",
    "nntplib",
    "nt",
    "ntpath",
    "nturl2path",
    "numbers",
    "opcode",
    "operator",
    "optparse",
    "os",
    "ossaudiodev",
    "parser",
    "pathlib",
    "pdb",
    "pickle",
    "pickletools",
    "pipes",
    "pkgutil",
    "platform",
    "plistlib",
    "poplib",
    "posix",
    "posixpath",
    "pprint",
    "profile",
    "profiling",
    "pstats",
    "pty",
    "pwd",
    "py_compile",
    "pyclbr",
    "pydoc",
    "pydoc_data",
    "pyexpat",
    "queue",
    "quopri",
    "random",
    "re",
    "readline",
    "reprlib",
    "resource",
    "rlcompleter",
    "runpy",
    "sched",
    "secrets",
    "select",
    "selectors",
    "shelve",
    "shlex",
    "shutil",
    "signal",
    "site",
    "smtpd",
    "smtplib",
    "sndhdr",
    "socket",
    "socketserver",
    "spwd",
    "sqlite3",
    "sre_compile",
    "sre_constants",
    "sre_parse",
    "ssl",
    "stat",
    "statistics",
    "string",
    "stringprep",
    "struct",
    "subprocess",
    "sunau",
    "symbol",
    "symtable",
    "sys",
    "sysconfig",
    "syslog",
    "tabnanny",
    "tarfile",
    "telnetlib",
    "tempfile",
    "termios",
    "textwrap",
    "threading",
    "time",
    "timeit",
    "tkinter",
    "token",
    "tokenize",
    "tomllib",
    "trace",
    "traceback",
    "tracemalloc",
    "tty",
    "turtle",
    "types",
    "typing",
    "unicodedata",
    "unittest",
    "urllib",
    "uu",
    "uuid",
    "venv",
    "warnings",
    "wave",
    "weakref",
    "webbrowser",
    "winreg",
    "winsound",
    "wsgiref",
    "xdrlib",
    "xml",
    "xmlrpc",
    "zipapp",
    "zipfile",
    "zipimport",
    "zlib",
    "zoneinfo",
];

/// What a module path leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Module<'a> {
    /// A file, and the path elements after it: a type or an inline module (Rust).
    File(usize, Vec<String>),
    /// A Go package, by directory.
    Package(&'a str),
}

pub struct ModuleIndex<'a> {
    paths: &'a [(&'a str, Language)],
    /// Directory of each crate and of each Go module, by name.
    crates: HashMap<&'a str, &'a str>,
    go_modules: HashMap<&'a str, &'a str>,
    /// Directory of the crate that each Rust file belongs to.
    crate_dirs: Vec<&'a str>,
    by_path: HashMap<&'a str, usize>,
    /// Python files and scripts by every end of the path they are imported with:
    /// `a/b/c.py` is under `a/b/c`, `b/c` and `c`, `a/index.ts` under `a`.
    by_suffix: HashMap<&'a str, Vec<usize>>,
    /// The file that stands for each Go package, by directory.
    go_packages: HashMap<&'a str, usize>,
}

pub fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

pub fn file_stem(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.split('.').next().unwrap_or(name)
}

/// The path a Python file or a script is imported with.
fn module_path(path: &str) -> &str {
    match file_stem(path) {
        "__init__" | "index" => dir_of(path),
        _ => path.rsplit_once('.').map_or(path, |(path, _)| path),
    }
}

fn join(dir: &str, name: &str) -> String {
    match (dir.is_empty(), name.is_empty()) {
        (true, _) => name.to_string(),
        (_, true) => dir.to_string(),
        _ => format!("{dir}/{name}"),
    }
}

/// The directory itself, then each one above it, up to the root (`""`).
fn ancestors(dir: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(dir), |d| (!d.is_empty()).then(|| dir_of(d))).take(MAX_SEGMENTS + 1)
}

/// `rest` when `path` is `dir` or lies below it.
fn below<'p>(path: &'p str, dir: &str, separator: char) -> Option<&'p str> {
    if dir.is_empty() {
        return Some(path);
    }
    let rest = path.strip_prefix(dir)?;
    if rest.is_empty() {
        Some(rest)
    } else {
        rest.strip_prefix(separator)
    }
}

impl<'a> ModuleIndex<'a> {
    pub fn new(paths: &'a [(&'a str, Language)], roots: &'a ProjectRoots) -> Self {
        let mut by_path = HashMap::new();
        let mut by_suffix: HashMap<&str, Vec<usize>> = HashMap::new();
        let mut go_packages: HashMap<&str, usize> = HashMap::new();
        for (i, &(path, lang)) in paths.iter().enumerate() {
            by_path.entry(path).or_insert(i);
            match lang {
                Language::Go => {
                    // The file named after the package, else the first that is not a test.
                    let rank = |i: usize| {
                        let path = paths[i].0;
                        let named = file_stem(path) == file_stem(dir_of(path));
                        (!named, path.ends_with("_test.go"))
                    };
                    let known = go_packages.entry(dir_of(path)).or_insert(i);
                    if rank(i) < rank(*known) {
                        *known = i;
                    }
                }
                Language::Python | Language::TypeScript | Language::JavaScript => {
                    let mut suffix = module_path(path);
                    for _ in 0..MAX_SEGMENTS {
                        let same = by_suffix.entry(suffix).or_default();
                        if same.len() <= MAX_SUFFIX_CANDIDATES {
                            same.push(i);
                        }
                        let Some((_, shorter)) = suffix.split_once('/') else {
                            break;
                        };
                        suffix = shorter;
                    }
                }
                Language::Rust | Language::Sql => {}
            }
        }
        let mut crates = HashMap::new();
        for (dir, name) in &roots.crates {
            crates.entry(name.as_str()).or_insert(dir.as_str());
        }
        let mut go_modules = HashMap::new();
        for (dir, name) in &roots.go_modules {
            go_modules.entry(name.as_str()).or_insert(dir.as_str());
        }
        let mut index = ModuleIndex {
            paths,
            crates,
            go_modules,
            crate_dirs: Vec::new(),
            by_path,
            by_suffix,
            go_packages,
        };
        index.crate_dirs = paths
            .iter()
            .map(|&(path, lang)| match lang {
                Language::Rust => index.crate_dir(path),
                _ => "",
            })
            .collect();
        index
    }

    fn at(&self, path: &str) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    /// The module that `spec`, written in file `from`, names; `None` when it is external.
    pub fn resolve(&self, from: usize, spec: &str) -> Option<Module<'a>> {
        let file = |f: usize| Module::File(f, Vec::new());
        if spec == THIS_FILE && self.is_script(from) {
            return Some(file(from));
        }
        match self.paths[from].1 {
            Language::Python => self.python(from, spec).map(file),
            Language::TypeScript | Language::JavaScript => self.script(from, spec).map(file),
            Language::Go => self.go(spec),
            Language::Rust => self.rust(from, spec),
            Language::Sql => None,
        }
    }

    fn is_script(&self, file: usize) -> bool {
        matches!(
            self.paths[file].1,
            Language::TypeScript | Language::JavaScript
        )
    }

    fn python(&self, from: usize, spec: &str) -> Option<usize> {
        let dir = dir_of(self.paths[from].0);
        let in_dir = |dir: &str, path: &str| {
            let base = join(dir, path);
            self.at(&format!("{base}.py"))
                .or_else(|| self.at(&join(&base, "__init__.py")))
        };
        let dots = spec.len() - spec.trim_start_matches('.').len();
        let path = spec[dots..].replace('.', "/");
        if dots > 0 {
            let base = ancestors(dir).nth(dots - 1)?;
            return if path.is_empty() {
                self.at(&join(base, "__init__.py"))
            } else {
                in_dir(base, &path)
            };
        }
        let first = path.split('/').next().unwrap_or("");
        if first.is_empty() || PYTHON_STDLIB.binary_search(&first).is_ok() {
            return None;
        }
        // A directory of the import path is never inside a package, except the root of
        // the repository, where the tool may have been started in one.
        let importable = |dir: &str| dir.is_empty() || self.at(&join(dir, "__init__.py")).is_none();
        for base in ancestors(dir).filter(|d| importable(d)) {
            if let Some(found) = in_dir(base, &path) {
                return Some(found);
            }
        }
        // `src/app/x.py` imported as `app.x` from `tests/`: accepted when only one fits.
        let mut fits = self
            .ending_with(&path)
            .filter(|(file, base)| self.paths[*file].1 == Language::Python && importable(base));
        match (fits.next(), fits.next()) {
            (Some((file, _)), None) => Some(file),
            _ => None,
        }
    }

    /// Files importable as `path` from some directory, with that directory.
    fn ending_with<'s>(&'s self, path: &'s str) -> impl Iterator<Item = (usize, &'a str)> + 's {
        let same = self
            .by_suffix
            .get(path)
            .filter(|c| c.len() <= MAX_SUFFIX_CANDIDATES)
            .map_or(&[][..], Vec::as_slice);
        same.iter().filter_map(move |&file| {
            let base = module_path(self.paths[file].0).strip_suffix(path)?;
            Some((file, base.strip_suffix('/').unwrap_or(base)))
        })
    }

    fn script(&self, from: usize, spec: &str) -> Option<usize> {
        let dir = dir_of(self.paths[from].0);
        if let Some(rest) = spec.strip_prefix("@/").or_else(|| spec.strip_prefix("~/")) {
            // The alias is set in a configuration file: take the nearest file that fits.
            let path = JS_EXTENSIONS
                .iter()
                .find_map(|e| rest.strip_suffix(e).and_then(|r| r.strip_suffix('.')))
                .unwrap_or(rest);
            return self
                .ending_with(path)
                .filter(|(file, _)| self.is_script(*file))
                .max_by_key(|(file, base)| {
                    let shared = ancestors(base).find(|a| below(dir, a, '/').is_some());
                    (shared.map_or(0, str::len), std::cmp::Reverse(*file))
                })
                .map(|(file, _)| file);
        }
        if !(spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == "..") {
            return None;
        }
        let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
        for part in spec.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                name => parts.push(name),
            }
        }
        let base = parts.join("/");
        // TypeScript writes the extension of the compiled file: `./x.js` is `x.ts`.
        let source = [
            (".js", ".ts"),
            (".js", ".tsx"),
            (".jsx", ".tsx"),
            (".mjs", ".mts"),
            (".cjs", ".cts"),
        ]
        .iter()
        .find_map(|(js, ts)| self.at(&format!("{}{ts}", base.strip_suffix(js)?)));
        let directory = spec.ends_with('/') || matches!(spec.rsplit('/').next(), Some("." | ".."));
        let exact = self.at(&base).filter(|&f| self.is_script(f));
        let with = |prefix: String| {
            JS_EXTENSIONS
                .iter()
                .find_map(|e| self.at(&format!("{prefix}.{e}")))
        };
        exact
            .or(source)
            .or_else(|| with(base.clone()).filter(|_| !directory))
            .or_else(|| with(join(&base, "index")))
    }

    fn go(&self, spec: &str) -> Option<Module<'a>> {
        // The module with the longest path that contains the package.
        let (root, module) = ancestors(spec)
            .filter(|m| !m.is_empty())
            .find_map(|m| self.go_modules.get(m).map(|dir| (*dir, m)))?;
        let dir = join(root, below(spec, module, '/')?);
        let (&key, _) = self.go_packages.get_key_value(dir.as_str())?;
        Some(Module::Package(key))
    }

    /// The file that stands for a Go package when it is the package that is imported.
    pub fn package_file(&self, dir: &str) -> Option<usize> {
        let file = self.go_packages.get(dir).copied()?;
        (!self.paths[file].0.ends_with("_test.go")).then_some(file)
    }

    /// Directory of the crate a file belongs to, where `lib.rs` or `main.rs` is.
    fn crate_dir(&self, path: &'a str) -> &'a str {
        let dir = dir_of(path);
        if self.is_crate_root(path) {
            return dir;
        }
        ancestors(dir)
            .find(|d| {
                ["lib.rs", "main.rs"]
                    .iter()
                    .any(|f| self.at(&join(d, f)).is_some())
            })
            // `tests/common/mod.rs`, `src/bin/tool/args.rs`.
            .or_else(|| {
                ancestors(dir).find(|d| {
                    matches!(
                        file_stem(d),
                        "tests" | "examples" | "benches" | "bin" | "src"
                    )
                })
            })
            .unwrap_or("")
    }

    fn is_crate_root(&self, path: &str) -> bool {
        let dir = dir_of(path);
        matches!(file_stem(path), "lib" | "main" | "build")
            || (matches!(file_stem(dir), "tests" | "examples" | "benches" | "bin")
                && self.at(&join(dir, "mod.rs")).is_none()
                && self.at(&format!("{dir}.rs")).is_none())
    }

    /// Directory where the child modules of a file live.
    fn rust_children(&self, file: usize) -> String {
        let path = self.paths[file].0;
        let dir = dir_of(path);
        if self.is_crate_root(path) || file_stem(path) == "mod" {
            dir.to_string()
        } else {
            join(dir, file_stem(path))
        }
    }

    fn rust(&self, from: usize, spec: &str) -> Option<Module<'a>> {
        let mut segs = spec
            .split("::")
            .filter(|s| !s.is_empty())
            .take(MAX_SEGMENTS)
            .peekable();
        let crate_dir = self.crate_dirs[from];
        let root_file = |dir: &str, prefer: usize| {
            let own = self.paths[prefer].0;
            if dir_of(own) == dir && self.is_crate_root(own) {
                return Some(prefer);
            }
            self.at(&join(dir, "lib.rs"))
                .or_else(|| self.at(&join(dir, "main.rs")))
        };
        // The file of the module whose children live in `dir`.
        let file_of = |dir: &str| {
            if dir == crate_dir {
                root_file(dir, from)
            } else {
                self.at(&format!("{dir}.rs"))
                    .or_else(|| self.at(&join(dir, "mod.rs")))
            }
        };
        let (mut dir, mut file) = match segs.peek().copied()? {
            "crate" => {
                segs.next();
                (crate_dir.to_string(), root_file(crate_dir, from))
            }
            "self" => {
                segs.next();
                (self.rust_children(from), Some(from))
            }
            "super" => {
                let mut dir = self.rust_children(from);
                while segs.peek() == Some(&"super") {
                    segs.next();
                    if dir == crate_dir {
                        return None;
                    }
                    dir = dir_of(&dir).to_string();
                }
                let file = file_of(&dir);
                (dir, file)
            }
            "std" | "core" | "alloc" | "proc_macro" | "test" => return None,
            name => {
                let own = self.rust_children(from);
                if self.rust_child(&own, name).is_some() {
                    (own, Some(from))
                } else {
                    let dir = self.crates.get(name)?;
                    segs.next();
                    let src = join(dir, "src");
                    let file = self.at(&join(&src, "lib.rs"));
                    (src, file)
                }
            }
        };
        let mut rest = Vec::new();
        for seg in segs {
            match self.rust_child(&dir, seg).filter(|_| rest.is_empty()) {
                Some(child) => {
                    file = Some(child);
                    dir = join(&dir, seg);
                }
                None => rest.push(seg.to_string()),
            }
        }
        file.map(|f| Module::File(f, rest))
    }

    fn rust_child(&self, dir: &str, name: &str) -> Option<usize> {
        let base = join(dir, name);
        self.at(&format!("{base}.rs"))
            .or_else(|| self.at(&join(&base, "mod.rs")))
    }
}
