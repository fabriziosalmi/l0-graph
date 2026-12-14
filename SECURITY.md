# Security Policy

## Supported Versions

Only the latest `0.3.x` release series on the `main` branch receives security updates.

| Version | Supported |
| :--- | :--- |
| `0.3.x` | Yes |
| `< 0.3.0` | No |

## Threat Model and Resource Bounds

`l0-graph` is a local static analysis CLI and Model Context Protocol (MCP) server over `stdio`. It parses untrusted source repositories without executing target code. The release profile aborts on panic, so any panic or stack overflow ends the CLI run or the MCP server session.

A hostile repository must not be able to exhaust memory, block a run, write outside its own files or hide what was not analysed. The bounds below are constants in the source. Source files and graph data left out because of a bound are counted on the `SKIPPED` line of every answer and in `--json`. A `.gitignore` or a manifest over its bound is not used: more files are analysed, not fewer. Imports through that manifest stay external, and it is counted as `manifest-unused`.

| Bound | Value | Constant |
| :--- | ---: | :--- |
| Size of a source file, also when the file is the root | 2 MB | `MAX_FILE_BYTES` |
| Source files per run | 25,000 | `MAX_FILES` |
| Directory depth | 64 | `MAX_DIR_DEPTH` |
| Source read per run | 1 GiB | `MAX_RUN_BYTES` |
| Graph data extracted from one file | 16 MiB | `MAX_FILE_WEIGHT` |
| Graph data extracted in one run | 256 MiB | `MAX_RUN_WEIGHT` |
| Edges in the graph | 4,000,000 | `MAX_EDGES` |
| Enclosing functions a line is attributed to | 8 | `MAX_OWNERS` |
| One import statement | 10,000 lines, 512 KiB | `MAX_IMPORT_LINES`, `MAX_IMPORT_BYTES` |
| Names in one Rust `use` | 10,000 | `MAX_USE_NAMES` |
| Signatures read in one file | 8 MiB | `SIGNATURE_BUDGET` |
| `Cargo.toml` and `go.mod` files used | 2,000 | `MAX_MANIFESTS` |
| `.gitignore`, `Cargo.toml` and `go.mod` | 1 MiB | `MAX_CONFIG_BYTES` |
| Cache or baseline file | 256 MiB | `MAX_CACHE_BYTES` |
| MCP request line | 4 MiB | `MAX_REQUEST_BYTES` |
| JSON nesting in a request | 64 | `MAX_JSON_DEPTH` |

Braces, Python blocks and string literals are matched in one pass per file, and an import is looked up in maps, not in the list of the files, crates or modules. Cycle detection uses an explicit stack and import resolution is not recursive, so long chains in the input cannot overflow the thread stack.

Measured with version 0.3.0 on an Apple M4 Pro, on inputs written to be as expensive as possible:

| Input | Worst time | Worst peak memory |
| :--- | ---: | ---: |
| One file of up to 2 MB, 111 patterns, `report` and `check` | 0.2 s | 103 MiB |
| 1 to 70 hostile files of up to 2 MB, or 25,500 small files, `report` and `check` | 5.1 s | 537 MiB |
| 2,000 `Cargo.toml` and 36 files of imports from those crates through a chain of 12 `pub use` | 1.8 s | 223 MiB |
| Six other repositories made of imports: 2,000 `go.mod`, a Go package of 20,000 files, names behind `*` imports | 3.4 s | 449 MiB |
| `diff` of a hostile repository against a baseline of the same size | 5.3 s | 808 MiB |
| 520 hostile files of 2 MB, cut at 1 GiB of source | 59 s | 737 MiB |

Time grows with the amount of source, not faster. These are observations, not guarantees: plan for about 900 MiB per run, and set a time limit where untrusted repositories are analysed unattended.

Files that are read:

- Symbolic links are never followed during the walk. Source files, `.gitignore`, manifests, cache and baseline are read only when they are regular files, so a link, a FIFO or a device planted in a repository is not opened.
- Control characters in names taken from a repository are escaped before they are printed, so a file name cannot send commands to the terminal.
- An MCP request that is too long, not UTF-8 or not valid JSON gets an error, and the server goes on.
- The sanitizer is covered by a deterministic fuzz test: it never panics and never changes the line count.

Cache and baseline files:

- The incremental cache lives in a per-user directory (`$XDG_CACHE_HOME/l0-graph`, else `$HOME/.cache/l0-graph`) created with mode `0700`. The shared temp directory is used only when neither variable is set.
- Cache entries are tagged with the build identity (version and a hash of the executable); entries from another build are ignored.
- Cache and baseline writes create a fresh temp file with `create_new` (mode `0600`) and replace the target with an atomic `rename`, so a symlink planted at the temp path or at `.l0-graph.baseline` is never written through.

Out of scope: the MCP server analyses any path that its client names, with the rights of the user who started it. It returns names and locations, not file contents.

## Reporting a Vulnerability

Please report security vulnerabilities privately through [GitHub Private Vulnerability Reporting](https://github.com/fabriziosalmi/l0-graph/security/advisories/new).

Do not open public issues or pull requests for suspected security vulnerabilities until a fix has been released. We aim to acknowledge reports within 48 hours and provide a remediation plan or patch within 7 days.
