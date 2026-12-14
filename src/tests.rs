use super::*;
use crate::extract::extract_file;
use crate::json::{json_escape, parse_json};
use crate::mcp::handle_mcp_request;
use crate::model::{
    by_path, read_cache, write_cache, CacheError, EdgeKind, FileExtract, Language, Workspace,
};
use std::fs;

mod parsing;

fn workspace(extracts: &[FileExtract]) -> Workspace {
    Workspace {
        files: extracts.to_vec(),
        ..Workspace::default()
    }
}

fn graph_of(extracts: &[FileExtract]) -> KnowledgeGraph {
    KnowledgeGraph::build(workspace(extracts))
}

fn find_idx(g: &KnowledgeGraph, query: &str) -> Option<usize> {
    g.find(query).map(|f| f.idx)
}

#[test]
fn test_options_the_run_would_ignore_are_rejected() {
    let check = |line: &str| {
        let args: Vec<String> = line.split(' ').map(String::from).collect();
        check_options(collect_positional(&args)[0], &args)
    };
    assert_eq!(
        check("check . --max-cycles 2 --min-in=4 --strict -q"),
        Ok(())
    );
    assert_eq!(check("blast main . --depth 4 --no-cache"), Ok(()));
    for (line, expected) in [
        ("check . --strct", "unknown option '--strct'"),
        ("check . --strict=1", "unknown option '--strict=1'"),
        ("check . --min-in", "option '--min-in' needs a number"),
        (
            "check . --max-cycles --strict",
            "option '--max-cycles' needs a number, got '--strict'",
        ),
        (
            "report . --strict",
            "option '--strict' does not apply to 'report'",
        ),
    ] {
        assert_eq!(check(line), Err(expected.to_string()), "{line}");
    }
    // A mistyped subcommand is named as such by main, not blamed on its options.
    assert_eq!(check("chekc . --strict"), Ok(()));
}

#[test]
fn test_sanitizer_ignores_comments_and_strings_but_extracts_sql_and_env() {
    let py_src = r#"
def fetch_active_orders(user_id):
    # execute_sql(user_id, "commented call")
    msg = "execute_sql(user_id)"
    db_url = os.getenv("DATABASE_URL")
    query = "SELECT id, total FROM orders JOIN users ON orders.user_id = users.id"
    return helper_fn(db_url, query)

def execute_sql(url, q):
    return True

def helper_fn(url, q):
    return True
"#;
    let ext = extract_file("src/orders.py", Language::Python, py_src);
    let g = graph_of(&[ext]);

    let fetch_idx = find_idx(&g, "fetch_active_orders").expect("fetch_active_orders");
    let exec_idx = find_idx(&g, "execute_sql").expect("execute_sql");
    let helper_idx = find_idx(&g, "helper_fn").expect("helper_fn");
    let orders_tbl = find_idx(&g, "table:orders").expect("table:orders");
    let users_tbl = find_idx(&g, "table:users").expect("table:users");
    let env_idx = find_idx(&g, "env:DATABASE_URL").expect("env:DATABASE_URL");

    assert!(
        !g.outgoing(fetch_idx).iter().any(|e| e.to == exec_idx),
        "calls inside comments or string literals must not create CALLS edges"
    );
    assert!(g
        .outgoing(fetch_idx)
        .iter()
        .any(|e| e.to == helper_idx && e.kind == EdgeKind::Calls));
    assert!(g
        .outgoing(fetch_idx)
        .iter()
        .any(|e| e.to == orders_tbl && e.kind == EdgeKind::ReadsTable));
    assert!(g
        .outgoing(fetch_idx)
        .iter()
        .any(|e| e.to == users_tbl && e.kind == EdgeKind::ReadsTable));
    assert!(g
        .outgoing(fetch_idx)
        .iter()
        .any(|e| e.to == env_idx && e.kind == EdgeKind::UsesEnv));
}

#[test]
fn test_blast_radius_distinguishes_covered_vs_uncovered_risk() {
    let core_rs = r#"
pub fn safe_calc(x: i32) -> i32 {
    x + 1
}

pub fn risky_billing(amount: i32) -> i32 {
    amount * 2
}
"#;
    let service_rs = r#"
use crate::core::{safe_calc, risky_billing};

pub fn handle_checkout(v: i32) -> i32 {
    risky_billing(v)
}

pub fn cron_reconcile(v: i32) -> i32 {
    risky_billing(v)
}

pub fn compute_preview(v: i32) -> i32 {
    safe_calc(v)
}

#[test]
fn test_preview_flow() {
    let _ = compute_preview(10);
}
"#;
    let e1 = extract_file("src/core.rs", Language::Rust, core_rs);
    let e2 = extract_file("src/service.rs", Language::Rust, service_rs);
    let g = graph_of(&[e1, e2]);

    let safe_idx = find_idx(&g, "safe_calc").unwrap();
    let safe_blast = g.blast_radius(safe_idx, 5);
    assert_eq!(safe_blast.risk_verdict, "COVERED");
    assert_eq!(safe_blast.reaching_tests.len(), 1);

    let risky_idx = find_idx(&g, "risky_billing").unwrap();
    let risky_blast = g.blast_radius(risky_idx, 5);
    assert_eq!(risky_blast.risk_verdict, "UNCOVERED_HIGH_RISK");
    assert_eq!(risky_blast.prod_callers.len(), 2);
    assert_eq!(risky_blast.reaching_tests.len(), 0);
}

#[test]
fn test_tarjan_detects_file_and_call_cycles() {
    let a_rs = r#"
use crate::b::pong;
pub fn ping() {
    pong();
}
"#;
    let b_rs = r#"
use crate::a::ping;
pub fn pong() {
    ping();
}
"#;
    let e1 = extract_file("src/a.rs", Language::Rust, a_rs);
    let e2 = extract_file("src/b.rs", Language::Rust, b_rs);
    let g = graph_of(&[e1, e2]);
    let cycles = g.find_cycles();

    assert!(
        cycles.iter().any(|c| c.kind == "file_cycle"),
        "expected file_cycle between src/a.rs and src/b.rs"
    );
    assert!(
        cycles.iter().any(|c| c.kind == "call_cycle"),
        "expected call_cycle between ping and pong"
    );
}

#[test]
fn test_qualified_method_disambiguation_and_type_coverage() {
    let types_rs = r#"
pub struct Invoice {
    pub total: i64,
}
impl Invoice {
    pub fn validate(&self) -> bool {
        self.total > 0
    }
}
pub struct Coupon {
    pub code: String,
}
impl Coupon {
    pub fn validate(&self) -> bool {
        true
    }
}
#[test]
fn test_invoice_validation() {
    let _ = Invoice::validate(&Invoice { total: 10 });
}
"#;
    let ext = extract_file("src/billing.rs", Language::Rust, types_rs);
    let g = graph_of(&[ext]);

    let inv_val = find_idx(&g, "fn:src/billing.rs::Invoice::validate")
        .expect("Invoice::validate must have distinct ID");
    let coup_val = find_idx(&g, "fn:src/billing.rs::Coupon::validate")
        .expect("Coupon::validate must have distinct ID");
    assert_ne!(inv_val, coup_val);

    let inv_struct = find_idx(&g, "symbol:src/billing.rs::Invoice").unwrap();
    let inv_blast = g.blast_radius(inv_struct, 4);
    assert_eq!(
        inv_blast.risk_verdict, "COVERED",
        "Invoice struct must be COVERED via its tested method Invoice::validate"
    );
}

