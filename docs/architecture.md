# Architecture

## System boundary

```text
┌──────────────────────────────── editor ────────────────────────────────┐
│ Rust buffer                                                            │
│   └─ Zed adapter / another editor's generic LSP client                 │
└───────────────────────────────┬────────────────────────────────────────┘
                                │ standard LSP over stdio
┌───────────────────────────────▼────────────────────────────────────────┐
│ sqlx-lsp                                                               │
│   document store ── macro detector ── Rust↔SQL source projection       │
│                                      │                                 │
│                            resilient SQL analysis                       │
│                           ┌──────────┴──────────┐                       │
│                     semantic tokens       completions                  │
│                           │                   │                        │
│                    query execution     in-memory catalog                │
│                           └──────────┬────────┘                        │
│                                  PostgreSQL via DATABASE_URL           │
└────────────────────────────────────────────────────────────────────────┘
```

## Why three crates?

`sqlx-lsp-core` owns all behavior that is not LSP-specific. Its inputs and
outputs are plain Rust types, so parsing, completion, schema discovery, query
classification, and result rendering can be tested without an editor.

`sqlx-lsp` translates LSP positions and requests into core calls. It keeps open
documents, publishes capabilities, and turns refresh/execute operations into
standard LSP code actions and commands.

`editors/zed` is a WebAssembly adapter. It locates the native `sqlx-lsp`
executable and forwards initialization/workspace settings. It must not parse
Rust, parse SQL, connect to PostgreSQL, or format query results.

## Position projection

LSP completion arrives at a position in the Rust document, while SQL analysis
operates on decoded SQL. Each detected string therefore produces a projection:

```text
Rust source bytes:  "SELECT\n * FROM users"
                         └──┬──┘
Decoded SQL bytes:   SELECT⏎ * FROM users
```

Raw strings are mostly an identity mapping after their delimiters. Ordinary
strings need an offset map because an escape such as `\n` occupies two Rust
bytes but one decoded SQL byte. The projection stores only escape and multibyte
discontinuities, so ordinary ASCII SQL—including large raw strings—does not
allocate a pair of per-byte lookup tables. The same sparse projection is used
in reverse when SQL token ranges become LSP semantic-token ranges.

## Incomplete SQL

Completion is requested while a query is syntactically incomplete. A strict
PostgreSQL parser alone is therefore insufficient. The MVP uses a resilient
lexer plus clause/scope analysis to recover relations and aliases even from
partial `SELECT`, `FROM`, `JOIN`, `WHERE`, `GROUP BY`, and `ORDER BY` clauses.

## Schema lifecycle

The server resolves a connection URL in this order:

1. Explicit LSP initialization/workspace setting.
2. The server process's `DATABASE_URL`.
3. `DATABASE_URL` in `.env` at the workspace root.

It queries PostgreSQL directly and swaps a complete immutable catalog into an
in-memory cache. Completion never waits on a database round trip. Refresh builds
a new catalog before replacing the old one, so a failed refresh retains the last
usable catalog.

`.sqlx` metadata is intentionally ignored because it describes previously
prepared queries, not the entire live schema.

## Query execution safety

Execution is a separate core service from completion. Read-only statements are
limited to 500 rows by default and run inside a PostgreSQL `READ ONLY`
transaction. Parameter placeholders such as `$1` are rejected in the first
version with a clear message. `INSERT`, `UPDATE`, `DELETE`, `DROP`, `ALTER`, and
similar statements require an explicit editor confirmation through the standard
LSP message-request flow.

Results are rendered as text/Markdown by the core and opened or logged by the
LSP adapter. No Zed-specific result model is used, leaving room for a future
client to display the same structured result in a rich grid. Temporary result
files use private permissions on Unix and the adapter retains at most 20 of
them, avoiding an unbounded cache of database output.
