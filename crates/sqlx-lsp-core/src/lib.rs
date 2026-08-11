//! Editor-independent analysis engine for SQLx macros.
//!
//! Protocol adapters should translate editor requests into these plain types.

pub mod completion;
pub mod config;
pub mod postgres;
pub mod rust;
pub mod schema;
pub mod sql;
pub mod text;

pub use completion::{Completion, CompletionKind, complete};
pub use config::{DatabaseUrlSource, Settings};
pub use postgres::{PostgresDatabase, PostgresError, SchemaCache};
pub use rust::{EmbeddedQuery, MacroKind, RustDocument};
pub use schema::{
    Catalog, Column, ForeignKey, Relation, RelationKind, Schema, SqlFunction, SqlType,
};
pub use sql::{HighlightKind, SqlToken, SqlTokenKind, highlight_sql, lex_sql};
pub use text::{LineIndex, Position};
