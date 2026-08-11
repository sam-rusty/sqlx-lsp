use sqlx_lsp_core::{LineIndex, Position as CorePosition, RustDocument, rust::RustParseError};
use thiserror::Error;
use tower_lsp::lsp_types::{Position, Range, TextDocumentContentChangeEvent};

#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum DocumentError {
    #[error("could not parse Rust document: {0}")]
    Parse(#[from] RustParseError),
    #[error(
        "the Rust document changed from version {expected} to {actual}; invoke the code action again"
    )]
    StaleVersion { expected: i32, actual: i32 },
    #[error("the SQLx query at source offset {source_offset} moved; invoke the code action again")]
    QueryMoved { source_offset: usize },
    #[error("invalid edit start position: {0:?}")]
    InvalidEditStart(Position),
    #[error("invalid edit end position: {0:?}")]
    InvalidEditEnd(Position),
    #[error("edit range starts after it ends: {0:?}")]
    ReversedEditRange(Range),
}

#[derive(Debug)]
pub(crate) struct DocumentState {
    pub(crate) version: i32,
    pub(crate) text: String,
    pub(crate) lines: LineIndex,
    pub(crate) rust: RustDocument,
}

impl DocumentState {
    pub(crate) fn new(text: String, version: i32) -> Result<Self, DocumentError> {
        let lines = LineIndex::new(&text);
        let rust = RustDocument::parse(&text)?;
        Ok(Self {
            version,
            text,
            lines,
            rust,
        })
    }
}

pub(crate) fn query_for_execution(
    document: &DocumentState,
    source_offset: usize,
    expected_version: i32,
) -> Result<String, DocumentError> {
    if document.version != expected_version {
        return Err(DocumentError::StaleVersion {
            expected: expected_version,
            actual: document.version,
        });
    }
    document
        .rust
        .query_at_source_offset(source_offset)
        .map(|query| query.sql.clone())
        .ok_or(DocumentError::QueryMoved { source_offset })
}

pub(crate) fn apply_content_changes(
    mut text: String,
    changes: Vec<TextDocumentContentChangeEvent>,
) -> Result<String, DocumentError> {
    for change in changes {
        match change {
            TextDocumentContentChangeEvent::TextDocumentContentChangeWholeDocument(change) => {
                text = change.text;
            }
            TextDocumentContentChangeEvent::TextDocumentContentChangePartial(change) => {
                let lines = LineIndex::new(&text);
                let start = lines
                    .offset(
                        &text,
                        CorePosition {
                            line: change.range.start.line,
                            character: change.range.start.character,
                        },
                    )
                    .ok_or(DocumentError::InvalidEditStart(change.range.start))?;
                let end = lines
                    .offset(
                        &text,
                        CorePosition {
                            line: change.range.end.line,
                            character: change.range.end.character,
                        },
                    )
                    .ok_or(DocumentError::InvalidEditEnd(change.range.end))?;
                if start > end {
                    return Err(DocumentError::ReversedEditRange(change.range));
                }
                text.replace_range(start..end, &change.text);
            }
        }
    }

    Ok(text)
}

#[cfg(test)]
mod tests {
    use tower_lsp::lsp_types::{
        Position, Range, TextDocumentContentChangeEvent, TextDocumentContentChangePartial,
    };

    use super::*;

    #[test]
    fn applies_multiple_incremental_changes_in_protocol_order() {
        let changes = vec![
            TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
                TextDocumentContentChangePartial::new(
                    Range {
                        start: Position {
                            line: 0,
                            character: 1,
                        },
                        end: Position {
                            line: 0,
                            character: 1,
                        },
                    },
                    None,
                    "\n".into(),
                ),
            ),
            TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
                TextDocumentContentChangePartial::new(
                    Range {
                        start: Position {
                            line: 1,
                            character: 1,
                        },
                        end: Position {
                            line: 1,
                            character: 2,
                        },
                    },
                    None,
                    "X".into(),
                ),
            ),
        ];

        assert_eq!(
            apply_content_changes("abc".into(), changes).unwrap(),
            "a\nbX"
        );
    }

    #[test]
    fn stale_code_actions_cannot_execute_a_changed_query() {
        let original = DocumentState::new("sqlx::query!(\"SELECT 1\")".into(), 7).unwrap();
        let source_offset = original.text.find("SELECT").unwrap();
        assert_eq!(
            query_for_execution(&original, source_offset, 7).as_deref(),
            Ok("SELECT 1")
        );

        let changed = DocumentState::new("sqlx::query!(\"DELETE FROM users\")".into(), 8).unwrap();
        assert!(matches!(
            query_for_execution(&changed, source_offset, 7),
            Err(DocumentError::StaleVersion {
                expected: 7,
                actual: 8
            })
        ));
    }
}
