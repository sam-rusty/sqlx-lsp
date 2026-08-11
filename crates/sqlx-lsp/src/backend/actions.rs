use sqlx_lsp_core::{Position as CorePosition, QuerySafety, plan_query};
use tower_lsp::{
    jsonrpc::Result,
    lsp_types::{
        CodeActionParams, CodeActionResponse, Command, ExecuteCommandParams, LspAny, MessageType,
    },
};

use crate::result_document::open_result_document;

use super::{Backend, EXECUTE_QUERY_COMMAND, REFRESH_SCHEMA_COMMAND, read_lock};

impl Backend {
    pub(super) async fn handle_execute_command(
        &self,
        params: ExecuteCommandParams,
    ) -> Result<Option<LspAny>> {
        match params.command.as_str() {
            REFRESH_SCHEMA_COMMAND => match self.refresh_schema().await {
                Ok(stats) => {
                    let message = stats.message();
                    self.client
                        .show_message(MessageType::Info, message.clone())
                        .await;
                    Ok(Some(serde_json::json!({
                        "schemas": stats.schemas,
                        "relations": stats.relations,
                        "columns": stats.columns,
                    })))
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    self.client
                        .show_message(MessageType::Error, error.clone())
                        .await;
                    Ok(Some(serde_json::json!({ "error": error })))
                }
            },
            EXECUTE_QUERY_COMMAND => match self.execute_query(params.arguments).await {
                Ok(markdown) => {
                    let output = open_result_document(&self.client, &markdown).await;
                    if let Err(error) = &output {
                        self.client
                            .log_message(MessageType::Warning, format!("{error:#}\n\n{markdown}"))
                            .await;
                    }
                    self.client
                        .show_message(
                            MessageType::Info,
                            output
                                .map(|path| {
                                    format!("SQLx query result opened from {}", path.display())
                                })
                                .unwrap_or_else(|_| {
                                    "SQLx query finished; result written to the LSP log".into()
                                }),
                        )
                        .await;
                    Ok(Some(serde_json::json!({ "markdown": markdown })))
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    self.client
                        .show_message(MessageType::Error, error.clone())
                        .await;
                    Ok(Some(serde_json::json!({ "error": error })))
                }
            },
            _ => Ok(None),
        }
    }

    pub(super) fn code_actions(
        &self,
        params: CodeActionParams,
    ) -> Result<Option<Vec<CodeActionResponse>>> {
        let key = params.text_document.uri.to_string();
        let mut actions = vec![CodeActionResponse::Command(Command {
            title: "SQLx: Refresh PostgreSQL schema".into(),
            tooltip: Some("Reload schemas, tables, views, and columns from DATABASE_URL".into()),
            command: REFRESH_SCHEMA_COMMAND.into(),
            arguments: None,
        })];

        if let Some(document) = self.documents.get(&key)
            && let Some(source_offset) = document.lines.offset(
                &document.text,
                CorePosition {
                    line: params.range.start.line,
                    character: params.range.start.character,
                },
            )
            && let Some(query) = document.rust.query_at_source_offset(source_offset)
            && let Ok(plan) = plan_query(&query.sql)
        {
            let row_limit = read_lock(&self.settings).effective_row_limit();
            let title = match plan.safety {
                QuerySafety::ReadOnly => format!("SQLx: Run query (limit {row_limit} rows)"),
                QuerySafety::Mutating { .. } => "SQLx: Run mutating query…".into(),
            };
            actions.insert(
                0,
                CodeActionResponse::Command(Command {
                    title,
                    tooltip: Some("Execute this SQLx query against DATABASE_URL".into()),
                    command: EXECUTE_QUERY_COMMAND.into(),
                    arguments: Some(vec![serde_json::json!({
                        "uri": key,
                        "sourceOffset": query.content_range.start,
                        "version": document.version,
                    })]),
                }),
            );
        }

        Ok(Some(actions))
    }
}
