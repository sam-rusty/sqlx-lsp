use zed_extension_api::{self as zed, settings::LspSettings, LanguageServerId, Result};

struct SqlxLspExtension;

impl zed::Extension for SqlxLspExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let settings = LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok();
        let configured_binary = settings
            .as_ref()
            .and_then(|settings| settings.binary.as_ref());
        let command = configured_binary
            .and_then(|binary| binary.path.clone())
            .or_else(|| worktree.which("sqlx-lsp"))
            .ok_or_else(|| {
                "sqlx-lsp was not found. Install it on PATH or set \
                 lsp.sqlx-lsp.binary.path in Zed settings"
                    .to_string()
            })?;
        let args = configured_binary
            .and_then(|binary| binary.arguments.clone())
            .unwrap_or_default();

        Ok(zed::Command {
            command,
            args,
            env: Vec::new(),
        })
    }

    fn language_server_initialization_options(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<zed::serde_json::Value>> {
        Ok(
            LspSettings::for_worktree(language_server_id.as_ref(), worktree)
                .ok()
                .and_then(|settings| settings.initialization_options),
        )
    }

    fn language_server_workspace_configuration(
        &mut self,
        language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<zed::serde_json::Value>> {
        Ok(
            LspSettings::for_worktree(language_server_id.as_ref(), worktree)
                .ok()
                .and_then(|settings| settings.settings),
        )
    }
}

zed::register_extension!(SqlxLspExtension);
