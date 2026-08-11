use sqlx_lsp_core::{HighlightKind, highlight_sql};
use tower_lsp::lsp_types::SemanticToken;

use crate::document::DocumentState;

pub(crate) const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "keyword",
    "function",
    "string",
    "number",
    "operator",
    "comment",
    "parameter",
    "variable",
];

#[derive(Clone, Copy, Debug)]
struct AbsoluteSemanticToken {
    line: u32,
    start: u32,
    length: u32,
    token_type: u32,
}

pub(crate) fn semantic_tokens(document: &DocumentState) -> Vec<SemanticToken> {
    let mut absolute = Vec::new();
    for query in document.rust.queries() {
        for highlight in highlight_sql(&query.sql) {
            let Some(source_start) = query.source_offset_at_sql(highlight.range.start) else {
                continue;
            };
            let Some(source_end) = query.source_offset_at_sql(highlight.range.end) else {
                continue;
            };
            push_source_tokens(
                document,
                source_start,
                source_end,
                semantic_token_type(highlight.kind),
                &mut absolute,
            );
        }
    }
    absolute.sort_by_key(|token| (token.line, token.start));

    let mut previous_line = 0;
    let mut previous_start = 0;
    absolute
        .into_iter()
        .map(|token| {
            let delta_line = token.line - previous_line;
            let delta_start = if delta_line == 0 {
                token.start - previous_start
            } else {
                token.start
            };
            previous_line = token.line;
            previous_start = token.start;
            SemanticToken {
                delta_line,
                delta_start,
                length: token.length,
                token_type: token.token_type,
                token_modifiers_bitset: 0,
            }
        })
        .collect()
}

fn push_source_tokens(
    document: &DocumentState,
    source_start: usize,
    source_end: usize,
    token_type: u32,
    output: &mut Vec<AbsoluteSemanticToken>,
) {
    let mut segment_start = source_start;
    while segment_start < source_end {
        let line_break = document.text[segment_start..source_end]
            .find('\n')
            .map(|offset| segment_start + offset)
            .unwrap_or(source_end);
        let segment_end = if line_break > segment_start
            && document.text.as_bytes().get(line_break - 1) == Some(&b'\r')
        {
            line_break - 1
        } else {
            line_break
        };
        if segment_start < segment_end
            && let (Some(start), Some(end)) = (
                document.lines.position(&document.text, segment_start),
                document.lines.position(&document.text, segment_end),
            )
            && start.line == end.line
            && start.character < end.character
        {
            output.push(AbsoluteSemanticToken {
                line: start.line,
                start: start.character,
                length: end.character - start.character,
                token_type,
            });
        }
        if line_break == source_end {
            break;
        }
        segment_start = line_break + 1;
    }
}

fn semantic_token_type(kind: HighlightKind) -> u32 {
    match kind {
        HighlightKind::Keyword => 0,
        HighlightKind::Function => 1,
        HighlightKind::String => 2,
        HighlightKind::Number => 3,
        HighlightKind::Operator => 4,
        HighlightKind::Comment => 5,
        HighlightKind::Parameter => 6,
        HighlightKind::Identifier => 7,
    }
}

#[cfg(test)]
mod tests {
    use tower_lsp::lsp_types::{
        Position, Range, TextDocumentContentChangeEvent, TextDocumentContentChangePartial,
    };

    use super::*;
    use crate::document::apply_content_changes;

    #[test]
    fn incremental_newline_edit_reparses_and_rehighlights_the_query() {
        let original = r##"fn f() { sqlx::query!(r#"SELECT U.code FROM users AS U WHERE U.code = $1"#, id); }"##;
        let space_after_where = original.find("WHERE ").unwrap() + "WHERE".len();
        let original_document = DocumentState::new(original.into(), 1).unwrap();
        let start = original_document
            .lines
            .position(original, space_after_where)
            .unwrap();
        let end = original_document
            .lines
            .position(original, space_after_where + 1)
            .unwrap();
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
            TextDocumentContentChangePartial::new(
                Range {
                    start: Position {
                        line: start.line,
                        character: start.character,
                    },
                    end: Position {
                        line: end.line,
                        character: end.character,
                    },
                },
                None,
                "\n        ".into(),
            ),
        );

        let updated = apply_content_changes(original.into(), vec![change]).unwrap();
        let updated_document = DocumentState::new(updated, 2).unwrap();
        let query = updated_document.rust.queries().first().unwrap();
        assert!(query.sql.contains("WHERE\n        U.code"));

        let mut line = 0;
        let mut start = 0;
        let has_identifier_after_newline =
            semantic_tokens(&updated_document).into_iter().any(|token| {
                line += token.delta_line;
                start = if token.delta_line == 0 {
                    start + token.delta_start
                } else {
                    token.delta_start
                };
                line == 1 && start == 8 && token.length == 1 && token.token_type == 7
            });
        assert!(has_identifier_after_newline);
    }

    #[test]
    fn semantic_tokens_exclude_crlf_line_delimiters() {
        let document =
            DocumentState::new("sqlx::query!(r#\"SELECT 'one\r\ntwo'\"#)".into(), 1).unwrap();
        let tokens = semantic_tokens(&document);

        assert!(tokens.iter().all(|token| token.length > 0));
        assert!(tokens.iter().any(|token| token.delta_line == 1));
    }
}
