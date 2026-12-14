use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::model::{printable, Language, ProjectRoots};

/// Hard cap per file (2 MB) to protect memory on 16 GB machines
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Hard cap on total scanned source files per run
const MAX_FILES: usize = 25_000;
/// Hard cap on directory recursion depth
const MAX_DIR_DEPTH: usize = 64;
/// Cap on `.gitignore`, `Cargo.toml` and `go.mod`.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// Patterns used from `.gitignore`: each is compared with every path.
const MAX_IGNORE_PATTERNS: usize = 2_000;
/// Manifests used to resolve imports.
const MAX_MANIFESTS: usize = 2_000;

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub lang: Language,
}

/// Why a file in a supported language is not, or not entirely, in the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Skip {
    TooLarge,
    NotUtf8,
    Unreadable,
    /// Read in part: the rest goes over the budget of a file or of the run.
    OverBudget,
    FileCap,
    /// A directory below the depth cap; its files are not counted one by one.
    TooDeep,
    /// A `Cargo.toml` or `go.mod` over a cap: what is imported through it looks external, so
    /// links and cycles between files can be missing.
    Manifest,
}

impl Skip {
    pub fn as_str(self) -> &'static str {
        match self {
            Skip::TooLarge => "over-2MB",
            Skip::NotUtf8 => "not-utf8",
            Skip::Unreadable => "unreadable",
            Skip::OverBudget => "over-budget",
            Skip::FileCap => "over-file-cap",
            Skip::TooDeep => "dir-too-deep",
            Skip::Manifest => "manifest-unused",
        }
    }
}

/// What a walk found.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<ScannedFile>,
    /// Source files without a parser, per extension.
    pub unparsed: BTreeMap<String, usize>,
    pub skipped: BTreeMap<Skip, usize>,
    pub roots: ProjectRoots,
}

impl Scan {
    pub fn skip(&mut self, why: Skip) {
        *self.skipped.entry(why).or_insert(0) += 1;
    }
}

/// Opens a regular file of at most `cap` bytes. A symbolic link, a device or a pipe is
/// refused: in a repository they can point anywhere and never end.
pub fn open_regular(path: &Path, cap: u64) -> io::Result<io::Take<fs::File>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(refused("it is not a regular file"));
    }
    if meta.len() > cap {
        return Err(refused("it is too large"));
    }
    Ok(fs::File::open(path)?.take(cap))
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn read_regular(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open_regular(path, cap)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Some editors begin a file with a byte order mark: it is not part of the first line.
pub fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Reads a source file, unless it grew over the cap after it was listed.
pub fn read_source(path: &Path) -> Result<String, Skip> {
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| Skip::Unreadable)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Skip::TooLarge);
    }
    String::from_utf8(bytes).map_err(|_| Skip::NotUtf8)
}

/// Source languages l0-graph has no parser for. Their files are counted, not parsed, so
/// every answer can say what it did not see: a Swift app used to get "0 cycles" and a
/// PASS from its one Python helper script. Shell, markup and config are left out on
/// purpose: they are glue, and counting them would call most repositories unanalysed.
const UNPARSED_SOURCE_EXTS: &[&str] = &[
    "swift", "java", "kt", "kts", "scala", "groovy", "c", "h", "cc", "cpp", "cxx", "hpp", "hh",
    "m", "mm", "cs", "fs", "vb", "rb", "php", "dart", "lua", "ex", "exs", "erl", "hrl", "zig",
    "nim", "hs", "ml", "mli", "clj", "cljs", "elm", "vue", "svelte", "r", "jl", "pl", "pm", "cr",
    "v", "sol",
];

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    "vendor",
    "coverage",
    ".idea",
    ".vscode",
    "graphify-out",
];

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn validate_root(root: &Path) -> Result<(), String> {
    if root.is_file() {
        fs::File::open(root)
            .map(|_| ())
            .map_err(|e| format!("cannot read file '{}': {e}", root.display()))
    } else {
        fs::read_dir(root)
            .map(|_| ())
            .map_err(|e| format!("cannot read directory '{}': {e}", root.display()))
    }
}

/// Every source file under `root`: the ones l0-graph parses, the ones it has no parser for
/// (see `UNPARSED_SOURCE_EXTS`), and the ones it leaves out with the reason.
pub fn scan_sources(root: &Path) -> Scan {
    let mut scan = Scan::default();
    if root.is_file() {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        add_file(&mut scan, root.to_path_buf(), printable(&name), &name);
        return scan;
    }
    let ignore_patterns = load_gitignore_patterns(root);
    walk_dir(root, "", 0, &ignore_patterns, &mut scan);
    scan.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    scan.roots.crates.sort();
    scan.roots.go_modules.sort();
    scan
}

