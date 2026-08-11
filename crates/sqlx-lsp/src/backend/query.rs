use std::collections::HashMap;

use sqlx_lsp_core::{QuerySafety, plan_query};
use tower_lsp::lsp_types::{LspAny, MessageActionItem, MessageType};

use crate::document::query_for_execution;

use super::{Backend, CONFIRM_MUTATION_TITLE, read_lock};

impl Backend {
    pub(super) async fn execute_query(
        &self,
        arguments: Option<Vec<LspAny>>,
    ) -> Result<String, String> {
        let argument = arguments
            .as_ref()
            .and_then(|arguments| arguments.first())
            .ok_or_else(|| "sqlx-lsp execute command is missing its query location".to_string())?;
        let uri = argument
            .get("uri")
            .and_then(LspAny::as_str)
            .ok_or_else(|| "sqlx-lsp execute command has an invalid document URI".to_string())?;
        let source_offset = argument
            .get("sourceOffset")
            .and_then(LspAny::as_u64)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or_else(|| "sqlx-lsp execute command has an invalid source offset".to_string())?;
        let version = argument
            .get("version")
            .and_then(LspAny::as_i64)
            .and_then(|version| i32::try_from(version).ok())
            .ok_or_else(|| {
                "sqlx-lsp execute command has an invalid document version".to_string()
            })?;

        let sql = {
            let document = self
                .documents
                .get(uri)
                .ok_or_else(|| "the Rust document is no longer open".to_string())?;
            query_for_execution(&document, source_offset, version)?
        };
        let plan = plan_query(&sql).map_err(|error| error.to_string())?;
        if !plan.parameters.is_empty() {
            return Err(format!(
                "query execution with runtime parameters is not supported yet: {:?}",
                plan.parameters
            ));
        }
        if plan.multiple_statements {
            return Err("executing multiple SQL statements at once is not supported".into());
        }

        let confirmed_mutation = match plan.safety {
            QuerySafety::ReadOnly => false,
            QuerySafety::Mutating { ref keyword } => {
                let answer = self
                    .client
                    .show_message_request(
                        MessageType::Warning,
                        format!(
                            "This query is classified as mutating ({keyword}). Execute it against the configured PostgreSQL database?"
                        ),
                        Some(vec![
                            MessageActionItem {
                                title: CONFIRM_MUTATION_TITLE.into(),
                                properties: HashMap::new(),
                            },
                            MessageActionItem {
                                title: "Cancel".into(),
                                properties: HashMap::new(),
                            },
                        ]),
                    )
                    .await
                    .map_err(|error| format!("the editor could not show confirmation: {error}"))?;
                if answer.as_ref().map(|item| item.title.as_str()) != Some(CONFIRM_MUTATION_TITLE) {
                    return Err("mutating query execution was cancelled".into());
                }
                true
            }
        };

        let database = self.connected_database().await?;
        let row_limit = read_lock(&self.settings).effective_row_limit();
        database
            .execute_sql(&sql, row_limit, confirmed_mutation)
            .await
            .map(|result| result.render_markdown())
            .map_err(|error| error.to_string())
    }
}
