# l0-graph

Minimal, zero-dependency deterministic code and schema graph for AI coding agents and CI gates. Built in pure Rust (`std` only) as a single binary providing both a compact CLI and a Model Context Protocol (MCP) server over `stdio`.

## Overview

`l0-graph` parses source repositories into a directed property graph of files, types, functions, HTTP endpoints, SQL tables, and environment variables. It uses no LLM and no external parser: a character-level sanitizer blanks comments and string bodies (keeping the strings for SQL, route, and env-var inspection), then line-oriented extractors find declarations and call sites, and a resolver links call sites to definitions using imports, qualifiers, and file locality. The same input always produces the same graph.

Key properties:

- **Zero external dependencies**: `[dependencies]` in `Cargo.toml` is empty. The stripped release binary is about 870 KB (macOS arm64).
- **Cross-stack linking**: functions are linked to embedded SQL tables (`READS_TABLE`, `WRITES_TABLE`), SQL schemas to each other (`FOREIGN_KEY`), environment variables (`USES_ENV`), and Rust/Python HTTP route attributes or decorators (`Endpoint`).
- **Blast radius with test reachability**: reverse callers up to N hops, and whether any test function reaches the target (`COVERED`, `COVERED_BEYOND_DEPTH`, `UNCOVERED_HIGH_RISK`, `UNREFERENCED_OR_ENTRYPOINT`).
- **Topological diagnostics**: PageRank and degree coupling for hotspots, Tarjan SCC for file and call cycles, label propagation for communities, in-degree zero for unreferenced symbols.
- **Says what it did not see**: unparsed languages and skipped files are counted in every answer, and the gate does not pass when they are the larger part (`INCONCLUSIVE`).
- **Incremental cache outside the repository**: per-file FNV-1a hashes and extracts are stored under `$XDG_CACHE_HOME/l0-graph` or `$HOME/.cache/l0-graph`, so target working trees stay clean. Entries written by a different build are ignored.

## Supported Languages and Entities

| Language | Extensions | Extracted Nodes | Extracted Edges |
| :--- | :--- | :--- | :--- |
| Rust | `.rs` | `file`, `fn`, `struct` (also enums), `trait`, `endpoint`, `table`, `env` | `DEFINES`, `IMPORTS`, `CALLS`, `IMPLEMENTS`, `READS_TABLE`, `WRITES_TABLE`, `USES_ENV` |
| Python | `.py` | `file`, `fn`, `class`, `endpoint`, `table`, `env` | `DEFINES`, `IMPORTS`, `CALLS`, `IMPLEMENTS`, `READS_TABLE`, `WRITES_TABLE`, `USES_ENV` |
| TypeScript / JS | `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs` | `file`, `fn`, `class`, `interface`, `table`, `env` | `DEFINES`, `IMPORTS`, `CALLS`, `READS_TABLE`, `WRITES_TABLE`, `USES_ENV` |
| Go | `.go` | `file`, `fn`, `struct`, `interface`, `table`, `env` | `DEFINES`, `IMPORTS`, `CALLS`, `READS_TABLE`, `WRITES_TABLE`, `USES_ENV` |
| SQL | `.sql` | `file`, `table` | `DEFINES`, `FOREIGN_KEY` |

Tests are recognised by:

- Rust attributes: `#[test]` and the attributes that end in `::test` or `_test`, `#[rstest]`, `#[test_case]`, `#[bench]`, `#[quickcheck]`, and a `#[cfg(...)]` that holds only in a test build: `test` and `all(test, unix)`, not `any(test, feature = "x")` or `not(test)`;
- Python names, in any file: `test_*` functions and `Test*` classes;
- paths: a `tests/` or `__tests__/` directory at any level, `*_test.rs`, `*_test.py`, `*_test.go`, `test_*`, `tests.rs`, and for every TS/JS extension also `*.test.*`, `*.spec.*` and a `test/` directory. Everything in such a file is test code.

In Rust, Go and TS/JS a name alone makes no test: `testConnection` in `client.ts` and `TestConnection` in `client.go` are production code.

In Jest, Vitest and similar frameworks the calls sit in callbacks with no name, so they belong to the test file. A test file counts as a test through what it calls; importing a symbol alone does not cover it.

