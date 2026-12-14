//! What the walk finds, what a file declares, and which declaration a call means.

use super::*;
use std::time::{Duration, Instant};

const CYCLE: &str = "def ping():\n    pong()\n\ndef pong():\n    ping()\n";

/// Paths of the files that a walk of `files` gives to the graph.
fn walked(tag: &str, files: &[(&str, &str)]) -> Vec<String> {
    let dir = temp_tree(tag, files);
    let (ws, _) = engine::extract_workspace(&dir, false);
    let _ = fs::remove_dir_all(&dir);
    ws.files.iter().map(|f| f.path.to_string()).collect()
}

/// Identifiers of the declarations, without the file.
fn ids(g: &KnowledgeGraph) -> Vec<&str> {
    let nodes = g.nodes.iter().filter(|n| !n.id.starts_with("file:"));
    nodes.map(|n| n.id.as_str()).collect()
}

fn verdict(g: &KnowledgeGraph, id: &str) -> &'static str {
    g.blast_radius(find_idx(g, id).unwrap(), 5).risk_verdict
}

/// The best of three runs.
fn timed(run: impl Fn()) -> Duration {
    let once = || {
        let start = Instant::now();
        run();
        start.elapsed()
    };
    (0..3).map(|_| once()).min().unwrap()
}

/// `large` is four times the input of `small`: a linear search inside a loop takes sixteen
/// times as long.
fn assert_linear(small: Duration, large: Duration) {
    assert!(
        large < small * 8 + Duration::from_millis(100),
        "four times the input took {large:?} after {small:?}"
    );
}

/// The same work next to more files or manifests that it does not touch.
fn assert_steady(small: Duration, large: Duration) {
    assert!(
        large < small * 2 + Duration::from_millis(50),
        "a larger repository took {large:?} after {small:?}"
    );
}

// The walk.

#[test]
fn test_a_pattern_with_a_slash_is_tied_to_the_root() {
    let paths = walked(
        "anchored",
        &[
            (".gitignore", "/server\nlib/gen\n/*.py\n/data/\n"),
            ("server/a.py", CYCLE),
            ("cmd/server/a.py", CYCLE),
            ("lib/gen/a.py", CYCLE),
            ("x/lib/gen/a.py", CYCLE),
            ("top.py", CYCLE),
            ("cmd/top.py", CYCLE),
            ("data/a.py", CYCLE),
            ("cmd/data/a.py", CYCLE),
        ],
    );
    assert_eq!(
        paths,
        [
            "cmd/data/a.py",
            "cmd/server/a.py",
            "cmd/top.py",
            "x/lib/gen/a.py"
        ]
    );
}

#[test]
fn test_a_pattern_without_a_slash_holds_at_any_depth_and_can_be_taken_back() {
    let paths = walked(
        "gitignore",
        &[
            (
                ".gitignore",
                "\u{feff}gen\n# comment\n*.js\n!keep.js\nlogs/\n",
            ),
            ("gen/a.py", CYCLE),
            ("x/gen/a.py", CYCLE),
            ("x/a.js", "let a = 1;\n"),
            ("x/keep.js", "let a = 1;\n"),
            ("x/logs/a.py", CYCLE),
            ("y/logs.py", CYCLE),
        ],
    );
    assert_eq!(paths, ["x/keep.js", "y/logs.py"]);
}

#[cfg(unix)]
#[test]
fn test_the_walk_does_not_follow_links() {
    use std::os::unix::fs::symlink;
    let outside = temp_tree("outside", &[("b.py", CYCLE)]);
    let dir = temp_tree("links", &[("a.py", CYCLE), ("sub/c.py", CYCLE)]);
    symlink(outside.join("b.py"), dir.join("b.py")).unwrap();
    symlink(&outside, dir.join("there")).unwrap();
    symlink(&dir, dir.join("sub/again")).unwrap();
    let (ws, stats) = engine::extract_workspace(&dir, false);
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&outside);
    let paths: Vec<&str> = ws.files.iter().map(|f| &*f.path).collect();
    assert_eq!(paths, ["a.py", "sub/c.py"]);
    assert!(stats.skipped.is_empty());
}

