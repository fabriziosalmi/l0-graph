mod blocks;
mod engine;
mod extract;
mod graph;
mod homonyms;
mod json;
mod mcp;
mod model;
mod modules;
mod resolve;
mod sanitize;
mod scanner;

use std::env;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;

use engine::{
    build_or_load_graph, check_verdict, diff_verdict, format_blast, format_check,
    format_communities, format_cycles, format_dead, format_diff, format_footer, format_hotspots,
    format_path, format_report, format_symbol, load_baseline, save_baseline, write_graph_json,
    Answer, ScanStats, VERSION,
};
use graph::{KnowledgeGraph, HOTSPOT_MIN_IN};
use model::printable;
use scanner::validate_root;

const SWITCHES: &[&str] = &["--json", "--no-cache", "-q", "--quiet", "--strict"];
const NUMERIC_OPTIONS: &[&str] = &["--top", "--depth", "--max-cycles", "--min-in"];

const EXIT_OK: u8 = 0;
/// The gate failed, the target does not exist, or a path cannot be read or written.
const EXIT_FAIL: u8 = 1;
/// The command line or the baseline cannot be used: nothing was decided.
const EXIT_USAGE: u8 = 2;
/// Most of the repository is not in the graph: nothing is proven.
const EXIT_INCONCLUSIVE: u8 = 3;

/// Why a command ends without an answer: exit code and message.
type Stop = (u8, String);

/// Writes an answer. A reader that closes the pipe early (`| head`) has what it wanted,
/// so it changes neither the exit code nor the verdict.
fn emit(write: impl FnOnce(&mut dyn Write) -> io::Result<()>) -> Result<(), Stop> {
    let mut out = BufWriter::new(io::stdout().lock());
    match write(&mut out).and_then(|()| out.flush()) {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => {
            Err((EXIT_FAIL, format!("cannot write the answer: {e}")))
        }
        _ => Ok(()),
    }
}

fn emit_text(text: &str) -> Result<(), Stop> {
    emit(|out| out.write_all(text.as_bytes()))
}

/// `eprintln!` panics when nobody reads stderr.
fn complain(text: &str) {
    let _ = writeln!(io::stderr(), "{text}");
}

fn load_graph(root: &str, use_cache: bool) -> Result<(KnowledgeGraph, ScanStats), Stop> {
    let root = Path::new(root);
    validate_root(root).map_err(|e| (EXIT_FAIL, e))?;
    Ok(build_or_load_graph(root, use_cache))
}

fn verdict_code(verdict: &str) -> u8 {
    match verdict {
        "FAIL" => EXIT_FAIL,
        "INCONCLUSIVE" => EXIT_INCONCLUSIVE,
        _ => EXIT_OK,
    }
}

fn main() -> ExitCode {
    let mut args: Vec<String> = Vec::new();
    for arg in env::args_os().skip(1) {
        match arg.into_string() {
            Ok(arg) => args.push(arg),
            Err(arg) => {
                let shown = printable(&arg.to_string_lossy());
                complain(&format!(
                    "l0-graph error: argument '{shown}' is not valid UTF-8. Run `l0-graph --help` for usage."
                ));
                return ExitCode::from(EXIT_USAGE);
            }
        }
    }
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err((code, message)) => {
            complain(&format!("l0-graph error: {message}"));
            ExitCode::from(code)
        }
    }
}

