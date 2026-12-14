//! Command line contract, checked on the built binary: a mistyped option must never turn
//! the gate into a pass, so it exits 2 before anything is scanned, and an answer says what
//! it did not see.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A workspace whose only file is a call cycle, so `check` fails on it, plus its own cache.
struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("l0-graph-cli-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("repo")).unwrap();
        fs::write(
            dir.join("repo/a.rs"),
            "pub fn ping() {\n    pong();\n}\npub fn pong() {\n    ping();\n}\n",
        )
        .unwrap();
        Workspace(dir)
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    fn cache(&self) -> PathBuf {
        self.0.join("cache")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_l0-graph"));
        command
            .args(args)
            .current_dir(self.repo())
            .env("XDG_CACHE_HOME", self.cache());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Replaces the files of the repository.
    fn fill(&self, files: &[(&str, &[u8])]) {
        fs::remove_dir_all(self.repo()).unwrap();
        fs::create_dir_all(self.repo()).unwrap();
        for (name, content) in files {
            fs::write(self.repo().join(name), content).unwrap();
        }
    }

    /// Exit 2, the offending text and the hint on stderr, nothing on stdout, no scan.
    fn assert_rejected(&self, args: &[&str], named: &str) {
        let out = self.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.contains(named), "{args:?}: {stderr}");
        assert!(stderr.contains("l0-graph --help"), "{args:?}: {stderr}");
        assert!(out.stdout.is_empty(), "{args:?} printed an answer");
        assert!(!self.cache().exists(), "{args:?} scanned the workspace");
    }

    fn assert_code(&self, args: &[&str], code: i32) -> String {
        let out = self.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(code), "{args:?}: {stderr}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const COMMANDS: &[&[&str]] = &[
    &["report"],
    &["scan"],
    &["symbol", "ping"],
    &["blast", "ping"],
    &["path", "ping", "pong"],
    &["hotspots"],
    &["cycles"],
    &["communities"],
    &["dead"],
    &["check"],
    &["save-baseline"],
    &["diff"],
    &["mcp"],
];

#[test]
fn unknown_options_exit_2_without_a_scan() {
    let ws = Workspace::new("unknown");
    ws.assert_rejected(&["--definitely-not-a-flag"], "'--definitely-not-a-flag'");
    ws.assert_rejected(&[".", "-x"], "'-x'");
    for cmd in COMMANDS {
        let mut args = cmd.to_vec();
        args.extend([".", "--definitely-not-a-flag"]);
        ws.assert_rejected(&args, "'--definitely-not-a-flag'");
    }
    // The value of a mistyped option must not be taken for the subcommand.
    ws.assert_rejected(&["--max-cycels", "5", "check", "."], "'--max-cycels'");
    ws.assert_rejected(&["check", ".", "--strict=true"], "'--strict=true'");
    assert!(!ws.repo().join(".l0-graph.baseline").exists());
}

#[test]
fn options_of_another_subcommand_exit_2_without_a_scan() {
    let ws = Workspace::new("misplaced");
    // `check` was forgotten: this used to print a report and exit 0.
    ws.assert_rejected(&[".", "--strict"], "'--strict'");
    ws.assert_rejected(&["report", ".", "--max-cycles", "0"], "'--max-cycles'");
    ws.assert_rejected(&["check", ".", "--json"], "'--json'");
    ws.assert_rejected(&["mcp", ".", "--no-cache"], "'--no-cache'");
}

#[test]
fn missing_or_invalid_values_exit_2_without_a_scan() {
    let ws = Workspace::new("values");
    for (cmd, flag) in [
        ("report", "--top"),
        ("check", "--max-cycles"),
        ("check", "--min-in"),
    ] {
        ws.assert_rejected(&[cmd, ".", flag], flag);
        ws.assert_rejected(&[cmd, ".", flag, "abc"], "'abc'");
        ws.assert_rejected(&[cmd, ".", flag, "-1"], "'-1'");
        ws.assert_rejected(&[cmd, ".", &format!("{flag}=")], flag);
        ws.assert_rejected(&[cmd, ".", &format!("{flag}=1.5")], "'1.5'");
    }
    ws.assert_rejected(&["blast", "ping", ".", "--depth", "x"], "'x'");
    // The missing value used to swallow `--strict`.
    ws.assert_rejected(&["check", ".", "--max-cycles", "--strict"], "--max-cycles");
}

#[test]
fn documented_options_keep_their_meaning() {
    let ws = Workspace::new("documented");
    let json = ws.assert_code(&["--json", "."], 0);
    assert!(json.starts_with('{'), "{json}");
    assert!(ws.cache().exists(), "a scan fills the cache");
    ws.assert_code(&["report", ".", "--top", "3", "--no-cache"], 0);
    ws.assert_code(&["scan", "--top=3", "--json", "."], 0);
    ws.assert_code(&["symbol", "ping", "."], 0);
    ws.assert_code(&["blast", "ping", ".", "--depth", "4"], 0);
    ws.assert_code(&["path", "ping", "pong", "."], 0);
    ws.assert_code(&["hotspots", ".", "--top", "3"], 0);
    ws.assert_code(&["communities", ".", "--top", "3"], 0);
    ws.assert_code(&["cycles", "."], 0);
    ws.assert_code(&["dead", ".", "--no-cache"], 0);
    ws.assert_code(&["check", ".", "--strict", "--quiet"], 1);
    ws.assert_code(&["check", ".", "-q", "--max-cycles", "0"], 1);
    ws.assert_code(&["check", "--max-cycles", "9", "--min-in=9", "."], 0);
    ws.assert_code(&["save-baseline", "."], 0);
    ws.assert_code(&["diff", "."], 0);
    ws.assert_code(&["mcp", "."], 0);
    ws.assert_code(&["check", "--help"], 0);
    let version = ws.assert_code(&["--version"], 0);
    assert!(version.starts_with("l0-graph "), "{version}");
}

#[test]
fn arguments_after_a_double_dash_are_positional() {
    let ws = Workspace::new("dashes");
    let odd = ws.repo().join("--strict");
    fs::create_dir(&odd).unwrap();
    fs::copy(ws.repo().join("a.rs"), Path::new(&odd).join("b.rs")).unwrap();

    ws.assert_code(&["check", "--max-cycles", "9", "--", "."], 0);
    let json = ws.assert_code(&["report", "--json", "--", "--strict"], 0);
    assert!(json.contains("b.rs") && !json.contains("a.rs"), "{json}");
}

#[test]
fn an_argument_the_run_would_drop_is_rejected() {
    let ws = Workspace::new("extra-argument");
    for args in [
        &["check", ".", "tests"][..],
        &["report", ".", "tests"],
        &[".", "tests"],
        &["symbol", "ping", ".", "tests"],
        &["blast", "ping", ".", "tests"],
        &["path", "ping", "pong", ".", "tests"],
        &["save-baseline", ".", "tests"],
        &["diff", ".", "tests"],
        &["mcp", ".", "tests"],
        &["check", "--", ".", "tests"],
    ] {
        ws.assert_rejected(args, "unexpected argument 'tests'");
    }
    for args in [
        &["symbol", "ping", "."][..],
        &["blast", "ping", "."],
        &["path", "ping", "pong", "."],
        &["report", "."],
    ] {
        assert_eq!(ws.run(args).status.code(), Some(0), "{args:?}");
    }
}

const OK_PY: &[u8] = b"def ok():\n    return 1\n";
const LATIN1_PY: &[u8] = b"# caf\xe9\ndef ping():\n    pong()\n\ndef pong():\n    ping()\n";

#[test]
fn a_target_that_does_not_exist_exits_1() {
    let ws = Workspace::new("not-found");
    for args in [
        &["blast", "nothere", "."][..],
        &["path", "ping", "nothere", "."],
        &["path", "nothere", "ping", "."],
        &["symbol", "nothere", "."],
    ] {
        let out = ws.assert_code(args, 1);
        assert!(out.contains("nothere"), "{args:?}: {out}");
    }
    ws.assert_code(&["blast", "ping", "./no-such-dir"], 1);
    ws.assert_code(&["diff", "./no-such-dir"], 1);
}

#[test]
fn every_answer_says_which_files_it_skipped() {
    let ws = Workspace::new("skipped");
    let big = [OK_PY, &b"# xxxxxxxxxxxxxx\n".repeat(130_000)].concat();
    ws.fill(&[
        ("a.py", OK_PY),
        ("b.py", OK_PY),
        ("latin1.py", LATIN1_PY),
        ("big.py", &big),
    ]);
    let counts = "over-2MB:1 not-utf8:1";
    for args in [
        &["report", "."][..],
        &["cycles", "."],
        &["dead", "."],
        &["hotspots", "."],
        &["communities", "."],
        &["blast", "ok", "."],
        &["save-baseline", "."],
        &["diff", "."],
    ] {
        let out = ws.assert_code(args, 0);
        assert!(out.contains("SKIPPED         |"), "{args:?}: {out}");
        assert!(out.contains(counts), "{args:?}: {out}");
    }
    let gate = ws.assert_code(&["check", "."], 0);
    assert!(gate.contains(&format!(
        "? SKIPPED: 2 source files ({counts}) against 2 read in full"
    )));
    let json = ws.assert_code(&["--json", "."], 0);
    assert!(json.contains("\"skipped\":{\"over-2MB\":1,\"not-utf8\":1}"));
    // A file given as the root has the same cap.
    let one = ws.assert_code(&["check", "big.py"], 3);
    assert!(one.contains("INCONCLUSIVE"), "{one}");
}

#[test]
fn a_graph_that_saw_nothing_or_the_smaller_part_is_inconclusive() {
    let ws = Workspace::new("inconclusive");
    ws.fill(&[]);
    for args in [&["check", "."][..], &["check", ".", "--quiet"]] {
        let out = ws.assert_code(args, 3);
        assert!(out.contains("NOTHING PARSED"), "{out}");
    }
    ws.fill(&[("a.py", OK_PY), ("b.py", LATIN1_PY), ("c.py", LATIN1_PY)]);
    ws.assert_code(&["check", "."], 3);
    ws.fill(&[
        ("a.py", OK_PY),
        ("a.swift", b"func a() {}\n"),
        ("b.swift", b"func b() {}\n"),
    ]);
    let saved = ws.assert_code(&["save-baseline", "."], 0);
    assert!(saved.contains("NOT PARSED      | swift:2"), "{saved}");
    let diff = ws.assert_code(&["diff", "."], 3);
    assert!(diff.contains("gate:INCONCLUSIVE"), "{diff}");
    assert!(diff.contains("NOT PARSED      | swift:2"), "{diff}");
}

#[test]
fn a_file_read_in_part_is_not_a_file_seen() {
    let ws = Workspace::new("in-part");
    let big = b"fn a() {}\n".repeat(200_000);
    ws.fill(&[("a.rs", &big)]);
    for args in [&["check", "."][..], &["check", ".", "--quiet"]] {
        let out = ws.assert_code(args, 3);
        assert!(
            out.contains("? SKIPPED: 1 source files (over-budget:1) against 0 read in full"),
            "{out}"
        );
    }
    ws.fill(&[("a.rs", &big), ("b.py", OK_PY), ("c.py", OK_PY)]);
    let out = ws.assert_code(&["check", ".", "--min-in", "9999999"], 0);
    assert!(out.contains("against 2 read in full"), "{out}");
}

#[test]
fn a_quiet_pass_still_says_what_is_missing() {
    let ws = Workspace::new("quiet");
    ws.fill(&[("a.py", OK_PY), ("b.py", OK_PY)]);
    assert_eq!(ws.assert_code(&["check", ".", "--quiet"], 0), "");
    ws.fill(&[("a.py", OK_PY), ("b.py", OK_PY), ("c.py", LATIN1_PY)]);
    let out = ws.assert_code(&["check", ".", "--quiet"], 0);
    assert!(out.contains("? SKIPPED: 1 source files"), "{out}");
    ws.fill(&[("a.py", OK_PY), ("b.py", OK_PY), ("c.swift", b"x\n")]);
    let out = ws.assert_code(&["check", ".", "--quiet"], 0);
    assert!(out.contains("? NOT PARSED: 1 source files"), "{out}");
}

#[test]
fn a_line_added_above_is_no_news_for_the_baseline() {
    let ws = Workspace::new("stable-ids");
    let code = b"export function a() {\n  const go = () => 1;\n  return go();\n}\nexport function b() {\n  const go = () => 2;\n  return go() + go() + a();\n}\n";
    ws.fill(&[("a.ts", code)]);
    ws.assert_code(&["save-baseline", "."], 0);
    fs::write(ws.repo().join("a.ts"), [&b"// new\n\n"[..], code].concat()).unwrap();
    let out = ws.assert_code(&["diff", "."], 0);
    assert!(out.contains("added_symbols:0 removed_symbols:0"), "{out}");
}

#[test]
fn cjs_mts_and_cts_files_are_parsed() {
    let ws = Workspace::new("extensions");
    let cycle = b"function ping() { pong() }\nfunction pong() { ping() }\n";
    for name in ["a.cjs", "a.mts", "a.cts"] {
        ws.fill(&[(name, cycle)]);
        let out = ws.assert_code(&["check", "."], 1);
        assert!(out.contains("CYCLE [call_cycle]"), "{name}: {out}");
    }
}

#[test]
fn a_baseline_that_cannot_be_compared_exits_2() {
    let ws = Workspace::new("baseline");
    let baseline = ws.repo().join(".l0-graph.baseline");
    let refused = |why: &str| {
        let out = ws.run(&["diff", "."]);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(why), "{stderr}");
        assert!(stderr.contains("save-baseline"), "{stderr}");
        assert!(out.stdout.is_empty());
    };
    refused("No baseline found");
    fs::write(&baseline, "L0GRAPH_CACHE_V3\t0.2.1\nFILE\ta.rs\trust\n").unwrap();
    refused("another format");
    fs::write(&baseline, "hello\n").unwrap();
    refused("not a file of l0-graph");
    fs::write(&baseline, "L0GRAPH_CACHE_V4\tx\nFILE\ta.rs\n").unwrap();
    refused("damaged");
}

