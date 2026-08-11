use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use sqlx_lsp_core::{QuerySafety, plan_query};
use tower_lsp::lsp_types::{LspAny, MessageActionItem, MessageType};

use crate::document::query_for_execution;

use super::{Backend, CONFIRM_MUTATION_TITLE, read_lock};

impl Backend {
    pub(super) async fn execute_query(&self, arguments: Option<Vec<LspAny>>) -> Result<String> {
        let argument = arguments
            .as_ref()
            .and_then(|arguments| arguments.first())
            .context("sqlx-lsp execute command is missing its query location")?;
        let uri = argument
            .get("uri")
            .and_then(LspAny::as_str)
            .context("sqlx-lsp execute command has an invalid document URI")?;
        let source_offset = argument
            .get("sourceOffset")
            .and_then(LspAny::as_u64)
            .and_then(|offset| usize::try_from(offset).ok())
            .context("sqlx-lsp execute command has an invalid source offset")?;
        let version = argument
            .get("version")
            .and_then(LspAny::as_i64)
            .and_then(|version| i32::try_from(version).ok())
            .context("sqlx-lsp execute command has an invalid document version")?;

        let sql = {
            let document = self
                .documents
                .get(uri)
                .context("the Rust document is no longer open")?;
            query_for_execution(&document, source_offset, version)?
        };
        let plan = plan_query(&sql)?;
        if !plan.parameters.is_empty() {
            bail!(
                "query execution with runtime parameters is not supported yet: {:?}",
                plan.parameters
            );
        }
        if plan.multiple_statements {
            bail!("executing multiple SQL statements at once is not supported");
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
                    .context("the editor could not show confirmation")?;
                if answer.as_ref().map(|item| item.title.as_str()) != Some(CONFIRM_MUTATION_TITLE) {
                    bail!("mutating query execution was cancelled");
                }
                true
            }
        };

        let database = self.connected_database().await?;
        let row_limit = read_lock(&self.settings).effective_row_limit();
        let result = database
            .execute_sql(&sql, row_limit, confirmed_mutation)
            .await?;
        Ok(result.render_markdown())
    }
}