fn run(args: &[String]) -> Result<u8, Stop> {
    // After `--` everything is positional, even when it starts with a dash.
    let options_end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let opts = &args[..options_end];
    let has = |names: &[&str]| opts.iter().any(|a| names.contains(&a.as_str()));
    if args.is_empty() || has(&["-h", "--help"]) {
        print_usage();
        return Ok(EXIT_OK);
    }
    if has(&["-V", "--version"]) {
        emit_text(&format!("l0-graph {VERSION}\n"))?;
        return Ok(EXIT_OK);
    }

    let positional: Vec<&str> = collect_positional(args);
    let cmd = positional.first().copied().unwrap_or("report");
    check_options(cmd, opts)
        .and_then(|()| check_arguments(cmd, &positional))
        .map_err(|e| (EXIT_USAGE, format!("{e}. Run `l0-graph --help` for usage.")))?;

    let cached = !has(&["--no-cache"]);
    let number = |flag: &str, default: usize| parse_flag_usize(opts, flag).unwrap_or(default);
    let top_n = number("--top", 10);
    let arg = |i: usize| positional.get(i).copied();
    let root = |i: usize| arg(i).unwrap_or(".");
    let needed = |i: usize, usage: &str| {
        arg(i).ok_or_else(|| (EXIT_USAGE, format!("Usage: l0-graph {usage}")))
    };
    let report = |root: &str| -> Result<u8, Stop> {
        let (graph, stats) = load_graph(root, cached)?;
        if has(&["--json"]) {
            emit(|out| write_graph_json(out, &graph, &stats))?;
        } else {
            emit_text(&format_report(&graph, &stats, top_n))?;
        }
        Ok(EXIT_OK)
    };
    let view = |format: &dyn Fn(&KnowledgeGraph) -> String| -> Result<u8, Stop> {
        let (graph, stats) = load_graph(root(1), cached)?;
        emit_text(&(format(&graph) + &format_footer(&stats)))?;
        Ok(EXIT_OK)
    };
    let ask = |root: &str, format: &dyn Fn(&KnowledgeGraph) -> Answer| -> Result<u8, Stop> {
        let (graph, stats) = load_graph(root, cached)?;
        let answer = format(&graph);
        let code = if answer.is_ok() { EXIT_OK } else { EXIT_FAIL };
        let (Ok(text) | Err(text)) = answer;
        emit_text(&(text + &format_footer(&stats)))?;
        Ok(code)
    };

    match cmd {
        "mcp" => {
            mcp::run_mcp_stdio(Path::new(root(1))).map_err(|e| (EXIT_FAIL, format!("mcp: {e}")))?;
            Ok(EXIT_OK)
        }
        "scan" | "report" => report(root(1)),
        "hotspots" => view(&|g| format_hotspots(g, top_n)),
        "cycles" => view(&format_cycles),
        "communities" => view(&|g| format_communities(g, top_n)),
        "dead" => view(&format_dead),
        "check" => {
            let strict = has(&["--strict"]);
            let (graph, stats) = load_graph(root(1), cached)?;
            let mut rep = graph.check_gate(
                number("--max-cycles", 0),
                number("--min-in", HOTSPOT_MIN_IN),
            );
            if strict && !rep.dead_symbols.is_empty() {
                rep.passed = false;
            }
            let quiet = has(&["-q", "--quiet"]);
            emit_text(&format_check(&rep, &graph, &stats, quiet, strict))?;
            Ok(verdict_code(check_verdict(&rep, &stats)))
        }
        "symbol" => {
            let query = needed(1, "symbol <query> [path]")?;
            ask(root(2), &|g| format_symbol(g, query))
        }
        "blast" => {
            let target = needed(1, "blast <symbol|table:|env:> [path] [--depth N]")?;
            ask(root(2), &|g| format_blast(g, target, number("--depth", 5)))
        }
        "path" => {
            let usage = "path <from> <to> [path]";
            let (from, to) = (needed(1, usage)?, needed(2, usage)?);
            ask(root(3), &|g| format_path(g, from, to))
        }
        "save-baseline" => {
            let root = Path::new(root(1));
            let (path, stats) = validate_root(root)
                .and_then(|()| save_baseline(root, cached))
                .map_err(|e| (EXIT_FAIL, e))?;
            emit_text(&format!(
                "Baseline saved to {} ({} files, {:.2}ms)\n{}",
                path.display(),
                stats.total_files,
                stats.elapsed_ms,
                format_footer(&stats)
            ))?;
            Ok(EXIT_OK)
        }
        "diff" => {
            validate_root(Path::new(root(1))).map_err(|e| (EXIT_FAIL, e))?;
            let baseline = load_baseline(Path::new(root(1))).map_err(|e| (EXIT_USAGE, e))?;
            let (graph, stats) = load_graph(root(1), cached)?;
            let diff = graph.diff_against(&baseline);
            emit_text(&format_diff(&diff, &stats))?;
            Ok(verdict_code(diff_verdict(&diff, &stats)))
        }
        path if Path::new(path).exists() => report(path),
        other => {
            print_usage();
            let other = printable(other);
            Err((EXIT_USAGE, format!("Unknown subcommand or path: {other}")))
        }
    }
}