#[cfg(unix)]
#[test]
fn a_symlinked_ignore_file_or_baseline_is_never_read() {
    use std::os::unix::fs::symlink;
    let ws = Workspace::new("symlinks");
    let elsewhere = ws.0.join("elsewhere");
    fs::write(&elsewhere, "*.rs\n").unwrap();
    symlink(&elsewhere, ws.repo().join(".gitignore")).unwrap();
    let out = ws.assert_code(&["report", "."], 0);
    assert!(out.contains("files:1 "), "{out}");

    ws.assert_code(&["save-baseline", "."], 0);
    let baseline = ws.repo().join(".l0-graph.baseline");
    ws.assert_code(&["diff", "."], 0);
    fs::rename(&baseline, &elsewhere).unwrap();
    symlink(&elsewhere, &baseline).unwrap();
    let out = ws.run(&["diff", "."]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a regular file"));
}

#[cfg(unix)]
#[test]
fn an_argument_that_is_not_utf8_exits_2() {
    use std::os::unix::ffi::OsStrExt;
    let ws = Workspace::new("argument");
    let mut command = ws.command(&["report"]);
    let out = command
        .arg(std::ffi::OsStr::from_bytes(b"caf\xe9"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("not valid UTF-8"), "{stderr}");
}

#[cfg(unix)]
#[test]
fn a_reader_that_goes_away_does_not_change_the_verdict() {
    let ws = Workspace::new("pipe");
    // Larger than a pipe holds, so the writer meets the closed end.
    let many: String = (0..4000)
        .map(|i| format!("pub fn function_number_{i}() {{}}\n"))
        .collect();
    fs::write(ws.repo().join("b.rs"), many).unwrap();
    for (args, code) in [
        (&["report", ".", "--json"][..], 0),
        (&["dead", "."], 0),
        (&["check", "."], 1),
        (&["--help"], 0),
        (&["check", ".", "--nope"], 2),
    ] {
        let mut child = ws
            .command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        drop(child.stderr.take());
        assert_eq!(child.wait().unwrap().code(), Some(code), "{args:?}");
    }
}

#[test]
fn a_file_name_cannot_write_to_the_terminal() {
    let ws = Workspace::new("escape");
    ws.fill(&[("a\u{1b}[31m.py", b"def alone():\n    pass\n")]);
    for args in [["dead", "."], ["symbol", "alone"], ["--json", "."]] {
        let out = ws.assert_code(&args, 0);
        assert!(out.contains("u{1b}[31m.py"), "{args:?}: {out}");
        assert!(!out.contains('\u{1b}'), "{args:?}: {out}");
    }
}

/// 2,000 manifests that sort first leave no room for the one that links two crates. The cycle
/// between them is then invisible, and the gate must say that something is missing.
#[test]
fn manifests_over_the_cap_are_counted() {
    let ws = Workspace::new("manifests");
    let repo = ws.repo();
    let cycle = |repo: &Path| {
        for (name, other) in [("zfirst", "zsecond"), ("zsecond", "zfirst")] {
            let dir = repo.join(name).join("src");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                repo.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\n"),
            )
            .unwrap();
            fs::write(
                dir.join("lib.rs"),
                format!(
                    "use {other}::run_{other};\npub fn run_{name}() {{\n    run_{other}();\n}}\n"
                ),
            )
            .unwrap();
        }
    };
    ws.fill(&[]);
    cycle(&repo);
    let out = ws.run(&["check", ".", "--no-cache"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        text.contains("CYCLE") && !text.contains("SKIPPED"),
        "{text}"
    );

    for i in 0..2_000 {
        let dir = repo.join(format!("a{i:04}"));
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"a{i}\"\n"),
        )
        .unwrap();
    }
    let out = ws.run(&["check", ".", "--no-cache", "--quiet"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("manifest-unused:2"), "{text}");

    // One that is too large is counted too.
    ws.fill(&[
        ("a.rs", b"pub fn a() {}\n"),
        ("Cargo.toml", &vec![b'#'; 1024 * 1024 + 1]),
    ]);
    let out = ws.run(&["check", ".", "--no-cache"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("manifest-unused:1"), "{text}");
}
