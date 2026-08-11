use std::path::PathBuf;

use anyhow::{Context, Result};
use sqlx_lsp_core::Settings;
use tower_lsp::lsp_types::{InitializeParams, LspAny, WorkspaceFolders};

pub(crate) fn parse_settings(value: LspAny) -> Result<Settings> {
    if let Some(settings) = value.get("sqlx-lsp").cloned() {
        return serde_json::from_value(settings).context("invalid nested sqlx-lsp settings");
    }

    serde_json::from_value(value).context("invalid sqlx-lsp settings")
}

pub(crate) fn workspace_root(params: &InitializeParams) -> Option<PathBuf> {
    let workspace_uri = match &params.workspace_folders_initialize_params.workspace_folders {
        Some(WorkspaceFolders::WorkspaceFolderList(folders)) => {
            folders.first().map(|folder| folder.uri.to_string())
        }
        _ => None,
    };
    #[allow(deprecated)]
    let uri = workspace_uri.or_else(|| params.root_uri.as_ref().map(ToString::to_string))?;
    url::Url::parse(&uri).ok()?.to_file_path().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_direct_settings() {
        let settings =
            parse_settings(serde_json::json!({ "databaseUrl": "postgres://direct" })).unwrap();
        assert_eq!(settings.database_url.as_deref(), Some("postgres://direct"));
    }

    #[test]
    fn parses_nested_settings() {
        let settings = parse_settings(
            serde_json::json!({ "sqlx-lsp": { "databaseUrl": "postgres://nested" } }),
        )
        .unwrap();
        assert_eq!(settings.database_url.as_deref(), Some("postgres://nested"));
    }

    #[test]
    fn reports_invalid_nested_settings() {
        let error = parse_settings(serde_json::json!({
            "sqlx-lsp": { "databaseUrl": 42 }
        }))
        .unwrap_err();
        assert!(format!("{error:#}").contains("invalid nested sqlx-lsp settings"));
    }
}
