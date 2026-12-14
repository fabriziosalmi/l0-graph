use std::io::{self, BufRead, Read, Write};
use std::path::Path;

use crate::engine::{
    build_or_load_graph, format_blast, format_check, format_cycles, format_dead, format_footer,
    format_path, format_report, format_symbol, VERSION,
};
use crate::graph::HOTSPOT_MIN_IN;
use crate::json::{json_escape, parse_json, raw_member, JsonValue};
use crate::model::printable;
use crate::scanner::validate_root;

/// Longest request line.
const MAX_REQUEST_BYTES: u64 = 4 * 1024 * 1024;

/// Each tool with the arguments it needs. All of them accept `path`.
const TOOLS: &[(&str, &[&str])] = &[
    ("graph_report", &[]),
    ("graph_symbol", &["query"]),
    ("graph_blast_radius", &["target"]),
    ("graph_path", &["from", "to"]),
    ("graph_cycles", &[]),
    ("graph_dead_code", &[]),
    ("graph_check", &[]),
];

/// Serves requests until the client closes one of the two streams.
pub fn run_mcp_stdio(default_root: &Path) -> io::Result<()> {
    match serve(&mut io::stdin().lock(), &mut io::stdout(), default_root) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// One answer per request line. A line that cannot be read gets an error, not silence,
/// and the next one is served.
pub fn serve(
    input: &mut dyn BufRead,
    output: &mut dyn Write,
    default_root: &Path,
) -> io::Result<()> {
    loop {
        let mut line = Vec::new();
        let read = (&mut *input)
            .take(MAX_REQUEST_BYTES)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        let response = if read as u64 == MAX_REQUEST_BYTES && !line.ends_with(b"\n") {
            skip_line(input)?;
            Some(format_error("null", -32600, "Request too large"))
        } else {
            match std::str::from_utf8(&line) {
                Ok(text) if text.trim().is_empty() => None,
                Ok(text) => handle_mcp_request(text.trim(), default_root),
                Err(_) => Some(format_error("null", -32700, "Parse error: not UTF-8")),
            }
        };
        if let Some(response) = response {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
    }
}

fn skip_line(input: &mut dyn BufRead) -> io::Result<()> {
    loop {
        let buffer = input.fill_buf()?;
        let (used, done) = match buffer.iter().position(|b| *b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buffer.len(), buffer.is_empty()),
        };
        input.consume(used);
        if done {
            return Ok(());
        }
    }
}

fn format_error(id: &str, code: i32, message: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":{code},\"message\":\"{message}\"}}}}"
    )
}

fn format_result(id: &str, result: &str) -> String {
    format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}")
}

pub fn handle_mcp_request(raw_json: &str, default_root: &Path) -> Option<String> {
    let Some(req) = parse_json(raw_json) else {
        return Some(format_error("null", -32700, "Parse error"));
    };
    let JsonValue::Object(_) = req else {
        let what = match req {
            JsonValue::Array(_) => "Invalid request: batches are not supported",
            _ => "Invalid request: not an object",
        };
        return Some(format_error("null", -32600, what));
    };
    // The identifier goes back as it came: a client matches it byte by byte, and a large
    // number does not survive a float.
    let id = match req.get("id") {
        Some(JsonValue::Number(_) | JsonValue::Str(_) | JsonValue::Null) => {
            raw_member(raw_json, "id")?
        }
        Some(_) => return Some(format_error("null", -32600, "Invalid request id")),
        // A notification, unless it names no method.
        None if req.get("method").and_then(JsonValue::as_str).is_some() => return None,
        None => "null".to_string(),
    };
    let Some(method) = req.get("method").and_then(JsonValue::as_str) else {
        return Some(format_error(&id, -32600, "Invalid request: no method"));
    };
    if method.starts_with("notifications/") {
        return None;
    }

    Some(match method {
        "initialize" => format_result(
            &id,
            &format!(
                "{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{\"tools\":{{}}}},\"serverInfo\":{{\"name\":\"l0-graph\",\"version\":\"{VERSION}\"}}}}"
            ),
        ),
        "ping" => format_result(&id, "{}"),
        "tools/list" => format_result(&id, &format!("{{\"tools\":{}}}", tools_schema_json())),
        "tools/call" => {
            let params = req.get("params");
            let name = params.and_then(|p| p.get("name"));
            let args = params.and_then(|p| p.get("arguments"));
            let answer = call_tool(
                name.and_then(JsonValue::as_str).unwrap_or_default(),
                args,
                default_root,
            );
            let is_error = answer.is_err();
            let (Ok(text) | Err(text)) = answer;
            format_result(
                &id,
                &format!(
                    "{{\"content\":[{{\"type\":\"text\",\"text\":\"{}\"}}],\"isError\":{is_error}}}",
                    json_escape(&text)
                ),
            )
        }
        _ => format_error(&id, -32601, "Method not found"),
    })
}

