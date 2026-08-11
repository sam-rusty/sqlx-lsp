use std::path::PathBuf;

use sqlx_lsp_core::Settings;
use tower_lsp::lsp_types::{InitializeParams, LspAny, WorkspaceFolders};

pub(crate) fn parse_settings(value: LspAny) -> Option<Settings> {
    serde_json::from_value(value.clone()).ok().or_else(|| {
        value
            .get("sqlx-lsp")
            .cloned()
            .and_then(|settings| serde_json::from_value(settings).ok())
    })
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