#[test]
fn test_model_escape_and_cache_roundtrip() {
    let escaped = json_escape("hello \"world\"\nline2");
    assert_eq!(escaped, "hello \\\"world\\\"\\nline2");
    assert_eq!(Language::from_extension("rs"), Some(Language::Rust));
    assert_eq!(Language::from_extension("py"), Some(Language::Python));
    assert_eq!(Language::from_extension("sql"), Some(Language::Sql));

    let ext = extract_file(
        "schema.sql",
        Language::Sql,
        "CREATE TABLE users (id INT);\nCREATE TABLE orders (uid INT REFERENCES users(id));",
    );
    let mut saved = Vec::new();
    write_cache(&mut saved, &workspace(&[ext]), "build-a").unwrap();
    let read = |tag, max| read_cache(&mut &saved[..], tag, max);
    let roundtrip = read(Some("build-a"), 1 << 20).unwrap();
    assert_eq!(roundtrip.files.len(), 1);
    let g = KnowledgeGraph::build(roundtrip);
    assert!(find_idx(&g, "table:users").is_some());
    assert!(find_idx(&g, "table:orders").is_some());

    // Extracts written by another build must not be reused: a newer extractor would
    // otherwise keep serving the old graph until each file changes.
    assert_eq!(
        read(Some("build-b"), 1 << 20).err(),
        Some(CacheError::OtherFormat)
    );
    // Baselines are read regardless of the build that wrote them.
    assert_eq!(by_path(read(None, 1 << 20).unwrap()).len(), 1);
    // A file that would fill the memory is refused.
    assert!(matches!(read(None, 500), Err(CacheError::Unusable(_))));
}

