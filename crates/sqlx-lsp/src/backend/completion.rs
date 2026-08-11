use std::sync::atomic::Ordering;

use sqlx_lsp_core::{CompletionKind as CoreCompletionKind, Position as CorePosition, complete};
use tower_lsp::{
    jsonrpc::Result,
    lsp_types::{
        CompletionItem, CompletionItemKind, CompletionItemTextEdit, CompletionParams,
        CompletionResponse, Documentation, InsertTextFormat, Position, Range, TextEdit,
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
        let snippets = self.snippet_supported.load(Ordering::Relaxed);
        let completions = complete(&query.sql, sql_offset, &catalog)
            .into_iter()
            .enumerate()
            .filter_map(|(index, completion)| {
                let source_start = query.source_offset_at_sql(completion.replace_range.start)?;
                let source_end = query.source_offset_at_sql(completion.replace_range.end)?;
                let start = document.lines.position(&document.text, source_start)?;
                let end = document.lines.position(&document.text, source_end)?;
                let (new_text, format) = match completion.snippet {
                    Some(snippet) if snippets => (snippet, Some(InsertTextFormat::Snippet)),
                    _ => (completion.insert_text, None),
                };
                Some(CompletionItem {
                    label: completion.label.clone(),
                    kind: Some(completion_item_kind(completion.kind)),
                    detail: completion.detail,
                    documentation: completion.documentation.map(Documentation::String),
                    preselect: completion.preselect.then_some(true),
                    sort_text: Some(format!("{index:04}")),
                    insert_text_format: format,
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
                        new_text,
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
        CoreCompletionKind::EnumMember => CompletionItemKind::EnumMember,
        CoreCompletionKind::Type => CompletionItemKind::Struct,
        CoreCompletionKind::JoinCondition
        | CoreCompletionKind::ColumnList
        | CoreCompletionKind::Scaffold => CompletionItemKind::Snippet,
    }
}
