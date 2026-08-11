use tower_lsp::{
    jsonrpc::Result,
    lsp_types::{
        CodeActionParams, CodeActionResponse, Command, ExecuteCommandParams, LspAny, MessageType,
    },
};

use super::{Backend, REFRESH_SCHEMA_COMMAND};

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
            _ => Ok(None),
        }
    }

    pub(super) fn code_actions(
        &self,
        _params: CodeActionParams,
    ) -> Result<Option<Vec<CodeActionResponse>>> {
        Ok(Some(vec![CodeActionResponse::Command(Command {
            title: "SQLx: Refresh PostgreSQL schema".into(),
            tooltip: Some("Reload schemas, tables, views, and columns from DATABASE_URL".into()),
            command: REFRESH_SCHEMA_COMMAND.into(),
            arguments: None,
        })]))
    }
}