/// Rejects what the call would otherwise ignore: an answer about the root of the server is
/// wrong for a client that asked, in the wrong way, about something else.
fn check_arguments(tool: &str, args: Option<&JsonValue>) -> Result<(), String> {
    let Some((_, needed)) = TOOLS.iter().find(|(name, _)| *name == tool) else {
        return Err(format!("Unknown tool: {}", printable(tool)));
    };
    let members = match args {
        None | Some(JsonValue::Null) => return Ok(()),
        Some(JsonValue::Object(members)) => members,
        Some(_) => return Err("Arguments must be an object".to_string()),
    };
    for (name, value) in members {
        let expected = match name.as_str() {
            "depth" if tool == "graph_blast_radius" => {
                value.as_u64().is_none().then_some("a whole number")
            }
            name if name == "path" || needed.contains(&name) => {
                value.as_str().is_none().then_some("a string")
            }
            _ => return Err(format!("Unknown argument: {}", printable(name))),
        };
        if let Some(expected) = expected {
            return Err(format!("Argument {name} must be {expected}"));
        }
    }
    Ok(())
}

fn call_tool(tool: &str, args: Option<&JsonValue>, default_root: &Path) -> Result<String, String> {
    check_arguments(tool, args)?;
    let text = |name: &str| args.and_then(|a| a.get(name)).and_then(JsonValue::as_str);
    let needed =
        |name: &str| text(name).ok_or_else(|| format!("Missing required argument: {name}"));
    let (query, target, from, to) = match tool {
        "graph_symbol" => (needed("query")?, "", "", ""),
        "graph_blast_radius" => ("", needed("target")?, "", ""),
        "graph_path" => ("", "", needed("from")?, needed("to")?),
        _ => ("", "", "", ""),
    };

    // A relative `path` is resolved against the server's root, not against the working
    // directory the MCP client happened to launch the server from.
    let root = text("path").map_or(default_root.to_path_buf(), |p| default_root.join(p));
    validate_root(&root)?;
    let (graph, stats) = build_or_load_graph(&root, true);
    let footer = format_footer(&stats);
    let answer = match tool {
        // The report and the gate say what is missing in their own lines.
        "graph_report" => return Ok(format_report(&graph, &stats, 10)),
        "graph_check" => {
            let rep = graph.check_gate(0, HOTSPOT_MIN_IN);
            return Ok(format_check(&rep, &graph, &stats, false, false));
        }
        "graph_symbol" => format_symbol(&graph, query),
        "graph_blast_radius" => {
            let depth = args
                .and_then(|a| a.get("depth"))
                .and_then(JsonValue::as_u64)
                .unwrap_or(5);
            format_blast(&graph, target, depth.clamp(1, 32) as usize)
        }
        "graph_path" => format_path(&graph, from, to),
        "graph_cycles" => Ok(format_cycles(&graph)),
        _ => Ok(format_dead(&graph)),
    };
    match answer {
        Ok(text) => Ok(text + &footer),
        Err(text) => Err(text + &footer),
    }
}

fn tools_schema_json() -> &'static str {
    concat!(
        "[",
        "{\"name\":\"graph_report\",\"description\":\"Return compact deterministic architecture report (hotspots, cycles, communities, SQL/env links)\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\",\"description\":\"Optional repository root path\"}}}}",
        ",",
        "{\"name\":\"graph_symbol\",\"description\":\"Inspect symbol definition, callers, callees, and cross-boundary edges\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"query\":{\"type\":\"string\"},\"path\":{\"type\":\"string\"}},\"required\":[\"query\"]}}",
        ",",
        "{\"name\":\"graph_blast_radius\",\"description\":\"Compute transitive callers up to depth N and verify if any test covers the blast radius\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"target\":{\"type\":\"string\"},\"depth\":{\"type\":\"integer\"},\"path\":{\"type\":\"string\"}},\"required\":[\"target\"]}}",
        ",",
        "{\"name\":\"graph_path\",\"description\":\"Find shortest call/dependency path between two symbols, files, endpoints, or tables\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"from\":{\"type\":\"string\"},\"to\":{\"type\":\"string\"},\"path\":{\"type\":\"string\"}},\"required\":[\"from\",\"to\"]}}",
        ",",
        "{\"name\":\"graph_cycles\",\"description\":\"Detect file import cycles and function call cycles via Tarjan SCC\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"}}}}",
        ",",
        "{\"name\":\"graph_dead_code\",\"description\":\"List non-test symbols with no incoming edge (in-degree 0). Static candidates only, low precision on real code: framework callbacks, trait/interface implementations and dynamic calls are not seen. Confirm each with a text search before deleting anything.\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"}}}}",
        ",",
        "{\"name\":\"graph_check\",\"description\":\"Evaluate architectural gate (0 cycles, 0 uncovered hotspots)\",\"inputSchema\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"}}}}",
        "]"
    )
}
