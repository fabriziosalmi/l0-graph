# Changelog

## 0.3.0

An adversarial audit found repositories that exhausted memory, and answers that were wrong or silent about what they had not seen. Verdicts of `check` and `diff` can change on the same code: read the sections below before updating a gate.

### Changed

- `check` and `diff` evaluate every symbol, not only the top 50 hotspots, and look for tests at any distance. A repository can show uncovered hotspots that were not listed before.
- An uncovered hotspot needs three uses. Imports alone no longer count as uses.
- Imports are resolved on the real module path for Python, TS/JS, Rust and Go, and the same table decides qualified calls. A name of the standard library or of a third-party package is no longer linked to a local file or symbol with the same name.
- `symbol`, `blast` and `path` exit `1` when the target is not found, and name the other symbols that match on an `AMBIGUOUS` line. Over MCP a target that is not found sets `isError`.
- `blast` answers `COVERED_BEYOND_DEPTH` when the only tests are farther than `--depth`.
- The cache and baseline format changed. `diff` on a baseline of another format says so and exits `2`: run `save-baseline` again.
- Nothing parsed, or more source files missing than read in full, is `INCONCLUSIVE` (exit `3`) for `check` and `diff`. A file that was read in part counts as missing.
- Declarations of one file that share a name are separate symbols: `onClick@Safe` and `onClick@Pay`, `run@a` and `run@b`. Only the first one used to be in the graph, with the calls of all, so a function could be `COVERED` by the test of another. Identifiers without a collision are the same as before.
- `check --quiet` prints the verdict and the counts when the gate passes but source files are missing from the graph.
- MCP tools refuse unknown arguments and values of the wrong type instead of ignoring them. A batch, or a line that is not a request, is answered with `-32600`.
- In Rust a function is no longer a test because its name begins with `test_`, and `#[cfg(any(test, feature = "x"))]` no longer marks production code as a test.

### Added

- `.cjs`, `.mts` and `.cts` files.
- A `SKIPPED` line, and `skipped` in `--json`, for files that are too large, not UTF-8, unreadable or over a budget, and for the manifests over a limit. `diff` and `save-baseline` print the `NOT PARSED` and `SKIPPED` lines too.
- Jest and Vitest test files, whose calls sit in callbacks, count as tests through what they call.

### Fixed

- A pattern of `.gitignore` with a leading or middle `/` is compared with the path from the root: `/server` no longer hides `cmd/server`. Negations (`!`) are honoured.
- Functions written as values over several lines are in the graph: arrow functions with parameters, return types or generics on their own lines, `function` expressions, and those wrapped in a call such as `useCallback(`. So are Python classes and Rust `impl` blocks with a head of several lines.
- Go calls outside functions (`var db = store.Open()`) belong to the file.
- A nested Python class no longer ends the class around it.
- `import ... from "."` is the index of the directory, not the importing file.
- A byte order mark no longer hides the first line of a file.
- An import statement of more than 200 lines is read to its end. One over 10,000 lines or 512 KiB is cut, and the file is counted as `SKIPPED`.
- An apostrophe in JSX text (`Don't`) no longer hides the rest of the line.
- Time and memory are bounded on hostile files and repositories (see SECURITY.md). Imports are resolved through maps: thousands of manifests, files in one Go package or re-exports no longer multiply the time of every import.
- `.gitignore`, manifests, cache and baseline are read only when they are regular files within a size limit.
- A closed output pipe, an argument that is not UTF-8 or an MCP line that is not UTF-8 no longer aborts the process. MCP request ids come back verbatim.
- Control characters in names are escaped before they are printed.
- Rust lifetimes are no longer read as character literals.
- Quoted and schema-qualified SQL names, and foreign keys of `ALTER TABLE`, belong to the right table.
- `@mock.patch` is not an HTTP endpoint, and every `process.env` variable of a line is recorded.
