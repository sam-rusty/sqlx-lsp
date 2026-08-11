# Development walkthrough

This guide follows one completion request through the system. It is the fastest
way to understand where a change belongs.

## 1. Zed starts the server

The manifest at `editors/zed/extension.toml` attaches `sqlx-lsp` to Rust. The
WASM adapter in `editors/zed/src/lib.rs` reads Zed's LSP settings, locates the
native binary, and returns its command line. It does no SQL work.

On initialization, the server records the workspace root and settings. After
the LSP handshake it resolves `DATABASE_URL`, connects to PostgreSQL, reads
namespaces/relations/columns from `pg_catalog`, and atomically publishes a new
catalog snapshot. A failed refresh leaves the last good snapshot in place.

## 2. Rust source becomes embedded SQL

When a Rust file opens, the server stores its full text. It then advertises LSP
incremental synchronization, so each edit arrives as one or more UTF-16 ranges.
The server applies those changes in protocol order and reparses the resulting
document. If the editor advertises semantic-token refresh support, the server
also asks it to pull updated highlighting immediately.

`RustDocument::parse` uses Tree-sitter to find supported macro invocations. The
first string literal in each supported macro is decoded into an `EmbeddedQuery`.

The sparse projection resolves both directions:

```text
Rust UTF-8 byte offset ──► decoded SQL UTF-8 byte offset
Rust UTF-8 byte offset ◄── decoded SQL UTF-8 byte offset
```

This is why `"SELECT\\n…"` and `r#"SELECT\n…"#` both work even though their
source layouts differ. Only escape and multibyte discontinuities are stored;
ASCII spans are translated arithmetically. A separate `LineIndex` converts
between UTF-8 parser offsets and the UTF-16 line/character positions required
by LSP.

## 3. Completion understands local query scope

The completion engine receives only decoded SQL, a SQL cursor byte offset, and
an immutable catalog snapshot. Its resilient lexer works on incomplete input.
Scope analysis extracts relations from `FROM`/`JOIN` and records aliases.

For:

```sql
SELECT U.
FROM users AS U
```

`U` resolves to `public.users`, so only that relation's columns are returned.
In relation positions the engine returns schemas/tables/views. In expression
positions it returns visible aliases/columns plus PostgreSQL keywords and common
functions. The LSP adapter projects the completion replacement range back into
the Rust string.

## 4. Highlighting uses the same SQL lexer

The lexer classifies keywords, identifiers, functions, strings, numbers,
operators, comments, and parameters. The LSP adapter projects their ranges into
the Rust document and encodes them as semantic tokens. Multiline ranges are
split because an LSP semantic token cannot cross a line.

Using the same lexer for highlighting, scope, and safety avoids contradictory
interpretations of comments, quoted strings, and `$1` parameters.

## 5. Refresh and execution are standard LSP operations

The server exposes `sqlx-lsp.refreshSchema` and `sqlx-lsp.executeQuery` through
`workspace/executeCommand`, and offers them as code actions. This is standard
LSP behavior rather than a Zed-only extension message.

Execution follows this sequence:

1. Lex and classify the statement.
2. Reject positional parameters and multiple statements in the MVP.
3. For read-only queries, use a `READ ONLY` transaction, wrap the query, and
   fetch at most `rowLimit + 1` rows.
4. For mutating or unknown statements, ask the editor for explicit confirmation.
5. Return a structured core result and render it as Markdown in the LSP adapter.

The core never decides how an editor displays results. Zed opens a temporary
Markdown file today; another client can turn the same result into a grid later.

## 6. Tests and useful commands

```sh
# All unit and documentation tests
cargo test --workspace

# Treat every Clippy warning as a failure
cargo clippy --workspace --all-targets -- -D warnings

# Native language-server build
cargo build -p sqlx-lsp

# The target Zed actually loads
cargo build -p sqlx-lsp-zed --target wasm32-wasip1
```

The unit tests cover macro detection, raw/ordinary string decoding, UTF-16
positions, ordered incremental edits, live re-highlighting after inserting a
newline, bidirectional projection, SQL lexing, alias-aware completion, catalog
snapshot replacement, execution classification, row limiting semantics, and
Markdown rendering. A live database test is intentionally opt-in because it
would require credentials and external state.

When debugging Zed, use `dev: open language server logs`. For highlighting,
`dev: open highlights tree view` shows which semantic tokens are applied.