fn print_usage() {
    complain(&format!(
        "l0-graph v{VERSION}: Minimal zero-dependency deterministic code & schema graph (CLI + MCP)

USAGE:
  l0-graph [report|scan] [path] [--top N] [--json] [--no-cache]
  l0-graph symbol <query> [path]
  l0-graph blast <symbol|table:name|env:VAR> [path] [--depth N]
  l0-graph path <from> <to> [path]
  l0-graph hotspots [path] [--top N]
  l0-graph cycles [path]
  l0-graph communities [path] [--top N]
  l0-graph dead [path]
  l0-graph check [path] [--max-cycles N] [--min-in N] [--strict] [--quiet|-q]
  l0-graph save-baseline [path]
  l0-graph diff [path]
  l0-graph mcp [path]

Every subcommand except mcp accepts --no-cache. Arguments after -- are positional.

EXIT CODES:
  0  answered; for check and diff, the gate passes
  1  the gate fails, the symbol is not found, or a path cannot be read or written
  2  unknown, misplaced or malformed option, extra argument, or a baseline that is missing
     or in another format
  3  check and diff: nothing was parsed, or more source files are missing than were parsed"
    ));
}

/// Rejects every option the run would otherwise ignore: a mistyped threshold or a
/// forgotten `check` must not turn the gate into a pass.
fn check_options(cmd: &str, opts: &[String]) -> Result<(), String> {
    let mut used = Vec::new();
    let mut rest = opts.iter();
    while let Some(arg) = rest.next() {
        if !arg.starts_with('-') {
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        if NUMERIC_OPTIONS.contains(&name) {
            let Some(value) = inline.or_else(|| rest.next().map(String::as_str)) else {
                return Err(format!("option '{name}' needs a number"));
            };
            if value.parse::<usize>().is_err() {
                return Err(format!("option '{name}' needs a number, got '{value}'"));
            }
        } else if inline.is_some() || !SWITCHES.contains(&name) {
            return Err(format!("unknown option '{arg}'"));
        }
        used.push(name);
    }

    let accepted: &[&str] = match cmd {
        "mcp" => &[],
        "symbol" | "path" | "cycles" | "dead" | "save-baseline" | "diff" => &["--no-cache"],
        "hotspots" | "communities" => &["--no-cache", "--top"],
        "blast" => &["--no-cache", "--depth"],
        "check" => &[
            "--no-cache",
            "--max-cycles",
            "--min-in",
            "--strict",
            "--quiet",
            "-q",
        ],
        // Neither a subcommand nor a path: the caller names that mistake instead.
        other if !matches!(other, "report" | "scan") && !Path::new(other).exists() => {
            return Ok(());
        }
        _ => &["--no-cache", "--top", "--json"],
    };
    match used.iter().find(|name| !accepted.contains(name)) {
        Some(name) => Err(format!("option '{name}' does not apply to '{cmd}'")),
        None => Ok(()),
    }
}

/// Rejects an argument the run would otherwise drop: `check src tests` must not
/// answer for `src` alone.
fn check_arguments(cmd: &str, positional: &[&str]) -> Result<(), String> {
    let most = match cmd {
        "symbol" | "blast" => 3,
        "path" => 4,
        "mcp" | "scan" | "report" | "hotspots" | "cycles" | "communities" | "dead" | "check"
        | "save-baseline" | "diff" => 2,
        // A bare path takes nothing else; main names a mistyped subcommand.
        other if Path::new(other).exists() => 1,
        _ => return Ok(()),
    };
    match positional.get(most) {
        Some(extra) => Err(format!("unexpected argument '{extra}' for '{cmd}'")),
        None => Ok(()),
    }
}

fn parse_flag_usize(args: &[String], flag: &str) -> Option<usize> {
    for (i, a) in args.iter().enumerate() {
        if a == flag {
            return args.get(i + 1).and_then(|v| v.parse::<usize>().ok());
        }
        if let Some(val) = a.strip_prefix(&format!("{flag}=")) {
            return val.parse::<usize>().ok();
        }
    }
    None
}

fn collect_positional(args: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut skip_next = false;
    let mut only_positional = false;
    for a in args {
        if only_positional {
            out.push(a.as_str());
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--" {
            only_positional = true;
            continue;
        }
        if NUMERIC_OPTIONS.contains(&a.as_str()) {
            skip_next = true;
            continue;
        }
        if a.starts_with('-') {
            continue;
        }
        out.push(a.as_str());
    }
    out
}

#[cfg(test)]
mod tests;