### Identifiers

A symbol is `fn:src/engine.rs::cache_dir`, or `fn:src/engine.rs::ScanStats::whole` for a method. When a file declares the same name more than once, each declaration keeps its own node: one that no function, module or class encloses keeps the plain identifier, and the others add what encloses them (`fn:app.ts::onClick@Pay`), then a number when that is the same too (`open#2`). Line numbers are not part of an identifier, so a baseline survives edits elsewhere in the file. A number follows the order in the file: another declaration with the same name and the same place, written before the others, moves it.

Overloads of a TypeScript function, types with one name in one scope and, in Python, every definition of a name in one scope (a property and its setter, the branches of an `if`) are one symbol.

### What is not in the graph

Two lines close every answer when they apply, and `--json` carries the same counts:

- `NOT PARSED` (`unparsed` in JSON): source files in languages without a parser (Swift, Java, Kotlin, C and C++, C#, Ruby, PHP and the rest of `UNPARSED_SOURCE_EXTS` in `src/scanner.rs`). Shell scripts, markup and configuration are not counted.
- `SKIPPED` (`skipped` in JSON): files in a supported language that were left out, or read only in part, with the reason: `over-2MB`, `not-utf8`, `unreadable`, `over-budget`, `over-file-cap`, `dir-too-deep`. `manifest-unused` counts the `Cargo.toml` and `go.mod` files over a limit: imports through them look external.

Left out on purpose, and not counted: dot-directories, build, vendor and dependency directories (`IGNORED_DIRS`), what the root `.gitignore` names (see Known limitations), symbolic links, and generated files (`*.min.js`, `*.bundle.js`, `*.d.ts`, `*.d.mts`, `*.d.cts`).

## Installation

```bash
cargo build --release
install -m 755 target/release/l0-graph ~/.cargo/bin/l0-graph
```

The minimum supported Rust version is 1.75 (checked in CI).

## CLI Usage

```text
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
```

`path` can be a directory or a single source file. Every subcommand except `mcp` accepts `--no-cache`, and arguments after `--` are positional even when they start with a dash.

An unknown option, an option of another subcommand, a missing or non-numeric value, or an extra argument is named on stderr and exits `2` before anything is scanned: a typo cannot turn the gate into a pass, and `check src tests` does not answer for `src` alone.

### Examples

Generate an architectural report on a repository:

```bash
l0-graph report /path/to/repo
```

Compute the transitive blast radius and test reachability of a SQL table or a function:

```bash
l0-graph blast table:memories /path/to/repo --depth 4
l0-graph blast extract_file .
```

Find the shortest call or dependency path between two symbols. When no directed path exists, the output says so and shows the undirected connection with backward steps drawn as `<--[KIND]--`:

```bash
l0-graph path main tarjan_scc .
```

A name can belong to more than one symbol. `symbol`, `blast` and `path` answer about one of them and name the others on an `AMBIGUOUS` line; pass a full id, such as `fn:src/engine.rs::cache_dir`, to choose.

Run as an architectural gate:

```bash
l0-graph check . --strict --quiet
```

`--quiet` prints nothing when the gate passes on a graph that has every source file. When something is `NOT PARSED` or `SKIPPED` the verdict and the counts are printed, also on a pass.

`check` fails when there are more cycles than `--max-cycles` (default 0), or when a symbol is an uncovered hotspot: at least `--min-in` uses (default 3) and no test that reaches it at any distance. A use is any edge except the definition itself and an import. Every symbol is evaluated. `--strict` also fails on unreferenced symbols.

On an existing codebase, gate only regressions: `save-baseline` writes `.l0-graph.baseline` in the repository root, and `diff` fails only for cycles or uncovered hotspots that are not in the baseline:

```bash
l0-graph save-baseline .
l0-graph diff .
```

A baseline written by another version can have another format. `diff` then says so and exits `2`; run `save-baseline` again.

### Exit codes

| Code | Meaning |
| ---: | :--- |
| `0` | Answered. For `check` and `diff`, the gate passes. |
| `1` | The gate fails, the symbol is not found, or a path cannot be read or written. |
| `2` | Unknown, misplaced or malformed option, extra argument, or a baseline that is missing, unusable or in another format. |
| `3` | `check` and `diff`, verdict `INCONCLUSIVE`: no source file was read in full, or more source files are missing from the graph, in whole or in part, than were read in full. A file read in part does not count as seen: what was left out can hold the cycle. A failure stays a failure, because what it names is real. |

## MCP Server Configuration

`l0-graph mcp [path]` runs a JSON-RPC 2.0 MCP server (protocol version `2024-11-05`) over `stdin`/`stdout` exposing 7 tools. Every tool accepts an optional `path`; a relative `path` is resolved against the server's root.

- `graph_report`: Compact architectural overview, hotspots, cycles, and communities.
- `graph_symbol`: Definition location, incoming callers, and outgoing callees.
- `graph_blast_radius`: Transitive callers up to depth N (1 to 32) and test reachability verdict.
- `graph_path`: Shortest call or dependency path between two nodes.
- `graph_cycles`: File import cycles and function call cycles via Tarjan SCC.
- `graph_dead_code`: Symbols with no incoming edge. Candidates only, see Accuracy.
- `graph_check`: Architectural gate evaluation (non-strict), `INCONCLUSIVE` when most source files are not in the graph.

A symbol that is not found, an argument that the tool does not have and a value of the wrong type (`"depth": "9"`) are returned with `isError: true`, and nothing is scanned for the last two. A line that is not valid JSON, not UTF-8, longer than 4 MiB or not a request gets a JSON-RPC error, and the server goes on with the next line. JSON-RPC batches are not supported and are answered with `-32600`.

Example MCP configuration:

```json
{
  "mcpServers": {
    "l0-graph": {
      "command": "l0-graph",
      "args": ["mcp"]
    }
  }
}
```

## Accuracy

There is no type inference and no full parser, so the graph is an approximation of the real one, in both directions: some edges are missing and some are wrong. Use it to decide where to look, and confirm with the code before acting.

How a call is linked:

- **Imports decide first.** Python modules, TS/JS relative paths and the `@/` and `~/` aliases, Rust `use` and `mod` paths with the crate names of every `Cargo.toml`, and Go import paths with the module of every `go.mod` are resolved to files of the repository. A name imported from the standard library or from a third-party package is never linked to a local symbol with the same name.
- **Plain calls** go to the imported symbol, or to a symbol of the same file or Go package. JS files without imports share the names of their directory, as scripts of one page do. When the file declares the name more than once, the call goes to the declaration in scope where the call is written; when one scope has several (`#[cfg(unix)]` and `#[cfg(windows)]`), it goes to each, up to 8, and to none when there are more.
- **Code outside functions** (Python, TS/JS and Go, such as `var db = store.Open()`) calls from the file.
- **Method calls** go to the method when the receiver is `self`, `this`, the Go receiver variable or a type. On any other variable the type is unknown: the call is linked by name, only to methods of the same file, of the same Go package or of an imported type, and only if few enough fit.

What this means for each answer:

- **Cycles between files** come from imports and calls that resolve to a file. In Rust, a module that re-exports an item of a child (`pub use child::*`) while the child uses the parent (`use super::...`) is reported as a cycle: the dependency is mutual, even if the compiler accepts it.
- **Call cycles** can be false when a method call on an untyped variable is linked to the caller's own method name, for example a wrapper `exec` that calls `channel.exec()`.
- **An uncovered hotspot** has no test that a static reading can connect to it. Code that tests exercise only over HTTP, in a subprocess, through `importlib`, or through untyped fixtures is listed too.
- **`dead` is not a dead-code detector.** Framework callbacks, trait and interface implementations, methods called through untyped variables, and names referenced from HTML or configuration all look unreferenced. Confirm every entry with a text search before deleting anything.

### Known limitations

Calls and references that are not seen:

- Expressions inside template literals (`${f()}`) and Python f-strings (`{f()}`): they are part of a string.
- JSX elements (`<Widget />`), decorators (`@decorate`), and functions passed by name without a call.
- Environment variables and SQL statements used outside a function, at module level.
- Calls whose name is a builtin of the language or a common builtin function, unless the file declares or imports that name. One-letter names follow the same rule.
- Rust `static` and `const` initialisers.
- A name that reaches its definition through more than eight re-exports, one file after the other.
- TS/JS class methods and object methods are not extracted as functions. Calls inside them belong to the file.

Links that can be wrong:

- A method call on an untyped variable or parameter can be linked to a method with the same name of the same file or of an imported type.
- A TS/JS variable whose value is made with a function, such as `const timer = setTimeout(() => ...)`, is taken for a function.
- A local variable or a parameter with the name of an imported module, declared on an earlier line, is taken for the module.

Parsing:

- JS regular expression literals are not recognised: a quote inside one hides the rest of that line, and a backtick hides everything up to the next backtick, including declarations.
- Text between JSX tags is read as code. An apostrophe in a word (`Don't`) is recognised; a double quote, or an apostrophe outside a word, hides the rest of that line, and a backtick hides everything up to the next backtick.
- Rust `#[path = "..."]` and path aliases of `tsconfig.json` are not read.
- Only the root `.gitignore` is read, and only plain names (`gen`, at any depth), paths from the root (`/gen`, `lib/gen`) and `*.ext` patterns, with a final `/` for directories and `!` to take back an earlier line. Other patterns, such as `docs/*.js`, `**` and `[a-z]`, ignore nothing, so more files are analysed, not fewer.
- The limits in [SECURITY.md](SECURITY.md) apply: very large or very dense files are read in part, and then counted as `SKIPPED`.

## Architecture

The codebase is a strict directed acyclic graph of modules, verified at test time by `test_self_architecture_draconian_gate` and in CI by `l0-graph check . --strict`:

| Module | Role |
| :--- | :--- |
| `src/model.rs` | Graph data structures, cache and baseline codec |
| `src/json.rs` | JSON parser and string escaper |
| `src/scanner.rs` | Directory walker, file and size caps, `.gitignore` and manifest reader, FNV-1a hash |
| `src/sanitize.rs` | Blanks comments and strings, keeps the string literals |
| `src/blocks.rs` | Matches braces and Python blocks in one pass |
| `src/homonyms.rs` | Tells apart the declarations of a file that share a name |
| `src/extract.rs` | Declarations, calls, imports, routes and SQL per language |
| `src/modules.rs` | Import paths to files, per language |
| `src/resolve.rs` | Names to symbols |
| `src/graph.rs` | Graph, PageRank, Tarjan SCC (iterative), label propagation, shortest path, blast radius, gate |
| `src/engine.rs` | Cache manager, run budgets, text and JSON output |
| `src/mcp.rs`, `src/main.rs` | MCP stdio server and CLI |

## Measured Performance

Version 0.3.0, Apple M4 Pro with 16 GB of memory, measured on 2026-12-14 on a machine in normal use. Median wall-clock time of 11 runs, including process start. Cold is `l0-graph report <repository> --no-cache`; warm is `l0-graph report <repository>` with the cache filled and no file changed. Peak is the maximum resident memory of a cold run, from `/usr/bin/time -l`.

| Repository | Commit | Files | Lines | Nodes | Edges | Cold | Warm | Peak |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| [l0-memory](https://github.com/fabriziosalmi/l0-memory) | `bdb87b7` | 27 | 8,975 | 409 | 1,168 | 9 ms | 6 ms | 5 MB |
| [caddy-waf](https://github.com/fabriziosalmi/caddy-waf) | `37088e8` | 93 | 21,356 | 777 | 2,017 | 20 ms | 9 ms | 6 MB |
| [proxxx](https://github.com/fabriziosalmi/proxxx) | `9c963b6` | 249 | 132,182 | 5,724 | 15,360 | 114 ms | 42 ms | 18 MB |
| [certmate](https://github.com/fabriziosalmi/certmate) | `522f762` | 1,006 | 259,883 | 16,833 | 42,450 | 260 ms | 111 ms | 45 MB |

Worst cases on hostile input are in [SECURITY.md](SECURITY.md).

## Security

See [SECURITY.md](SECURITY.md) for resource bounds, threat model, and coordinated vulnerability disclosure.

## License

MIT License. See [LICENSE](LICENSE).
