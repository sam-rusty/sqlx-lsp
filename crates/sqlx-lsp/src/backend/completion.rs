use sqlx_lsp_core::{CompletionKind as CoreCompletionKind, Position as CorePosition, complete};
use tower_lsp::{
    jsonrpc::Result,
    lsp_types::{
        CompletionItem, CompletionItemKind, CompletionItemTextEdit, CompletionParams,
        CompletionResponse, Position, Range, TextEdit,
    },
};

use super::Backend;

impl Backend {
    pub(super) fn completions(
        &self,
        params: CompletionParams,
    ) -> Result<Option<CompletionResponse>> {
        let key = params
            .text_document_position_params
            .text_document
            .uri
            .to_string();
        let Some(document) = self.documents.get(&key) else {
            return Ok(None);
        };
        let position = params.text_document_position_params.position;
        let Some(source_offset) = document.lines.offset(
            &document.text,
            CorePosition {
                line: position.line,
                character: position.character,
            },
        ) else {
            return Ok(None);
        };
        let Some(query) = document.rust.query_at_source_offset(source_offset) else {
            return Ok(None);
        };
        let Some(sql_offset) = query.sql_offset_at_source(source_offset) else {
            return Ok(None);
        };
        let catalog = self.schema.snapshot();
        let completions = complete(&query.sql, sql_offset, &catalog)
            .into_iter()
            .enumerate()
            .filter_map(|(index, completion)| {
                let source_start = query.source_offset_at_sql(completion.replace_range.start)?;
                let source_end = query.source_offset_at_sql(completion.replace_range.end)?;
                let start = document.lines.position(&document.text, source_start)?;
                let end = document.lines.position(&document.text, source_end)?;
                Some(CompletionItem {
                    label: completion.label.clone(),
                    kind: Some(completion_item_kind(completion.kind)),
                    detail: completion.detail,
                    sort_text: Some(format!("{index:04}")),
                    text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit {
                        range: Range {
                            start: Position {
                                line: start.line,
                                character: start.character,
                            },
                            end: Position {
                                line: end.line,
                                character: end.character,
                            },
                        },
                        new_text: completion.label,
                    })),
                    ..CompletionItem::default()
                })
            })
            .collect::<Vec<_>>();
        Ok(Some(CompletionResponse::CompletionItemList(completions)))
    }
}

fn completion_item_kind(kind: CoreCompletionKind) -> CompletionItemKind {
    match kind {
        CoreCompletionKind::Keyword => CompletionItemKind::Keyword,
        CoreCompletionKind::Function => CompletionItemKind::Function,
        CoreCompletionKind::Schema => CompletionItemKind::Module,
        CoreCompletionKind::Table => CompletionItemKind::Class,
        CoreCompletionKind::View => CompletionItemKind::Interface,
        CoreCompletionKind::Column => CompletionItemKind::Field,
        CoreCompletionKind::Alias => CompletionItemKind::Variable,
    }
}
