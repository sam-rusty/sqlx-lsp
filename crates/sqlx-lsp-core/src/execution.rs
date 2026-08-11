use std::collections::BTreeSet;

use futures_util::TryStreamExt;
use serde_json::Value;
use sqlx::Row;
use thiserror::Error;

use crate::{PostgresDatabase, SqlTokenKind, lex_sql};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuerySafety {
    ReadOnly,
    Mutating { keyword: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionPlan {
    pub safety: QuerySafety,
    pub parameters: Vec<u32>,
    pub multiple_statements: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QueryResult {
    pub rows: Vec<Value>,
    pub truncated: bool,
    pub row_limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutationResult {
    pub rows_affected: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExecutionResult {
    Query(QueryResult),
    Mutation(MutationResult),
}

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("the SQLx query is empty")]
    Empty,
    #[error("query execution with runtime parameters is not supported yet: {0:?}")]
    ParametersUnsupported(Vec<u32>),
    #[error("executing multiple SQL statements at once is not supported")]
    MultipleStatements,
    #[error("mutating query requires explicit confirmation ({keyword})")]
    ConfirmationRequired { keyword: String },
    #[error("PostgreSQL query execution failed: {0}")]
    Database(#[source] sqlx::Error),
}

pub fn plan_query(sql: &str) -> Result<ExecutionPlan, ExecutionError> {
    let tokens = lex_sql(sql);
    let mut first_word = None;
    let mut mutation = None;
    let mut parameters = BTreeSet::new();
    let mut saw_terminator = false;
    let mut multiple_statements = false;

    for token in tokens
        .iter()
        .filter(|token| token.kind != SqlTokenKind::Comment)
    {
        let text = token.text(sql);
        if text == ";" {
            saw_terminator = true;
            continue;
        }

        multiple_statements |= saw_terminator;
        first_word.get_or_insert_with(|| text.to_ascii_uppercase());

        if mutation.is_none()
            && !matches!(
                token.kind,
                SqlTokenKind::String | SqlTokenKind::QuotedIdentifier
            )
        {
            mutation = mutating_keyword(text).map(str::to_owned);
        }

        if token.kind == SqlTokenKind::Parameter
            && let Some(parameter) = text
                .strip_prefix('$')
                .and_then(|value| value.parse::<u32>().ok())
        {
            parameters.insert(parameter);
        }
    }

    let first_word = first_word.ok_or(ExecutionError::Empty)?;
    let safety = if let Some(keyword) = mutation {
        QuerySafety::Mutating { keyword }
    } else if matches!(first_word.as_str(), "SELECT" | "VALUES" | "TABLE" | "WITH") {
        QuerySafety::ReadOnly
    } else {
        // Unknown statements are confirmation-gated. This is intentionally conservative.
        QuerySafety::Mutating {
            keyword: first_word,
        }
    };

    Ok(ExecutionPlan {
        safety,
        parameters: parameters.into_iter().collect(),
        multiple_statements,
    })
}

impl PostgresDatabase {
    pub async fn execute_sql(
        &self,
        sql: &str,
        row_limit: usize,
        confirmed_mutation: bool,
    ) -> Result<ExecutionResult, ExecutionError> {
        let plan = plan_query(sql)?;
        if !plan.parameters.is_empty() {
            return Err(ExecutionError::ParametersUnsupported(plan.parameters));
        }
        if plan.multiple_statements {
            return Err(ExecutionError::MultipleStatements);
        }

        match plan.safety {
            QuerySafety::ReadOnly => self.execute_read_only(sql, row_limit).await,
            QuerySafety::Mutating { keyword } if !confirmed_mutation => {
                Err(ExecutionError::ConfirmationRequired { keyword })
            }
            QuerySafety::Mutating { .. } => {
                // The SQL originates from the user's explicit editor action and is intentionally
                // executed after the safety checks above.
                let result = sqlx::query(sqlx::AssertSqlSafe(sql))
                    .execute(&self.pool)
                    .await
                    .map_err(ExecutionError::Database)?;
                Ok(ExecutionResult::Mutation(MutationResult {
                    rows_affected: result.rows_affected(),
                }))
            }
        }
    }

    async fn execute_read_only(
        &self,
        sql: &str,
        row_limit: usize,
    ) -> Result<ExecutionResult, ExecutionError> {
        let row_limit = row_limit.clamp(1, crate::MAX_ROW_LIMIT);
        let sql = statement_body(sql);
        let wrapped = format!(
            "SELECT to_jsonb(__sqlx_lsp_row) AS row \
             FROM (\n{sql}\n) AS __sqlx_lsp_row LIMIT {}",
            row_limit + 1
        );
        let mut transaction = self.pool.begin().await.map_err(ExecutionError::Database)?;
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *transaction)
            .await
            .map_err(ExecutionError::Database)?;
        // The wrapper is constructed here; the inner SQL is the query the user asked to run.
        let mut values = Vec::with_capacity(row_limit + 1);
        {
            let mut rows = sqlx::query(sqlx::AssertSqlSafe(wrapped)).fetch(&mut *transaction);
            while let Some(row) = rows.try_next().await.map_err(ExecutionError::Database)? {
                values.push(
                    row.try_get::<Value, _>("row")
                        .map_err(ExecutionError::Database)?,
                );
            }
        }
        transaction
            .rollback()
            .await
            .map_err(ExecutionError::Database)?;
        let truncated = values.len() > row_limit;
        values.truncate(row_limit);
        Ok(ExecutionResult::Query(QueryResult {
            rows: values,
            truncated,
            row_limit,
        }))
    }
}

fn statement_body(sql: &str) -> &str {
    let end = lex_sql(sql)
        .into_iter()
        .rev()
        .find(|token| token.kind != SqlTokenKind::Comment && token.text(sql) != ";")
        .map_or(0, |token| token.range.end);
    &sql[..end]
}

impl ExecutionResult {
    pub fn render_markdown(&self) -> String {
        match self {
            Self::Query(result) => render_query_result(result),
            Self::Mutation(result) => format!(
                "# SQLx query result\n\nMutating statement executed.\n\nRows affected: **{}**\n",
                result.rows_affected
            ),
        }
    }
}

fn render_query_result(result: &QueryResult) -> String {
    let mut markdown = String::from("# SQLx query result\n\n");
    if result.rows.is_empty() {
        markdown.push_str("_No rows returned._\n");
        return markdown;
    }

    let columns: BTreeSet<&str> = result
        .rows
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|row| row.keys().map(String::as_str))
        .collect();
    if columns.is_empty() {
        markdown.push_str("```json\n");
        for row in &result.rows {
            markdown.push_str(&row.to_string());
            markdown.push('\n');
        }
        markdown.push_str("```\n");
    } else {
        markdown.push('|');
        for column in &columns {
            markdown.push(' ');
            markdown.push_str(&escape_cell(column));
            markdown.push_str(" |");
        }
        markdown.push('\n');
        markdown.push('|');
        for _ in &columns {
            markdown.push_str(" --- |");
        }
        markdown.push('\n');
        for row in &result.rows {
            let object = row.as_object();
            markdown.push('|');
            for column in &columns {
                let value = object
                    .and_then(|row| row.get(*column))
                    .map(render_value)
                    .unwrap_or_default();
                markdown.push(' ');
                markdown.push_str(&escape_cell(&value));
                markdown.push_str(" |");
            }
            markdown.push('\n');
        }
    }

    if result.truncated {
        markdown.push_str(&format!(
            "\n_Result limited to {} rows; more rows were available._\n",
            result.row_limit
        ));
    } else {
        markdown.push_str(&format!("\n_{} rows returned._\n", result.rows.len()));
    }
    markdown
}

fn render_value(value: &Value) -> String {
    let mut rendered = match value {
        Value::Null => "NULL".into(),
        Value::String(value) => value.clone(),
        other => other.to_string(),
    };
    const MAX_CELL_CHARS: usize = 200;
    if let Some((byte, _)) = rendered.char_indices().nth(MAX_CELL_CHARS) {
        rendered.truncate(byte);
        rendered.push('…');
    }
    rendered
}

fn escape_cell(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' | '|' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '\r' | '\n' => escaped.push(' '),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn mutating_keyword(keyword: &str) -> Option<&'static str> {
    const KEYWORDS: &[&str] = &[
        "ALTER", "ANALYZE", "CALL", "CLUSTER", "COMMENT", "COPY", "CREATE", "DELETE", "DO", "DROP",
        "GRANT", "INSERT", "MERGE", "REFRESH", "REINDEX", "REVOKE", "SET", "TRUNCATE", "UPDATE",
        "VACUUM",
    ];
    KEYWORDS
        .iter()
        .copied()
        .find(|candidate| keyword.eq_ignore_ascii_case(candidate))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn classifies_select_and_ignores_keywords_in_literals_and_comments() {
        let plan = plan_query("SELECT 'DELETE', name FROM users -- UPDATE").unwrap();
        assert_eq!(plan.safety, QuerySafety::ReadOnly);
        assert!(plan.parameters.is_empty());

        let plan = plan_query(r"SELECT E'not \'DELETE'").unwrap();
        assert_eq!(plan.safety, QuerySafety::ReadOnly);
    }

    #[test]
    fn confirmation_gates_mutations_and_unknown_statements() {
        assert_eq!(
            plan_query("WITH deleted AS (DELETE FROM users RETURNING *) SELECT * FROM deleted")
                .unwrap()
                .safety,
            QuerySafety::Mutating {
                keyword: "DELETE".into()
            }
        );
        assert_eq!(
            plan_query("EXPLAIN SELECT * FROM users").unwrap().safety,
            QuerySafety::Mutating {
                keyword: "EXPLAIN".into()
            }
        );
    }

    #[test]
    fn treats_non_mutating_ctes_as_read_only() {
        assert_eq!(
            plan_query("WITH active AS (SELECT * FROM users) SELECT * FROM active")
                .unwrap()
                .safety,
            QuerySafety::ReadOnly
        );
    }

    #[test]
    fn reports_parameters_in_numeric_order() {
        let plan = plan_query("SELECT * FROM users WHERE a = $2 OR b = $1 OR c = $2").unwrap();
        assert_eq!(plan.parameters, [1, 2]);
    }

    #[test]
    fn rejects_multiple_statements_but_allows_a_trailing_semicolon() {
        assert!(!plan_query("SELECT 1;").unwrap().multiple_statements);
        assert!(!plan_query("SELECT 1;;;").unwrap().multiple_statements);
        assert!(
            plan_query("SELECT 1; SELECT 2")
                .unwrap()
                .multiple_statements
        );
    }

    #[test]
    fn comments_and_statement_terminators_are_empty() {
        assert!(matches!(
            plan_query("-- no query\n; /* still empty */"),
            Err(ExecutionError::Empty)
        ));
    }

    #[test]
    fn removes_trailing_comments_and_statement_terminator_before_wrapping() {
        assert_eq!(statement_body("SELECT 1; -- explanation"), "SELECT 1");
        assert_eq!(statement_body("SELECT 1 -- explanation"), "SELECT 1");
        assert_eq!(
            statement_body("-- leading comment\nSELECT 1 /* trailing */"),
            "-- leading comment\nSELECT 1"
        );
    }

    #[test]
    fn renders_structured_rows_and_truncation_as_markdown() {
        let output = ExecutionResult::Query(QueryResult {
            rows: vec![json!({"id": 1, "name": "Ada|Lovelace"})],
            truncated: true,
            row_limit: 1,
        })
        .render_markdown();
        assert!(output.contains("| id | name |"));
        assert!(output.contains("Ada\\|Lovelace"));
        assert!(output.contains("limited to 1 rows"));
    }
}