#[test]
fn test_cache_lives_in_a_private_per_user_dir() {
    let dir = engine::cache_dir();
    let shared_tmp = env::temp_dir().join("l0-graph-cache");
    if env::var_os("HOME").is_some() || env::var_os("XDG_CACHE_HOME").is_some() {
        assert_ne!(
            dir, shared_tmp,
            "cache must not live in the shared temp dir"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert!(engine::ensure_private_dir(&dir));
        let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

#[cfg(unix)]
#[test]
fn test_atomic_write_does_not_follow_planted_symlinks() {
    let dir = env::temp_dir().join(format!("l0g-symlink-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let victim = dir.join("victim.txt");
    fs::write(&victim, "precious").unwrap();

    // A symlink planted at the final path is replaced, not followed.
    let target = dir.join("out.cache");
    std::os::unix::fs::symlink(&victim, &target).unwrap();
    engine::write_atomic(&target, |f| f.write_all(b"cache-data")).unwrap();
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
    assert_eq!(fs::read_to_string(&target).unwrap(), "cache-data");
    assert!(!fs::symlink_metadata(&target)
        .unwrap()
        .file_type()
        .is_symlink());

    // A symlink planted at the predictable temp path is never written through.
    let target2 = dir.join("out2.cache");
    let tmp = target2.with_extension(format!("{}.tmp", std::process::id()));
    std::os::unix::fs::symlink(&victim, &tmp).unwrap();
    let _ = engine::write_atomic(&target2, |f| f.write_all(b"cache-data"));
    let victim_after = fs::read_to_string(&victim).unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(victim_after, "precious");
}

#[test]
fn test_json_parser_and_mcp_handler() {
    let parsed = parse_json(
        r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"graph_cycles","arguments":{"depth":3}}}"#,
    )
    .expect("valid JSON");
    assert_eq!(
        parsed.get("method").and_then(|v| v.as_str()),
        Some("tools/call")
    );
    assert_eq!(
        parsed
            .get("params")
            .and_then(|p| p.get("arguments"))
            .and_then(|a| a.get("depth"))
            .and_then(|d| d.as_u64()),
        Some(3)
    );

    let resp = handle_mcp_request(
        r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}"#,
        Path::new("."),
    )
    .expect("response");
    assert!(resp.contains("\"protocolVersion\":\"2024-11-05\""));

    // JSON-RPC 2.0 notifications (no id) must return None
    assert!(handle_mcp_request(
        r#"{"jsonrpc":"2.0","method":"custom/event","params":{}}"#,
        Path::new(".")
    )
    .is_none());

    // Deeply nested JSON (> 64 levels) must be rejected without stack overflow
    let deep = format!("{}{}{}", "[".repeat(80), "1", "]".repeat(80));
    assert!(parse_json(&deep).is_none());

    // Surrogate pair decoding
    let surr = parse_json(r#"{"txt":"\uD83D\uDE00"}"#).expect("surrogate JSON");
    assert_eq!(surr.get("txt").and_then(|v| v.as_str()), Some("\u{1F600}"));
}

#[test]
fn test_self_architecture_draconian_gate() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let (g, _) = build_or_load_graph(Path::new(manifest_dir), false);
    let gate = g.check_gate(0, 3);
    assert!(
        gate.cycles.is_empty(),
        "l0-graph own architecture must be a strict DAG (0 cycles), found: {:?}",
        gate.cycles
    );
    assert!(
        gate.uncovered_hotspots.is_empty(),
        "l0-graph must have 0 uncovered hotspots (in >= 3), found: {:?}",
        gate.uncovered_hotspots
    );
    assert!(
        gate.dead_symbols.is_empty(),
        "l0-graph must have 0 unreferenced dead symbols, found: {:?}",
        gate.dead_symbols
            .iter()
            .map(|&i| &g.nodes[i].id)
            .collect::<Vec<_>>()
    );
    assert!(gate.passed);
}

#[test]
fn test_sanitizer_survives_escaped_multibyte_chars_and_keeps_line_numbers() {
    // An escape before a multi-byte char used to slice inside the char and abort the scan.
    let py_src = "def a():\n    x = \"\\\u{e9}\"\n    return b()\n\ndef b():\n    return 1\n";
    let ext = extract_file("m.py", Language::Python, py_src);
    assert!(ext.nodes.iter().any(|n| n.name == "b"));

    // A backslash-newline inside a string used to drop the newline and shift every
    // later line number by one, losing calls at the end of the following functions.
    let py_src =
        "def alpha():\n    x = \"abc\\\ndef\"\n    return 1\n\ndef target():\n    return alpha()\n";
    let ext = extract_file("m.py", Language::Python, py_src);
    let target = ext.nodes.iter().find(|n| n.name == "target").unwrap();
    assert_eq!((target.line, target.end_line), (6, 7));
    let g = graph_of(&[ext]);
    let t = find_idx(&g, "target").unwrap();
    let alpha = find_idx(&g, "alpha").unwrap();
    assert!(g.outgoing(t).iter().any(|e| e.to == alpha));

    // Deterministic fuzz: random escapes, quotes and multi-byte chars must never panic
    // and must never change the number of lines seen by the extractors.
    let alphabet: Vec<char> = "ab(){}\"'`\\\n#/*-r é€😀".chars().collect();
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for round in 0..2000 {
        let mut s = String::new();
        for _ in 0..(round % 64) {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            s.push(alphabet[(seed % alphabet.len() as u64) as usize]);
        }
        for lang in [
            Language::Rust,
            Language::Python,
            Language::TypeScript,
            Language::Go,
            Language::Sql,
        ] {
            let (clean, _) = crate::sanitize::sanitize_and_extract_strings(&s, lang);
            assert_eq!(
                clean.matches('\n').count(),
                s.matches('\n').count(),
                "line count drift for {lang:?} on {s:?}"
            );
            let _ = extract_file("f", lang, &s);
        }
    }
}

#[test]
fn test_single_file_root_scans_only_that_file() {
    let dir = std::env::temp_dir().join(format!("l0g-single-{}", std::process::id()));
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("only.py"), "def one():\n    return 1\n").unwrap();
    fs::write(dir.join("sub/other.py"), "def other():\n    return 2\n").unwrap();

    let (extracts, _) = engine::extract_workspace(&dir.join("only.py"), false);
    let paths: Vec<&str> = extracts.files.iter().map(|e| &*e.path).collect();
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(
        paths,
        vec!["only.py"],
        "a file root must not scan its directory"
    );
}

#[test]
fn test_cycle_detection_survives_very_long_call_chains() {
    // Recursive Tarjan overflowed the stack on long chains and aborted the process.
    let (files, per_file) = (5, 20_000);
    let n = files * per_file;
    let extracts: Vec<FileExtract> = (0..files)
        .map(|k| {
            let end = (k + 1) * per_file;
            let mut src = format!("from chain{} import f{end}\n", k + 1);
            for i in k * per_file..end {
                src.push_str(&format!("def f{i}():\n    f{}()\n", i + 1));
            }
            extract_file(&format!("chain{k}.py"), Language::Python, &src)
        })
        .collect();
    let g = graph_of(&extracts);
    assert!(g.edges.len() >= n - 1);
    assert!(g.find_cycles().is_empty());
}

fn has_call(g: &KnowledgeGraph, from_id: &str, to_id: &str) -> bool {
    let (Some(f), Some(t)) = (find_idx(g, from_id), find_idx(g, to_id)) else {
        return false;
    };
    g.outgoing(f)
        .iter()
        .any(|e| e.to == t && e.kind == EdgeKind::Calls)
}

#[test]
fn test_receiver_calls_on_other_types_do_not_bind_to_same_file_methods() {
    // caddy-waf: `r.ResponseWriter.WriteHeader()` is the embedded writer's method, not
    // responseRecorder.WriteHeader; binding it produced a false call cycle.
    let go_src = r#"
package caddywaf

type responseRecorder struct {
	http.ResponseWriter
}

func (r *responseRecorder) WriteHeader(code int) {
	r.forwardHeader(code)
}

func (r *responseRecorder) forwardHeader(code int) {
	r.ResponseWriter.WriteHeader(code)
}
"#;
    let g = graph_of(&[extract_file("response.go", Language::Go, go_src)]);
    let wh = "fn:response.go::responseRecorder::WriteHeader";
    let fwd = "fn:response.go::responseRecorder::forwardHeader";
    assert!(
        has_call(&g, wh, fwd),
        "a call through the Go receiver variable must bind to the receiver's own method"
    );
    assert!(!has_call(&g, fwd, wh));
    assert!(g.find_cycles().is_empty());

    // proxxx: a chained call continued on the next line is a method of `channel`, not
    // the free fn `exec`; a call on a closure argument is not SshPool::exec.
    let exec_rs = r#"
pub async fn exec(session: &SshSession, command: &str) -> u8 {
    exec_inner_stream(session, command).await
}
async fn exec_inner_stream(session: &SshSession, command: &str) -> u8 {
    let mut channel = session.open_channel().await?;
    channel
        .exec(true, command)
        .await
}
"#;
    let mod_rs = r#"
pub struct SshPool;
impl SshPool {
    pub fn exec(&self) -> u8 {
        self.session_for()
    }
    fn session_for(&self) -> u8 {
        connect(|s| s.exec("hostname"))
    }
}
"#;
    let g = graph_of(&[
        extract_file("ssh/exec.rs", Language::Rust, exec_rs),
        extract_file("ssh/mod.rs", Language::Rust, mod_rs),
    ]);
    assert!(has_call(
        &g,
        "fn:ssh/exec.rs::exec",
        "fn:ssh/exec.rs::exec_inner_stream"
    ));
    assert!(!has_call(
        &g,
        "fn:ssh/exec.rs::exec_inner_stream",
        "fn:ssh/exec.rs::exec"
    ));
    assert!(has_call(
        &g,
        "fn:ssh/mod.rs::SshPool::exec",
        "fn:ssh/mod.rs::SshPool::session_for"
    ));
    assert!(!has_call(
        &g,
        "fn:ssh/mod.rs::SshPool::session_for",
        "fn:ssh/mod.rs::SshPool::exec"
    ));
    assert!(g.find_cycles().is_empty());

    // certmate: `manager.issue()` on a variable named after the class binds. Known
    // limitation: an untyped parameter such as `urls.finalize()` still binds to a
    // same-file method with that name.
    let py_src = r#"
class AcmeServer:
    def order_json(self, order, urls):
        return {"finalize": urls.finalize(order)}

    def finalize(self, req, order, urls):
        return self.order_json(order, urls)

class CertificateManager:
    def issue(self):
        return 1

def run():
    manager = CertificateManager()
    return manager.issue()
"#;
    let g = graph_of(&[extract_file("acme.py", Language::Python, py_src)]);
    assert!(has_call(
        &g,
        "fn:acme.py::AcmeServer::finalize",
        "fn:acme.py::AcmeServer::order_json"
    ));
    assert!(has_call(
        &g,
        "fn:acme.py::run",
        "fn:acme.py::CertificateManager::issue"
    ));
}

#[test]
fn test_module_level_and_callback_calls_count_as_references() {
    // certmate app.py: a helper called only at import time is not dead code.
    let py_src = r#"
from logging import handlers

def _int_env(name, default):
    return default

handler = handlers.RotatingFileHandler(
    max_bytes=_int_env('CERTMATE_LOG_MAX_BYTES', 10),
)
"#;
    // certmate mcp/index.js: calls inside an anonymous callback passed at top level.
    let js_src = r#"
function requireBoolean(name, value) {
  return value === true;
}

server.tool("toggle", schema, async (args) => {
  return { enabled: requireBoolean("enabled", args.enabled) };
});
"#;
    let g = graph_of(&[
        extract_file("app.py", Language::Python, py_src),
        extract_file("mcp/index.js", Language::JavaScript, js_src),
    ]);
    let dead: Vec<&str> = g
        .dead_symbols()
        .into_iter()
        .map(|i| g.nodes[i].name.as_str())
        .collect();
    assert!(!dead.contains(&"_int_env"), "dead: {dead:?}");
    assert!(!dead.contains(&"requireBoolean"), "dead: {dead:?}");
    assert!(has_call(&g, "file:app.py", "fn:app.py::_int_env"));
    assert!(has_call(
        &g,
        "file:mcp/index.js",
        "fn:mcp/index.js::requireBoolean"
    ));
}

fn path_text(g: &KnowledgeGraph, from: &str, to: &str) -> String {
    format_path(g, from, to).expect("both ends exist")
}

#[test]
fn test_path_marks_undirected_fallback_and_reversed_edges() {
    let src = r#"
def alpha():
    return shared()

def beta():
    return shared()

def shared():
    return 1
"#;
    let g = graph_of(&[extract_file("m.py", Language::Python, src)]);
    let directed = path_text(&g, "alpha", "shared");
    assert!(directed.starts_with("SHORTEST PATH (1 hops)"), "{directed}");
    // No call path from alpha to beta: the fallback walks edges backwards and must say
    // so instead of presenting it as a dependency path.
    let undirected = path_text(&g, "alpha", "beta");
    assert!(undirected.contains("UNDIRECTED"), "{undirected}");
    assert!(undirected.contains("<--[CALLS"), "{undirected}");
    assert!(
        !undirected.contains("fn:m.py::shared --[CALLS"),
        "{undirected}"
    );
}

#[test]
fn test_mcp_relative_path_resolves_against_server_root_and_check_hides_dead_unless_strict() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"graph_symbol","arguments":{"query":"tarjan_scc","path":"graph.rs"}}}"#;
    let resp = handle_mcp_request(req, &root).expect("response");
    assert!(resp.contains("\"isError\":false"), "{resp}");
    assert!(resp.contains("tarjan_scc"), "{resp}");

    let src = "def helper():\n    return 1\n\ndef unused():\n    return helper()\n";
    let g = graph_of(&[extract_file("m.py", Language::Python, src)]);
    let mut rep = g.check_gate(0, 3);
    rep.passed = false;
    let st = stats_with(1, &[]);
    assert!(!format_check(&rep, &g, &st, false, false).contains("DEAD SYMBOL"));
    assert!(format_check(&rep, &g, &st, false, true).contains("DEAD SYMBOL"));
}