/// Files a tool wrote: left out on purpose, so they are not counted as skipped.
fn is_generated_or_minified(name: &str) -> bool {
    [".min.js", ".bundle.js", ".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

fn add_file(scan: &mut Scan, abs_path: PathBuf, rel_path: String, name: &str) {
    if is_generated_or_minified(name) {
        return;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return;
    };
    let Some(lang) = Language::from_extension(ext) else {
        if UNPARSED_SOURCE_EXTS.contains(&ext) {
            *scan.unparsed.entry(ext.to_string()).or_insert(0) += 1;
        }
        return;
    };
    let Ok(meta) = fs::metadata(&abs_path) else {
        scan.skip(Skip::Unreadable);
        return;
    };
    if meta.len() > MAX_FILE_BYTES {
        scan.skip(Skip::TooLarge);
    } else if meta.len() == 0 && name != "__init__.py" {
        // Nothing to parse; an empty `__init__.py` still marks a Python package.
    } else if scan.files.len() >= MAX_FILES {
        scan.skip(Skip::FileCap);
    } else {
        scan.files.push(ScannedFile {
            abs_path,
            rel_path,
            lang,
        });
    }
}

/// One line of the root `.gitignore`.
struct IgnorePattern {
    /// `!pattern` takes back what an earlier line ignores.
    negated: bool,
    /// A `/` before the end ties the pattern to the directory of the `.gitignore`.
    anchored: bool,
    dir_only: bool,
    /// Without the slashes around it.
    text: String,
}

impl IgnorePattern {
    fn parse(line: &str) -> Option<Self> {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (negated, pattern) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let body = pattern.trim_end_matches('/');
        let text = body.trim_start_matches('/');
        (!text.is_empty()).then(|| IgnorePattern {
            negated,
            anchored: body.contains('/'),
            dir_only: body.len() < pattern.len(),
            text: text.to_string(),
        })
    }

    fn matches(&self, rel_path: &str, name: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        if self.anchored && rel_path != name && !self.text.contains('/') {
            return false;
        }
        match self.text.strip_prefix("*.") {
            Some(suffix) => name.strip_suffix(suffix).is_some_and(|n| n.ends_with('.')),
            None if self.anchored => self.text == rel_path,
            None => self.text == name,
        }
    }
}

fn load_gitignore_patterns(root: &Path) -> Vec<IgnorePattern> {
    let Ok(content) = read_regular(&root.join(".gitignore"), MAX_CONFIG_BYTES) else {
        return Vec::new();
    };
    without_bom(&String::from_utf8_lossy(&content))
        .lines()
        .filter_map(IgnorePattern::parse)
        .take(MAX_IGNORE_PATTERNS)
        .collect()
}

/// Reads the names that imports use out of a manifest. `dir` is empty for the root. False when
/// the manifest is over a cap or cannot be read.
fn read_manifest(path: &Path, dir: &str, name: &str, roots: &mut ProjectRoots) -> bool {
    if roots.crates.len() + roots.go_modules.len() >= MAX_MANIFESTS {
        return false;
    }
    let Ok(bytes) = read_regular(path, MAX_CONFIG_BYTES) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = without_bom(&text);
    if name == "go.mod" {
        let module = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("module "))
            .and_then(|m| m.split_whitespace().next())
            .map(|m| m.trim_matches('"'));
        if let Some(module) = module {
            roots.go_modules.push((dir.to_string(), printable(module)));
        }
        return true;
    }
    let mut section = "";
    let (mut package, mut lib) = (None, None);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line;
        } else if let Some((key, value)) = line.split_once('=') {
            if key.trim() == "name" {
                let value = value.trim().split('"').nth(1).map(|v| v.replace('-', "_"));
                match section {
                    "[package]" => package = value,
                    "[lib]" => lib = value,
                    _ => {}
                }
            }
        }
    }
    if let Some(name) = lib.or(package) {
        roots.crates.push((dir.to_string(), printable(&name)));
    }
    true
}

/// The last pattern that matches decides, as in git.
fn is_ignored(rel_path: &str, name: &str, is_dir: bool, patterns: &[IgnorePattern]) -> bool {
    patterns
        .iter()
        .rev()
        .find(|p| IgnorePattern::matches(p, rel_path, name, is_dir))
        .is_some_and(|p| !p.negated)
}

fn walk_dir(
    dir: &Path,
    rel_dir: &str,
    depth: usize,
    ignore_patterns: &[IgnorePattern],
    scan: &mut Scan,
) {
    if depth > MAX_DIR_DEPTH {
        scan.skip(Skip::TooDeep);
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        scan.skip(Skip::Unreadable);
        return;
    };

    let mut sorted_entries: Vec<_> = entries.filter_map(Result::ok).collect();
    sorted_entries.sort_by_key(|e| e.file_name());

    for entry in sorted_entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Never follow symlinks to avoid loops
        if file_type.is_symlink() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let rel_path = if rel_dir.is_empty() {
            printable(&name)
        } else {
            format!("{rel_dir}/{}", printable(&name))
        };
        if is_ignored(&rel_path, &name, file_type.is_dir(), ignore_patterns) {
            continue;
        }

        if file_type.is_dir() {
            if !IGNORED_DIRS.contains(&name.as_str()) {
                walk_dir(&path, &rel_path, depth + 1, ignore_patterns, scan);
            }
        } else if file_type.is_file() {
            if name == "Cargo.toml" || name == "go.mod" {
                if !read_manifest(&path, rel_dir, &name, &mut scan.roots) {
                    scan.skip(Skip::Manifest);
                }
            } else {
                add_file(scan, path, rel_path, &name);
            }
        }
    }
}