#[test]
fn test_a_byte_order_mark_does_not_hide_the_first_line() {
    let dir = temp_tree("bom", &[("a.py", "\u{feff}def first():\n    pass\n")]);
    let (g, _) = build_or_load_graph(&dir, false);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(ids(&g), ["fn:a.py::first"]);
}

#[test]
fn test_a_file_read_in_part_is_counted_and_does_not_count_as_seen() {
    let big = "fn a() {}\n".repeat(200_000);
    let dir = temp_tree("partial", &[("a.rs", &big)]);
    let seen = || {
        let (_, stats) = build_or_load_graph(&dir, false);
        let skipped = stats.skipped.clone();
        (stats.partial, skipped, stats.mostly_unparsed())
    };
    let one = vec![("over-budget".to_string(), 1)];
    assert_eq!(seen(), (1, one.clone(), true));
    fs::write(dir.join("b.py"), CYCLE).unwrap();
    assert_eq!(seen(), (1, one, false), "one of two was read to its end");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_links_over_the_limit_count_their_file_as_read_in_part() {
    let ws = || workspace(&[source("a.py", CYCLE), source("b.py", "x = 1\n")]);
    let whole = KnowledgeGraph::build(ws());
    assert_eq!((whole.truncated_files, whole.partial_files), (0, 0));
    let cut = KnowledgeGraph::build_within(ws(), 1);
    assert_eq!((cut.truncated_files, cut.partial_files), (1, 1));
}

// The cache.

#[test]
fn test_the_cache_serves_only_the_same_content_and_the_same_build() {
    let dir = temp_tree("cache", &[("a.py", "def one():\n    pass\n")]);
    let root = fs::canonicalize(&dir).unwrap();
    let key = crate::scanner::fnv1a_64(root.to_string_lossy().as_bytes());
    let cache = engine::cache_dir().join(format!("{key:016x}.cache"));
    let run = || {
        let (g, stats) = build_or_load_graph(&dir, true);
        let names: Vec<String> = ids(&g).iter().map(|id| id.to_string()).collect();
        (names.join(" "), stats.cache_hits)
    };
    assert_eq!(run(), ("fn:a.py::one".to_string(), 0));
    assert_eq!(run(), ("fn:a.py::one".to_string(), 1));
    // Same path, same length, another content.
    fs::write(dir.join("a.py"), "def two():\n    pass\n").unwrap();
    assert_eq!(run(), ("fn:a.py::two".to_string(), 0));
    // The same cache, written by another build.
    let text = fs::read_to_string(&cache).unwrap();
    let (first, rest) = text.split_once('\n').unwrap();
    let (format, _) = first.split_once('\t').unwrap();
    fs::write(&cache, format!("{format}\tanother-build\n{rest}")).unwrap();
    assert_eq!(run(), ("fn:a.py::two".to_string(), 0));
    assert_eq!(run(), ("fn:a.py::two".to_string(), 1));
    let _ = fs::remove_file(&cache);
    let _ = fs::remove_dir_all(&dir);
}

// Declarations that share a name.

const CLICKS: &str = "import { charge } from './pay';\n\
export function Safe() {\n  const onClick = () => noop();\n  return onClick();\n}\n\
export function Pay() {\n  const onClick = () => charge();\n  return onClick();\n}\n\
function noop() { return 1; }\n";

#[test]
fn test_two_components_keep_their_own_on_click() {
    let g = graph_from(&[
        ("app.ts", CLICKS),
        ("pay.ts", "export function charge() { return 1; }\n"),
        (
            "app.test.ts",
            "import { Safe } from './app';\ntest('x', () => { Safe(); });\n",
        ),
    ]);
    assert!(has_call(&g, "fn:app.ts::Safe", "fn:app.ts::onClick@Safe"));
    assert!(has_call(&g, "fn:app.ts::onClick@Pay", "fn:pay.ts::charge"));
    assert!(!has_call(&g, "fn:app.ts::Safe", "fn:app.ts::onClick@Pay"));
    assert_eq!(verdict(&g, "fn:pay.ts::charge"), "UNCOVERED_HIGH_RISK");
    assert_eq!(verdict(&g, "fn:app.ts::noop"), "COVERED");
}

#[test]
fn test_two_inline_modules_keep_their_own_run() {
    let g = graph_from(&[(
        "src/lib.rs",
        "mod a {\n    pub fn run() { crate::helper(); }\n}\n\
         mod b {\n    pub fn run() { crate::charge(); }\n}\n\
         pub fn charge() {}\npub fn helper() {}\npub fn go() { b::run(); }\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn t() { super::a::run(); }\n}\n",
    )]);
    assert!(has_call(&g, "fn:src/lib.rs::go", "fn:src/lib.rs::run@b"));
    assert!(!has_call(&g, "fn:src/lib.rs::go", "fn:src/lib.rs::run@a"));
    assert_eq!(verdict(&g, "fn:src/lib.rs::helper"), "COVERED");
    assert_eq!(verdict(&g, "fn:src/lib.rs::charge"), "UNCOVERED_HIGH_RISK");
}

#[test]
fn test_two_decorators_keep_their_own_wrapper() {
    let one = |name: &str, calls: &str| {
        format!(
            "def {name}():\n    def decorator(f):\n        def wrapper():\n            {calls}()\n        return wrapper\n    return decorator\n\n"
        )
    };
    let src = one("log", "helper")
        + &one("bill", "pay")
        + "def helper():\n    pass\n\ndef pay():\n    pass\n";
    let g = graph_from(&[("d.py", &src)]);
    let first = "fn:d.py::wrapper@decorator";
    assert!(has_call(&g, first, "fn:d.py::helper"));
    assert!(!has_call(&g, first, "fn:d.py::pay"));
    let second = format!("{first}#2");
    assert!(has_call(&g, &second, "fn:d.py::pay"));
    assert!(!has_call(&g, &second, "fn:d.py::helper"));
}

#[test]
fn test_only_a_name_that_collides_gets_a_longer_id() {
    let file = |before: &str, inside: &str| {
        let src = format!(
            "{before}export function load() {{\n  return 1;\n}}\nexport function page() {{\n  {inside}\n  return load();\n}}\n"
        );
        let g = graph_from(&[("a.ts", &src)]);
        ids(&g).join(" ")
    };
    assert_eq!(file("", ""), "fn:a.ts::load fn:a.ts::page");
    // A line above, or the same name inside a function, leaves what was there alone.
    assert_eq!(file("// new\n\n", ""), "fn:a.ts::load fn:a.ts::page");
    assert_eq!(
        file("", "const load = () => 2;"),
        "fn:a.ts::load fn:a.ts::page fn:a.ts::load@page"
    );

    let shared = |before: &str| {
        let g = graph_from(&[("app.ts", &format!("{before}{CLICKS}"))]);
        ids(&g).join(" ")
    };
    assert!(shared("").contains("onClick@Safe"));
    assert_eq!(shared(""), shared("// new\n\nconst other = 1;\n"));
}

#[test]
fn test_one_symbol_written_twice_is_one_node() {
    let g = graph_from(&[
        (
            "a.ts",
            "export function f(a: string): void;\nexport function f(a: number): void;\nexport function f(a: any) {\n  g();\n}\nfunction g() {}\n",
        ),
        (
            "b.py",
            "class C:\n    @property\n    def x(self):\n        return 1\n\n    @x.setter\n    def x(self, v):\n        pass\n\nif 1:\n    def y():\n        pass\nelse:\n    def y():\n        pass\n",
        ),
    ]);
    assert_eq!(
        ids(&g),
        [
            "fn:a.ts::f",
            "fn:a.ts::g",
            "class:b.py::C",
            "fn:b.py::C::x",
            "fn:b.py::y"
        ]
    );
    assert!(has_call(&g, "fn:a.ts::f", "fn:a.ts::g"));
}

#[test]
fn test_a_call_reaches_every_alternative_of_one_scope() {
    // One per platform: which one is compiled is not in the file.
    let g = graph_from(&[(
        "src/lib.rs",
        "#[cfg(unix)]\nfn open() { a(); }\n#[cfg(windows)]\nfn open() { b(); }\nfn a() {}\nfn b() {}\npub fn go() { open(); }\n",
    )]);
    for id in ["fn:src/lib.rs::open", "fn:src/lib.rs::open#2"] {
        assert!(has_call(&g, "fn:src/lib.rs::go", id), "{id}");
    }
    assert!(has_call(&g, "fn:src/lib.rs::open#2", "fn:src/lib.rs::b"));

    let links = |count: usize| {
        let one = |i| format!("#[cfg(feature = \"x{i}\")]\nfn open() {{}}\n");
        let src: String = (0..count).map(one).collect();
        let g = graph_from(&[("src/lib.rs", &(src + "pub fn go() { open(); }\n"))]);
        let go = find_idx(&g, "fn:src/lib.rs::go").unwrap();
        g.outgoing(go).len()
    };
    // With more of them the name says nothing.
    assert_eq!((links(8), links(9), links(20)), (8, 0, 0));
}

#[test]
fn test_production_never_calls_a_test_of_the_same_name() {
    let g = graph_from(&[(
        "src/lib.rs",
        "pub fn start(w: W) { w.reset(); }\npub struct W;\n\
         #[cfg(test)]\nmod tests {\n    struct Fake;\n    impl Fake {\n        fn reset(&self) {}\n    }\n}\n",
    )]);
    let reset = find_idx(&g, "fn:src/lib.rs::Fake::reset").unwrap();
    assert!(g.nodes[reset].is_test);
    assert!(!has_call(
        &g,
        "fn:src/lib.rs::start",
        "fn:src/lib.rs::Fake::reset"
    ));
    // The same, when both have the name.
    let g = graph_from(&[(
        "src/lib.rs",
        "#[cfg(not(test))]\nfn now() {}\n#[cfg(test)]\nfn now() {}\npub fn start() { now(); }\n",
    )]);
    let called = |id| has_call(&g, "fn:src/lib.rs::start", id);
    assert!(called("fn:src/lib.rs::now") && !called("fn:src/lib.rs::now#2"));
    // A test does.
    let g = graph_from(&[(
        "src/lib.rs",
        "#[cfg(test)]\nmod tests {\n    struct Fake;\n    impl Fake {\n        fn reset(&self) {}\n    }\n    #[test]\n    fn t() { let w = Fake; w.reset(); }\n}\n",
    )]);
    assert!(has_call(
        &g,
        "fn:src/lib.rs::t",
        "fn:src/lib.rs::Fake::reset"
    ));
}

// Heads of declarations over several lines.

#[test]
fn test_function_values_over_several_lines_are_functions() {
    for value in [
        "const f = async (\n  name,\n  age,\n) => {\n  g();\n}\n",
        "const f = async (\n  name: string,\n): Promise<{ id: number }> => {\n  return g();\n}\n",
        "const f = <T extends object,>(\n  name: T,\n): T => {\n  return g();\n}\n",
        "const f: (\n  name: string,\n) => number = (\n  name,\n) => {\n  return g();\n}\n",
        "const f = useCallback(\n  async (name) => {\n    g();\n  }, []);\n",
        "const f =\n  (name: string) =>\n  (age: number) => {\n    return g();\n  };\n",
        "const f = function (\n  name,\n) {\n  return g();\n}\n",
        "let f = React.memo(\n  ({ a, b }: Props) => {\n    g();\n  });\n",
    ] {
        let src = format!("function g() {{}}\nexport {value}");
        let g = graph_from(&[("a.ts", &src)]);
        assert!(has_call(&g, "fn:a.ts::f", "fn:a.ts::g"), "{value}");
        let f = &g.nodes[find_idx(&g, "fn:a.ts::f").unwrap()];
        assert_eq!((f.line, f.end_line), (2, src.lines().count()), "{value}");
    }
    let g = graph_from(&[(
        "a.ts",
        "export const total = compute(\n  1,\n  2,\n);\nexport const cfg = {\n  a: 1,\n};\nconst big = a > b;\n",
    )]);
    assert_eq!(ids(&g), [""; 0]);
}

#[test]
fn test_classes_and_impls_over_several_lines() {
    let g = graph_from(&[
        ("m.py", "class Base:\n    pass\nclass Child(\n    classy.Mixin,\n    Base,\n):\n    pass\n"),
        (
            "src/lib.rs",
            "pub trait Tr { fn go(&self); }\npub struct Long;\nimpl Tr\n    for Long\n{\n    fn go(&self) {}\n}\n",
        ),
    ]);
    assert!(linked(&g, "class:m.py::Child", "class:m.py::Base"));
    assert!(ids(&g).contains(&"fn:src/lib.rs::Long::go"));
}

#[test]
fn test_an_import_of_any_length_is_read_to_its_end() {
    let names = |line: &str| -> String {
        let name = |i: usize| line.replace('#', &i.to_string());
        (0..400).map(name).collect()
    };
    let defs = names("def n#(): return 1\n");
    let list = names("    n#,\n");
    let user = format!("from b import (\n{list})\n\ndef go():\n    n399()\n");
    let g = graph_from(&[("a.py", &user), ("b.py", &defs)]);
    assert!(has_call(&g, "fn:a.py::go", "fn:b.py::n399"));
    // One without an end is cut, and the file says so.
    let endless = format!("from b import (\n{}", "    n,\n".repeat(20_000));
    assert!(source("a.py", &endless).partial);
}

// Scopes and owners.

#[test]
fn test_a_dot_is_the_index_of_the_directory() {
    let g = graph_from(&[
        ("lib/index.ts", "export function load() { return 1; }\n"),
        ("lib.ts", "export function load() { return 3; }\n"),
        ("lib/o.ts", "export function other() { return 2; }\n"),
        (
            "lib/a.ts",
            "import { load } from \".\";\nimport { other } from \"./o\";\nexport function go() { return load() + other(); }\n",
        ),
    ]);
    assert!(has_call(&g, "fn:lib/a.ts::go", "fn:lib/index.ts::load"));
    assert!(linked(&g, "file:lib/a.ts", "fn:lib/index.ts::load"));
    assert!(!linked(&g, "file:lib/a.ts", "file:lib/a.ts"));

    // Without a module, an `export` is about the file itself, not about its directory.
    let g = graph_from(&[
        ("lib/index.ts", "export function inner() { return 1; }\n"),
        (
            "lib/a.ts",
            "function inner() { return 2; }\nexport { inner as outer };\n",
        ),
        (
            "lib/b.ts",
            "import { outer } from './a';\nexport function go() { return outer(); }\n",
        ),
    ]);
    assert!(has_call(&g, "fn:lib/b.ts::go", "fn:lib/a.ts::inner"));
}

#[test]
fn test_go_code_outside_functions_calls_from_the_file() {
    let g = graph_from(&[
        ("store/s.go", "package store\nfunc Open() int { return 1 }\n"),
        (
            "store/root.go",
            "package store\nvar db = Open()\nvar root = &Command{\n\tRunE: func(c int) error {\n\t\treturn run()\n\t},\n}\nfunc run() error { return nil }\n",
        ),
    ]);
    assert!(has_call(&g, "file:store/root.go", "fn:store/s.go::Open"));
    assert!(has_call(&g, "file:store/root.go", "fn:store/root.go::run"));
}

#[test]
fn test_a_nested_class_does_not_end_the_class_around_it() {
    let g = graph_from(&[(
        "m.py",
        "class A:\n    class Meta:\n        x = 1\n    def save(self):\n        return one()\n\nclass B:\n    class Meta:\n        x = 2\n    def save(self):\n        return two()\n\ndef one():\n    pass\n\ndef two():\n    pass\n",
    )]);
    assert!(has_call(&g, "fn:m.py::A::save", "fn:m.py::one"));
    assert!(has_call(&g, "fn:m.py::B::save", "fn:m.py::two"));
    assert!(ids(&g).contains(&"class:m.py::Meta@A"));
    assert!(ids(&g).contains(&"class:m.py::Meta@B"));
}

#[test]
fn test_a_cfg_is_a_test_only_when_it_needs_one() {
    for (predicate, is_test) in [
        ("test", true),
        ("not(test)", false),
        ("not(not(test))", true),
        ("any(test, feature = \"x\")", false),
        ("any(\n    test,\n    feature = \"x\"\n)", false),
        ("any(test, all(test, unix))", true),
        ("all(test, unix)", true),
        ("all(unix, not(test))", false),
        ("not(any(test, unix))", false),
        ("feature = \"test\"", false),
    ] {
        let src = format!("#[cfg({predicate})]\npub mod m {{\n    pub fn charge() {{}}\n}}\n");
        let ext = source("src/lib.rs", &src);
        let charge = ext.nodes.iter().find(|n| n.name == "charge").unwrap();
        assert_eq!(charge.is_test, is_test, "{predicate}");
    }
}

#[test]
fn test_what_a_test_is_by_name_and_by_attribute() {
    for (path, src, is_test) in [
        ("p.ts", "export function testConnection() {}\n", false),
        ("p.go", "package p\nfunc TestConnection() {}\n", false),
        ("p_test.go", "package p\nfunc TestConnection() {}\n", true),
        ("src/p.rs", "pub fn test_connection() {}\n", false),
        ("src/p.rs", "#[test]\nfn connection() {}\n", true),
        (
            "src/p.rs",
            "#[tokio::test]\nasync fn connection() {}\n",
            true,
        ),
        ("p.py", "def test_connection():\n    pass\n", true),
        ("p.py", "def connection():\n    pass\n", false),
    ] {
        let ext = source(path, src);
        let f = ext.nodes.iter().find(|n| n.kind.as_str() == "fn").unwrap();
        assert_eq!(f.is_test, is_test, "{path}: {src}");
    }
}

#[test]
fn test_an_apostrophe_in_a_word_is_not_a_string() {
    let g = graph_from(&[(
        "a.jsx",
        "export function A() {\n  return <p>Don't {show()}</p>;\n}\nfunction show() { return 'x'; }\n",
    )]);
    assert!(has_call(&g, "fn:a.jsx::A", "fn:a.jsx::show"));
}

// Time: none of these may search a list once per line.

#[test]
fn test_braces_are_matched_in_one_pass() {
    let nested = |n: usize| {
        let mut src: String = (0..n).map(|i| format!("fn f{i}() {{\n")).collect();
        src.push_str(&"}\n".repeat(n));
        src
    };
    let (small, large) = (nested(5_000), nested(20_000));
    let ext = source("a.rs", &large);
    let first = ext.nodes.iter().find(|n| n.name == "f0").unwrap();
    assert_eq!((first.line, first.end_line), (1, 40_000));
    assert_linear(
        timed(|| drop(source("a.rs", &small))),
        timed(|| drop(source("a.rs", &large))),
    );
}

#[test]
fn test_the_strings_of_a_line_are_found_without_reading_the_others() {
    let env = |n: usize| -> String {
        let line = |i| format!("    a{i} = os.environ['V{i}']\n");
        "import os\ndef f():\n".to_string() + &(0..n).map(line).collect::<String>()
    };
    let (small, large) = (env(5_000), env(20_000));
    let ext = source("a.py", &large);
    assert!(ext.edges.iter().any(|e| e.to_target.ends_with("V19999")));
    assert_linear(
        timed(|| drop(source("a.py", &small))),
        timed(|| drop(source("a.py", &large))),
    );
}

/// `imports` imports of one file, among `crates` crates or Go modules.
fn many_roots(crates: usize, imports: usize) -> Workspace {
    let import = |i: usize| {
        let k = crates - 1 - i % 10;
        (
            format!("use k{k}::b as b{i};\n"),
            format!("\tx{i} \"ex.com/k{k}/p\"\n"),
        )
    };
    let (rust, go): (Vec<_>, Vec<_>) = (0..imports).map(import).unzip();
    let mut ws = workspace(&[
        source("u/src/lib.rs", &rust.concat()),
        source(
            "u/a.go",
            &format!("package u\nimport (\n{})\n", go.concat()),
        ),
    ]);
    for i in crates - 10..crates {
        ws.files
            .push(source(&format!("c{i}/src/lib.rs"), "pub fn b() {}\n"));
        ws.files
            .push(source(&format!("c{i}/p/a.go"), "package p\n"));
    }
    for i in 0..crates {
        ws.roots.crates.push((format!("c{i}"), format!("k{i}")));
        ws.roots
            .go_modules
            .push((format!("c{i}"), format!("ex.com/k{i}")));
    }
    ws
}

#[test]
fn test_an_import_does_not_read_the_list_of_crates() {
    let (few, many) = (many_roots(10, 8_000), many_roots(2_000, 8_000));
    let g = KnowledgeGraph::build(many.clone());
    assert!(linked(&g, "file:u/src/lib.rs", "fn:c1999/src/lib.rs::b"));
    assert!(linked(&g, "file:u/a.go", "file:c1999/p/a.go"));
    assert_steady(
        timed(|| drop(KnowledgeGraph::build(few.clone()))),
        timed(|| drop(KnowledgeGraph::build(many.clone()))),
    );
}

#[test]
fn test_a_go_import_does_not_read_the_files_of_the_package() {
    let build = |files: usize| {
        let imports: String = (0..8_000)
            .map(|i| format!("\tx{i} \"ex.com/z/p\"\n"))
            .collect();
        let mut ws = workspace(&[source(
            "u/a.go",
            &format!("package u\nimport (\n{imports})\n"),
        )]);
        for i in 0..files {
            ws.files
                .push(source(&format!("p/a{i}_test.go"), "package p\n"));
        }
        ws.roots.go_modules.push((String::new(), "ex.com/z".into()));
        ws
    };
    let (few, many) = (build(10), build(2_000));
    assert_steady(
        timed(|| drop(KnowledgeGraph::build(few.clone()))),
        timed(|| drop(KnowledgeGraph::build(many.clone()))),
    );
}

#[test]
fn test_a_chain_of_exports_does_not_follow_the_other_imports_again() {
    let build = |steps: usize| {
        let others: String = (0..20_000)
            .map(|i| format!("use crate::far::x{i};\n"))
            .collect();
        let mut files = vec![source("src/others.rs", &others), source("src/far.rs", "")];
        for i in 0..steps {
            files.push(source(
                &format!("src/m{i:02}.rs"),
                &format!("pub use crate::m{:02}::b;\n", i + 1),
            ));
        }
        files.push(source(&format!("src/m{steps:02}.rs"), "pub fn b() {}\n"));
        files.push(source(
            "src/user.rs",
            "use crate::m00::b;\npub fn go() { b(); }\n",
        ));
        files.push(source("src/lib.rs", "mod user;\n"));
        workspace(&files)
    };
    let (short, long) = (build(1), build(8));
    let g = KnowledgeGraph::build(long.clone());
    assert!(has_call(&g, "fn:src/user.rs::go", "fn:src/m08.rs::b"));
    assert_steady(
        timed(|| drop(KnowledgeGraph::build(short.clone()))),
        timed(|| drop(KnowledgeGraph::build(long.clone()))),
    );
}