fn stats_with(parsed: usize, unparsed: &[(&str, usize)]) -> ScanStats {
    ScanStats {
        total_files: parsed,
        unparsed: unparsed.iter().map(|(e, n)| (e.to_string(), *n)).collect(),
        ..ScanStats::default()
    }
}

/// A Swift app with one Python helper, as found on 2026-11-15: 20 .swift files, one .py.
fn swift_app_dir(tag: &str) -> std::path::PathBuf {
    let dir = env::temp_dir().join(format!("l0g-unparsed-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("App")).unwrap();
    fs::create_dir_all(dir.join("tools")).unwrap();
    for i in 0..3 {
        fs::write(
            dir.join("App").join(format!("View{i}.swift")),
            "func watchdog() { restart() }\n",
        )
        .unwrap();
    }
    fs::write(dir.join("build.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::write(
        dir.join("tools/port.py"),
        "def main():\n    return helper()\n\ndef helper():\n    return 1\n",
    )
    .unwrap();
    dir
}

#[test]
fn test_source_files_without_a_parser_are_counted_and_shell_is_not() {
    let dir = swift_app_dir("scan");
    let scan = crate::scanner::scan_sources(&dir);
    assert_eq!(scan.files.len(), 1, "only the Python helper is parsed");
    assert_eq!(
        scan.unparsed.into_iter().collect::<Vec<_>>(),
        vec![("swift".to_string(), 3)]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_the_gate_does_not_pass_a_graph_that_saw_the_smaller_part() {
    let src = "def a():\n    return 1\n";
    let g = graph_of(&[extract_file("m.py", Language::Python, src)]);
    let rep = g.check_gate(0, 3);
    assert!(rep.passed);
    assert_eq!(check_verdict(&rep, &stats_with(1, &[])), "PASS");
    // A minority unparsed still passes, and says what it did not see.
    let minority = stats_with(4, &[("swift", 3)]);
    assert_eq!(check_verdict(&rep, &minority), "PASS");
    assert!(format_check(&rep, &g, &minority, false, false)
        .contains("? NOT PARSED: 3 source files (swift:3) against 4 read in full"));
    // A majority unparsed is not a pass.
    let majority = stats_with(1, &[("swift", 20)]);
    assert_eq!(check_verdict(&rep, &majority), "INCONCLUSIVE");
    assert!(format_check(&rep, &g, &majority, true, false).contains("verdict:INCONCLUSIVE"));
    // A failure stays a failure: what it names is real.
    let mut failed = g.check_gate(0, 3);
    failed.passed = false;
    assert_eq!(check_verdict(&failed, &majority), "FAIL");
}

#[test]
fn test_mcp_answers_say_what_they_did_not_parse() {
    let dir = swift_app_dir("mcp");
    let call = |name: &str, args: &str| {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#
        );
        handle_mcp_request(&req, &dir).expect("response")
    };
    let symbol = call("graph_symbol", r#"{"query":"watchdog"}"#);
    assert!(symbol.contains("No symbol matching"), "{symbol}");
    assert!(symbol.contains("NOT PARSED      | swift:3"), "{symbol}");
    let report = call("graph_report", "{}");
    assert!(report.contains("NOT PARSED      | swift:3"), "{report}");
    let check = call("graph_check", "{}");
    assert!(check.contains("verdict:INCONCLUSIVE"), "{check}");
    let cycles = call("graph_cycles", "{}");
    assert!(cycles.contains("NOT PARSED"), "{cycles}");
    let _ = fs::remove_dir_all(&dir);
    // Nothing unparsed, no footer: this crate is all Rust.
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"graph_cycles","arguments":{}}}"#;
    let resp = handle_mcp_request(req, &src).expect("response");
    assert!(!resp.contains("NOT PARSED"), "{resp}");
}

#[test]
fn test_blast_output_is_bounded_for_agents_but_counts_stay_exact() {
    // A hub's blast radius used to print every caller: 164 KB for one certmate class.
    let mut src = String::from("def hub():\n    return 1\n\n");
    for i in 0..300 {
        src.push_str(&format!("def caller_{i}():\n    return hub()\n\n"));
    }
    let g = graph_of(&[extract_file("m.py", Language::Python, &src)]);
    let out = format_blast(&g, "hub", 5).unwrap();
    assert!(out.contains("prod_callers: 300"), "{out}");
    assert!(out.lines().count() < 80, "{} lines", out.lines().count());
    assert!(out.contains("+250 more"), "{out}");
}

#[test]
fn test_python_multiline_class_and_root_validation() {
    assert!(validate_root(Path::new("/nonexistent/l0-graph-invalid-root")).is_err());

    let py_src = r#"
from modules.core.utils import (
    DeploymentStatusCache,
    validate_domain,
)

class CertificateManager:
    def issue(
        self,
        domain: str,
    ) -> dict:
        query = """
SELECT * FROM certificates
"""
        return self.commit(domain)

    def commit(self, domain: str) -> dict:
        validate_domain(domain)
        return {}
"#;
    let ext = extract_file("modules/core/certificates.py", Language::Python, py_src);
    let g = graph_of(&[ext]);
    assert!(find_idx(
        &g,
        "fn:modules/core/certificates.py::CertificateManager::issue"
    )
    .is_some());
    assert!(
        find_idx(
            &g,
            "fn:modules/core/certificates.py::CertificateManager::commit"
        )
        .is_some(),
        "method after multiline docstring and multiline signature must remain attached to class"
    );
}

// Bounds: one hostile file must not take the memory or the time of the machine.

fn calls(ext: &FileExtract) -> usize {
    let is_call = |e: &&crate::model::RawEdge| e.kind == EdgeKind::Calls;
    ext.edges.iter().filter(is_call).count()
}

#[test]
fn test_a_body_that_never_closes_ends_before_the_next_declaration() {
    // 17 KB of this used to make every function own every call after it: 296 MB.
    let src: String = (0..1000)
        .map(|i| format!("fn f{i}() {{ c{i}();\n"))
        .collect();
    let ext = extract_file("a.rs", Language::Rust, &src);
    assert_eq!(calls(&ext), 1000, "each call belongs to one function");
    assert!(!ext.partial);
    let f3 = ext.nodes.iter().find(|n| n.name == "f3").unwrap();
    assert_eq!((f3.line, f3.end_line), (4, 4));
}

#[test]
fn test_a_line_counts_for_the_eight_innermost_functions() {
    let open: String = (0..20).map(|i| format!("fn f{i}() {{\n")).collect();
    let src = format!("{open}target();\n{}", "}\n".repeat(20));
    let ext = extract_file("a.rs", Language::Rust, &src);
    let mut owners: Vec<&str> = ext
        .edges
        .iter()
        .filter(|e| e.to_target == "target")
        .filter_map(|e| e.from_id.rsplit("::").next())
        .collect();
    owners.sort_unstable();
    assert_eq!(
        owners,
        ["f12", "f13", "f14", "f15", "f16", "f17", "f18", "f19"]
    );
}

#[test]
fn test_the_search_for_python_block_ends_has_a_budget() {
    let mut src: String = (0..1200)
        .map(|i| format!("{}def f{i}():\n", " ".repeat(i)))
        .collect();
    src.push_str(&"#\n".repeat(20_000));
    let ext = extract_file("a.py", Language::Python, &src);
    assert!(ext.partial, "what was not read must be reported");
}

#[test]
fn test_a_file_over_its_budget_is_partial_even_with_open_bodies() {
    let src = "const a = () => {\n".repeat(110_000);
    assert!(extract_file("a.js", Language::JavaScript, &src).partial);
}

#[test]
fn test_one_long_line_is_read_once() {
    // Each of these searched the whole line again for every call.
    let start = std::time::Instant::now();
    for unit in [">(", "|a,b| a.c();", "x::Y::<a>(", "\"select\";"] {
        let src = format!("fn f() {{\n{}\n}}\n", unit.repeat(1_000_000 / unit.len()));
        let ext = extract_file("a.rs", Language::Rust, &src);
        assert!(ext.nodes.iter().any(|n| n.name == "f"));
    }
    let seconds = start.elapsed().as_secs();
    assert!(seconds < 20, "took {seconds} s");
}

#[test]
fn test_edges_over_the_limit_are_counted() {
    let src = "def a():\n    b()\n\ndef b():\n    c()\n\ndef c():\n    return 1\n";
    let ws = || workspace(&[extract_file("m.py", Language::Python, src)]);
    let whole = KnowledgeGraph::build(ws());
    assert_eq!((whole.edges.len(), whole.truncated_files), (5, 0));
    let cut = KnowledgeGraph::build_within(ws(), 3);
    assert_eq!((cut.edges.len(), cut.truncated_files), (3, 1));
}

#[test]
fn test_a_run_over_its_budget_says_how_many_files_are_missing() {
    let dir = temp_tree(
        "budget",
        &[
            ("a.py", "def a():\n    return 1\n"),
            ("b.py", "def b():\n    return 1\n"),
            ("c.py", "def c():\n    return 1\n"),
        ],
    );
    let over = |weight, bytes| {
        let (ws, stats) = engine::extract_within(&dir, false, weight, bytes);
        (ws.files.len(), stats.skipped)
    };
    let two_missing = vec![("over-budget".to_string(), 2)];
    assert_eq!(over(100, 1 << 20), (1, two_missing.clone()));
    assert_eq!(over(1 << 20, 10), (1, two_missing));
    assert_eq!(over(1 << 20, 1 << 20), (3, vec![]));
    let _ = fs::remove_dir_all(&dir);
}

fn temp_tree(tag: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
    let dir = env::temp_dir().join(format!("l0g-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, text) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

fn source(path: &str, text: &str) -> FileExtract {
    let lang = Language::from_extension(path.rsplit('.').next().unwrap()).unwrap();
    extract_file(path, lang, text)
}

/// The graph of a small repository, given as paths and contents.
fn graph_from(files: &[(&str, &str)]) -> KnowledgeGraph {
    let extracts: Vec<FileExtract> = files.iter().map(|(p, t)| source(p, t)).collect();
    graph_of(&extracts)
}

fn linked(g: &KnowledgeGraph, from: &str, to: &str) -> bool {
    let (from, to) = (find_idx(g, from).unwrap(), find_idx(g, to).unwrap());
    g.outgoing(from).iter().any(|e| e.to == to)
}

fn file_cycles(g: &KnowledgeGraph) -> Vec<Vec<String>> {
    let cycles = g.find_cycles().into_iter();
    cycles
        .filter(|c| c.kind == "file_cycle")
        .map(|c| c.members)
        .collect()
}

// Tests of scripts.

#[test]
fn test_calls_in_the_callbacks_of_a_script_test_cover_and_imports_do_not() {
    let pay = "export function charge(a) {\n  return a;\n}\nexport function refund(a) {\n  return a;\n}\n";
    let test = "import { charge, refund } from './pay';\ndescribe('pay', () => {\n  it('charges', () => {\n    expect(charge(1)).toBe(1);\n  });\n});\n";
    let user =
        "import { refund } from './pay';\nexport function undo() {\n  return refund(1);\n}\n";
    let g = graph_from(&[
        ("src/pay.js", pay),
        ("src/pay.test.js", test),
        ("src/undo.js", user),
    ]);
    let verdict = |name: &str| g.blast_radius(find_idx(&g, name).unwrap(), 5).risk_verdict;
    assert_eq!(verdict("charge"), "COVERED");
    assert_eq!(verdict("refund"), "UNCOVERED_HIGH_RISK");
}

#[test]
fn test_paths_of_tests() {
    let is_test = |path: &str| source(path, "x\n").nodes[0].is_test;
    for path in [
        "__tests__/a.js",
        "src/__tests__/a.ts",
        "a.test.ts",
        "a.spec.tsx",
        "a.test.mjs",
        "a.spec.cts",
        "tests/a.py",
        "test_a.py",
        "a_test.go",
        "src/x/tests.rs",
    ] {
        assert!(is_test(path), "{path}");
    }
    for path in ["src/a.js", "src/latest.ts", "contest/a.py", "attest.go"] {
        assert!(!is_test(path), "{path}");
    }
}

// Imports: the real path of the module, never its last word.

#[test]
fn test_python_imports_follow_the_path_and_the_standard_library_is_never_local() {
    let g = graph_from(&[
        ("app/__init__.py", "from .core import run\n"),
        (
            "app/logging.py",
            "from app.config import load\n\ndef getLogger(n):\n    return load()\n",
        ),
        (
            "app/config.py",
            "import logging\n\ndef load():\n    return logging.getLogger('x')\n",
        ),
        (
            "app/core.py",
            "from .sub import helper as h\nfrom . import config\n\ndef run():\n    h()\n    return config.load()\n",
        ),
        ("app/sub/__init__.py", "from .deep import helper\n"),
        (
            "app/sub/deep.py",
            "from ..config import load\n\ndef helper():\n    return load()\n",
        ),
        (
            "tests/test_app.py",
            "from app import run\n\ndef test_run():\n    run()\n",
        ),
        // Outside a package the path alone would fit.
        ("lib/queue.py", "def put():\n    return 1\n"),
        (
            "tools/send.py",
            "import queue\n\ndef send():\n    queue.put()\n",
        ),
    ]);
    assert!(!has_call(
        &g,
        "fn:tools/send.py::send",
        "fn:lib/queue.py::put"
    ));
    assert!(
        file_cycles(&g).is_empty(),
        "`import logging` is not app/logging.py: {:?}",
        file_cycles(&g)
    );
    let load = "fn:app/config.py::load";
    assert!(!has_call(&g, load, "fn:app/logging.py::getLogger"));
    assert!(has_call(&g, "fn:app/core.py::run", load));
    // Through the package that re-exports it, with another name.
    assert!(has_call(
        &g,
        "fn:app/core.py::run",
        "fn:app/sub/deep.py::helper"
    ));
    assert!(has_call(&g, "fn:app/sub/deep.py::helper", load));
    assert!(has_call(
        &g,
        "fn:tests/test_app.py::test_run",
        "fn:app/core.py::run"
    ));
}

#[test]
fn test_script_imports_follow_the_path_and_bare_names_are_never_local() {
    let g = graph_from(&[
        (
            "src/path.js",
            "import { conf } from './conf';\nexport function join() {\n  return conf();\n}\n",
        ),
        (
            "src/conf.js",
            "import { join } from 'path';\nexport function conf() {\n  return join('a');\n}\n",
        ),
        (
            "src/lib/api.ts",
            "export default function send() {\n  return 1;\n}\n",
        ),
        ("src/lib/index.ts", "export { default as send } from './api';\n"),
        (
            "src/ui/page.tsx",
            "import { send } from '@/lib';\nimport raw from '../lib/api.js';\nexport function page() {\n  return send();\n}\nexport function direct() {\n  raw();\n}\n",
        ),
        ("other/api.ts", "export function send() {\n  return 2;\n}\n"),
    ]);
    assert!(file_cycles(&g).is_empty(), "{:?}", file_cycles(&g));
    assert!(!has_call(
        &g,
        "fn:src/conf.js::conf",
        "fn:src/path.js::join"
    ));
    let page = "fn:src/ui/page.tsx::page";
    assert!(has_call(&g, page, "fn:src/lib/api.ts::send"));
    assert!(!has_call(&g, page, "fn:other/api.ts::send"));
    assert!(has_call(
        &g,
        "fn:src/ui/page.tsx::direct",
        "fn:src/lib/api.ts::send"
    ));
    assert!(linked(
        &g,
        "file:src/ui/page.tsx",
        "fn:src/lib/api.ts::send"
    ));
}

#[test]
fn test_rust_paths_follow_the_modules_and_other_crates_are_never_local() {
    let mut ws = workspace(&[
        source("src/lib.rs", "pub mod fs;\npub mod store;\n"),
        source(
            "src/fs.rs",
            "use crate::store::Store;\npub fn read() -> u8 {\n    Store::load()\n}\n",
        ),
        source(
            "src/store.rs",
            "use std::fs;\npub struct Store;\nimpl Store {\n    pub fn load() -> u8 {\n        fs::read();\n        serde::read()\n    }\n}\n",
        ),
        source(
            "tests/it.rs",
            "use my_crate::store::Store;\n#[test]\nfn loads() {\n    Store::load();\n}\n",
        ),
    ]);
    let store = "fn:src/store.rs::Store::load";
    let test = "fn:tests/it.rs::loads";
    let g = KnowledgeGraph::build(ws.clone());
    assert!(
        !has_call(&g, test, store),
        "the name of the crate is not known"
    );
    ws.roots.crates = vec![(String::new(), "my_crate".to_string())];
    let g = KnowledgeGraph::build(ws);
    assert!(has_call(&g, "fn:src/fs.rs::read", store));
    assert!(
        !has_call(&g, store, "fn:src/fs.rs::read"),
        "std::fs is not src/fs.rs"
    );
    assert!(file_cycles(&g).is_empty(), "{:?}", file_cycles(&g));
    assert!(has_call(&g, test, store));
}

#[test]
fn test_super_in_an_inline_module_is_the_file() {
    let g = graph_from(&[
        ("src/a.rs", "pub fn go() {}\n"),
        (
            "src/a/b.rs",
            "pub fn go() {}\nfn up() {\n    super::go();\n}\nmod tests {\n    fn here() {\n        super::go();\n    }\n    fn up_two() {\n        super::super::go();\n    }\n}\n",
        ),
        ("src/lib.rs", "mod a;\n"),
    ]);
    let (parent, own) = ("fn:src/a.rs::go", "fn:src/a/b.rs::go");
    assert!(has_call(&g, "fn:src/a/b.rs::up", parent));
    assert!(has_call(&g, "fn:src/a/b.rs::here", own));
    assert!(has_call(&g, "fn:src/a/b.rs::up_two", parent));
}

#[test]
fn test_self_in_a_rust_trait_calls_the_trait() {
    let g = graph_from(&[(
        "src/lib.rs",
        "pub trait Api {\n    fn pools(&self) -> u8 {\n        self.pools_and_skipped()\n    }\n    fn pools_and_skipped(&self) -> u8 {\n        1\n    }\n}\n",
    )]);
    assert!(has_call(
        &g,
        "fn:src/lib.rs::pools",
        "fn:src/lib.rs::pools_and_skipped"
    ));
}

#[test]
fn test_go_imports_follow_the_module_path() {
    let files = [
        (
            "http/server.go",
            "package http\nimport \"example.com/app/store\"\nfunc Get() { store.Open() }\n",
        ),
        (
            "store/db.go",
            "package store\nimport \"net/http\"\nfunc Open() { http.Get() }\n",
        ),
    ];
    let extracts: Vec<FileExtract> = files.iter().map(|(p, t)| source(p, t)).collect();
    let mut ws = workspace(&extracts);
    ws.roots.go_modules = vec![(String::new(), "example.com/app".to_string())];
    let g = KnowledgeGraph::build(ws);
    assert!(has_call(
        &g,
        "fn:http/server.go::Get",
        "fn:store/db.go::Open"
    ));
    assert!(!has_call(
        &g,
        "fn:store/db.go::Open",
        "fn:http/server.go::Get"
    ));
    assert!(file_cycles(&g).is_empty(), "{:?}", file_cycles(&g));
}

#[test]
fn test_names_of_crates_and_modules_are_read_from_the_manifests() {
    let dir = temp_tree(
        "manifests",
        &[
            ("a/Cargo.toml", "[package]\nname = \"my-crate\"\n"),
            ("a/src/lib.rs", "pub fn x() {}\n"),
            ("b/go.mod", "module example.com/b\n\ngo 1.22\n"),
            ("b/x.go", "package b\n"),
        ],
    );
    let roots = crate::scanner::scan_sources(&dir).roots;
    let pair = |a: &str, b: &str| vec![(a.to_string(), b.to_string())];
    assert_eq!(roots.crates, pair("a", "my_crate"));
    assert_eq!(roots.go_modules, pair("b", "example.com/b"));
    let _ = fs::remove_dir_all(&dir);
}

// The gate looks at every symbol, at any distance from a test.

/// `covered` helpers used five times and tested, then `naked`, used four times.
fn crowded(covered: usize, naked: bool) -> String {
    let mut src = String::new();
    let mut test = String::from("def test_all():\n");
    for i in 0..covered {
        src.push_str(&format!("def covered_{i}():\n    return 1\n\n"));
        for j in 0..5 {
            src.push_str(&format!("def c_{i}_{j}():\n    return covered_{i}()\n\n"));
            test.push_str(&format!("    c_{i}_{j}()\n"));
        }
    }
    if naked {
        src.push_str("def naked():\n    return 1\n\n");
        for j in 0..4 {
            src.push_str(&format!("def n_{j}():\n    return naked()\n\n"));
        }
    }
    src + &test
}

#[test]
fn test_the_gate_and_diff_see_a_hotspot_that_is_not_among_the_first() {
    let before = graph_from(&[("m.py", &crowded(60, false))]);
    let after = graph_from(&[("m.py", &crowded(60, true))]);
    assert!(before.check_gate(0, 3).passed);
    let rep = after.check_gate(0, 3);
    assert!(!rep.passed);
    assert_eq!(rep.uncovered_hotspots.len(), 1);
    let diff = after.diff_against(&before);
    assert_eq!(diff.new_uncovered_hotspots, ["fn:m.py::naked"]);
    assert_eq!(diff_verdict(&diff, &stats_with(1, &[])), "FAIL");
    assert!(format_diff(&diff, &stats_with(1, &[])).contains("! NEW UNCOVERED HOTSPOT"));
}

#[test]
fn test_a_test_far_away_still_covers() {
    let mut src = String::from("def k0():\n    return 1\n\n");
    for i in 1..12 {
        src.push_str(&format!("def k{i}():\n    return k{}()\n\n", i - 1));
    }
    src.push_str("def u1():\n    return k0()\n\ndef u2():\n    return k0()\n\n");
    src.push_str("def test_k():\n    k11()\n");
    let g = graph_from(&[("m.py", &src)]);
    assert!(g.check_gate(0, 3).passed, "12 calls away is still a test");
    let verdict = |depth| format_blast(&g, "k0", depth).unwrap();
    assert!(verdict(5).contains("verdict: COVERED_BEYOND_DEPTH"));
    assert!(verdict(12).contains("verdict: COVERED\n"));
    assert!(format_hotspots(&g, 20).contains("tests:0 within 6 hops, reached from farther"));
}

#[test]
fn test_an_import_is_not_a_use() {
    // A type that three files import and nobody calls has no uncovered use.
    let user = "from types_ import Row\n\ndef f(r: Row):\n    return r\n";
    let g = graph_from(&[
        ("types_.py", "class Row:\n    pass\n"),
        ("a.py", user),
        ("b.py", user),
        ("c.py", user),
    ]);
    assert!(g.check_gate(0, 3).uncovered_hotspots.is_empty());
}

// Sanitizer and SQL.

#[test]
fn test_rust_lifetimes_do_not_open_a_char_literal() {
    let src = "impl Display for X {\n    fn fmt(&self, f: &mut Formatter<'_>) -> R {\n        write(f, '{')\n    }\n}\npub fn caller<'a>(x: &'a str) {\n    callee('\\'')\n}\npub fn callee(c: char) {}\n";
    let g = graph_from(&[("src/a.rs", src)]);
    assert!(has_call(&g, "fn:src/a.rs::caller", "fn:src/a.rs::callee"));
    let fmt = &g.nodes[find_idx(&g, "fn:src/a.rs::X::fmt").unwrap()];
    assert_eq!((fmt.line, fmt.end_line), (2, 4));
}

#[test]
fn test_quoted_sql_names_and_keys_added_later() {
    let g = graph_from(&[(
        "schema.sql",
        "CREATE TABLE \"public\".\"users\" (id int);\nCREATE TABLE [dbo].[Orders] (uid int REFERENCES \"public\".\"users\"(id));\nCREATE TABLE `items` (id int);\nALTER TABLE ONLY public.items\n  ADD FOREIGN KEY (id) REFERENCES parts(id);\n",
    )]);
    assert!(linked(&g, "table:orders", "table:users"));
    assert!(linked(&g, "table:items", "table:parts"));
    assert!(!linked(&g, "table:orders", "table:parts"));
    let tables = g.nodes.iter().filter(|n| n.kind.as_str() == "table");
    assert_eq!(tables.count(), 4);
}

#[test]
fn test_a_patched_name_is_no_endpoint_and_every_variable_of_a_line_counts() {
    let g = graph_from(&[
        (
            "tests/test_x.py",
            "@mock.patch(\"app.db\")\ndef test_it(db):\n    pass\n\n@mock.patch(TARGET)\ndef test_two(db):\n    pass\n",
        ),
        ("app.py", "@app.patch(\"/u\")\ndef edit():\n    return 1\n"),
        (
            "e.js",
            "export function cfg() {\n  return process.env.FIRST || process.env.SECOND;\n}\n",
        ),
    ]);
    let endpoints = g.nodes.iter().filter(|n| n.kind.as_str() == "endpoint");
    assert_eq!(endpoints.count(), 1);
    assert!(linked(&g, "fn:e.js::cfg", "env:FIRST"));
    assert!(linked(&g, "fn:e.js::cfg", "env:SECOND"));
}

#[test]
fn test_a_name_of_the_language_counts_where_it_is_declared() {
    let src = "def insert(x):\n    return x\n\ndef q():\n    return insert(1)\n\ndef r():\n    return q()\n";
    let g = graph_from(&[("m.py", src)]);
    assert!(has_call(&g, "fn:m.py::q", "fn:m.py::insert"));
    assert!(has_call(&g, "fn:m.py::r", "fn:m.py::q"));
}

// Answers.

#[test]
fn test_an_ambiguous_name_names_the_others() {
    let g = graph_from(&[
        (
            "a.py",
            "def delete():\n    return 1\n\ndef u():\n    return delete()\n",
        ),
        ("b.py", "def delete():\n    return 2\n"),
    ]);
    let blast = format_blast(&g, "delete", 5).unwrap();
    assert!(
        blast.contains("also matches 1 other symbols: fn:b.py::delete"),
        "{blast}"
    );
    assert!(!format_blast(&g, "fn:b.py::delete", 5)
        .unwrap()
        .contains("AMBIGUOUS"));
    assert!(path_text(&g, "u", "delete").contains("AMBIGUOUS"));
    assert!(format_blast(&g, "nothere", 5).is_err());
    assert!(format_path(&g, "u", "nothere").is_err());
    assert!(format_symbol(&g, "nothere").is_err());
}

#[test]
fn test_mcp_ids_come_back_as_they_were_sent() {
    for id in [
        "12345678901234567890",
        "1.50",
        "-0",
        "1e3",
        "\"a\\u00e9\\ud800\"",
        "null",
    ] {
        let req = format!("{{\"id\": {id} ,\"method\":\"ping\"}}");
        let expected = format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}");
        assert_eq!(
            handle_mcp_request(&req, Path::new(".")),
            Some(expected),
            "{id}"
        );
    }
    for bad in [
        "{\"id\":01,\"method\":\"ping\"}",
        "{\"id\":1.,\"method\":\"ping\"}",
        "{\"id\":\"\\q\",\"method\":\"ping\"}",
    ] {
        let answer = handle_mcp_request(bad, Path::new(".")).unwrap();
        assert!(answer.contains("-32700"), "{answer}");
    }
}

#[test]
fn test_mcp_refuses_arguments_it_would_not_use() {
    let dir = temp_tree("mcp-arguments", &[("a.py", "def f():\n    pass\n")]);
    let ask = |tool: &str, arguments: &str| {
        let line = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments}}}}}"#
        );
        handle_mcp_request(&line, &dir).unwrap()
    };
    for (tool, arguments, named) in [
        ("graph_report", r#"{"path":123}"#, "path"),
        ("graph_report", r#"{"pth":"."}"#, "pth"),
        ("graph_report", "[1]", "Arguments"),
        ("graph_check", r#"{"strict":"yes"}"#, "strict"),
        (
            "graph_blast_radius",
            r#"{"target":"f","depth":"9"}"#,
            "depth",
        ),
        (
            "graph_blast_radius",
            r#"{"target":"f","depth":1.5}"#,
            "depth",
        ),
        ("graph_blast_radius", r#"{"depth":2}"#, "target"),
        ("graph_symbol", r#"{"query":["f"]}"#, "query"),
    ] {
        let answer = ask(tool, arguments);
        assert!(answer.contains("\"isError\":true"), "{arguments}: {answer}");
        assert!(answer.contains(named), "{arguments}: {answer}");
        assert!(!answer.contains("verdict"), "{arguments}: {answer}");
    }
    let good = ask(
        "graph_blast_radius",
        r#"{"target":"f","depth":2,"path":"."}"#,
    );
    assert!(good.contains("\"isError\":false"), "{good}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_mcp_answers_a_line_that_is_no_request() {
    for line in [
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
        "42",
        "\"ping\"",
        r#"{"jsonrpc":"2.0","id":1}"#,
    ] {
        let answer = handle_mcp_request(line, Path::new(".")).unwrap_or_default();
        assert!(answer.contains("-32600"), "{line}: {answer}");
    }
}

#[test]
fn test_mcp_serves_the_next_line_after_one_it_cannot_read() {
    let ping = |id: u8| format!("{{\"id\":{id},\"method\":\"ping\"}}\n").into_bytes();
    let mut input = ping(1);
    input.extend(b"\xff\xfe\n");
    input.extend(ping(2));
    input.extend(vec![b'['; 5 * 1024 * 1024]);
    input.push(b'\n');
    input.extend(ping(3));
    let mut output = Vec::new();
    crate::mcp::serve(&mut &input[..], &mut output, Path::new(".")).unwrap();
    let output = String::from_utf8(output).unwrap();
    let lines: Vec<&str> = output.lines().collect();
    assert_eq!(lines.len(), 5, "{output}");
    assert!(lines[0].contains("\"id\":1,\"result\""));
    assert!(lines[1].contains("\"id\":null") && lines[1].contains("-32700"));
    assert!(lines[2].contains("\"id\":2,\"result\""));
    assert!(lines[3].contains("too large"));
    assert!(lines[4].contains("\"id\":3,\"result\""));
}

#[test]
fn test_mcp_says_when_a_target_does_not_exist() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let call = |name: &str, args: &str| {
        let req = format!(
            r#"{{"id":1,"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#
        );
        handle_mcp_request(&req, &src).expect("response")
    };
    for (name, args) in [
        ("graph_blast_radius", r#"{"target":"no_such_symbol"}"#),
        ("graph_path", r#"{"from":"main","to":"no_such_symbol"}"#),
        ("graph_symbol", r#"{"query":"no_such_symbol"}"#),
        ("graph_symbol", "{}"),
        ("no_such_tool", "{}"),
    ] {
        let answer = call(name, args);
        assert!(answer.contains("\"isError\":true"), "{name}: {answer}");
    }
    let found = call("graph_dead_code", "{}");
    assert!(found.contains("\"isError\":false"), "{found}");
}

#[test]
fn test_names_cannot_write_to_the_terminal() {
    assert_eq!(
        printable("a\u{1b}[31m\n\u{202e}é"),
        "a\\u{1b}[31m\\n\\u{202e}é"
    );
    let ext = extract_file(
        "q.py",
        Language::Python,
        "@app.get('/a\u{1b}[2J')\ndef f():\n    db('SELECT a FROM \"x\u{1b}[2Jy\"')\n",
    );
    let hidden = |s: &str| s.chars().any(char::is_control);
    let table = "table:x\\u{1b}[2jy";
    assert!(ext.edges.iter().any(|e| e.to_target == table), "{ext:?}");
    assert!(
        ext.nodes.iter().any(|n| n.id.starts_with("endpoint:")),
        "{ext:?}"
    );
    assert!(!ext.nodes.iter().any(|n| hidden(&n.id) || hidden(&n.name)));
    assert!(!ext.edges.iter().any(|e| hidden(&e.to_target)));
}
