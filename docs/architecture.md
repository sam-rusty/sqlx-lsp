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
│                                               │                        │
│                                      in-memory catalog                │
│                                               │                        │
│                                  PostgreSQL via DATABASE_URL           │
└────────────────────────────────────────────────────────────────────────┘
```

## Why three crates?

`sqlx-lsp-core` owns all behavior that is not LSP-specific. Its inputs and
outputs are plain Rust types, so parsing, completion, schema discovery, query
scope, and highlighting can be tested without an editor.

`sqlx-lsp` translates LSP positions and requests into core calls. It keeps open
documents, publishes capabilities, and turns schema refresh into a standard LSP
code action and command.

`editors/zed` is a WebAssembly adapter. It locates the native `sqlx-lsp`
executable and forwards initialization/workspace settings. It must not parse
Rust, parse SQL, or connect to PostgreSQL.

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
PostgreSQL parser alone is therefore insufficient. The engine uses a resilient
lexer plus clause/scope analysis, organized as a pipeline inside
`sqlx-lsp-core/src/completion/`:

- `context.rs` — where the cursor is: parenthesis nesting, a clause state
  machine (`SELECT` list, `FROM`, `WHERE`, `INSERT` column list, `SET`,
  `RETURNING`, `ON CONFLICT`, `USING`, casts, literals, quoted identifiers),
  and multi-word keyword continuations (`GROUP` → `BY`).
- `scope.rs` — which relations are visible: FROM/JOIN parsing, DML targets,
  CTE registration (including explicit column lists), derived-table output
  inference, correlated-subquery nesting, and UNION-arm isolation.
- `items.rs` — suggestion construction with per-clause keyword tables, so only
  grammatical keywords are offered at each position.
- `literals.rs` — enum value completion inside string literals and at
  unquoted value positions, resolved through comparisons, `IN` lists,
  `BETWEEN`, `INSERT ... VALUES` positions, and `::type` casts.
- `ranking.rs` — priority ordering and deduplication.

Adding another SQL dialect later means swapping the keyword/function/type
tables and the lexer; the context and scope layers operate on tokens only.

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

## Database boundary

The language server uses PostgreSQL only to discover schemas, relations, and
columns for completion. It does not expose a command or code action that runs
embedded SQL, and it does not create parameter or result documents.
