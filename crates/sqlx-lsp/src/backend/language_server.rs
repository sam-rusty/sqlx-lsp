use std::sync::atomic::Ordering;

use tower_lsp::{
    LanguageServer,
    jsonrpc::{Error, Result},
    lsp_types::{
        CodeActionParams, CodeActionProvider, CodeActionResponse, CompletionOptions,
        CompletionParams, CompletionResponse, DidChangeConfigurationParams,
        DidChangeTextDocumentParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
        ExecuteCommandOptions, ExecuteCommandParams, Full, InitializeParams, InitializeResult,
        InitializedParams, LspAny, MessageType, SemanticTokens, SemanticTokensLegend,
        SemanticTokensOptions, SemanticTokensParams, SemanticTokensProvider, ServerCapabilities,
        ServerInfo, TextDocumentSync, TextDocumentSyncKind, WorkDoneProgressOptions,
    },
};

use crate::{
    configuration::{parse_settings, workspace_root},
    semantic_tokens::{SEMANTIC_TOKEN_TYPES, semantic_tokens},
};

use super::{Backend, REFRESH_SCHEMA_COMMAND, write_lock};

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let settings = params
            .initialization_options
            .clone()
            .map(parse_settings)
            .transpose()
            .map_err(|error| Error::invalid_params(format!("{error:#}")))?
            .unwrap_or_default();
        *write_lock(&self.settings) = settings;
        *write_lock(&self.workspace_root) = workspace_root(&params);
        self.semantic_refresh_supported.store(
            params
                .capabilities
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.semantic_tokens.as_ref())
                .and_then(|semantic_tokens| semantic_tokens.refresh_support)
                .unwrap_or(false),
            Ordering::Relaxed,
        );
        self.snippet_supported.store(
            params
                .capabilities
                .text_document
                .as_ref()
                .and_then(|text_document| text_document.completion.as_ref())
                .and_then(|completion| completion.completion_item.as_ref())
                .and_then(|item| item.snippet_support)
                .unwrap_or(false),
            Ordering::Relaxed,
        );
        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "sqlx-lsp".into(),
                version: Some(env!("CARGO_PKG_VERSION").into()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSync::Kind(TextDocumentSyncKind::Incremental)),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(vec![".".into()]),
                    ..CompletionOptions::default()
                }),
                semantic_tokens_provider: Some(SemanticTokensProvider::SemanticTokensOptions(
                    SemanticTokensOptions {
                        legend: SemanticTokensLegend {
                            token_types: SEMANTIC_TOKEN_TYPES
                                .iter()
                                .map(|token| (*token).to_string())
                                .collect(),
                            token_modifiers: Vec::new(),
                        },
                        range: None,
                        full: Some(Full::Bool(true)),
                        work_done_progress_options: WorkDoneProgressOptions::default(),
                    },
                )),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: vec![REFRESH_SCHEMA_COMMAND.into()],
                    ..ExecuteCommandOptions::default()
                }),
                code_action_provider: Some(CodeActionProvider::Bool(true)),
                ..ServerCapabilities::default()
            },
        })
    }

    async fn initialized(&self, _params: InitializedParams) {
        self.client
            .log_message(MessageType::Info, "sqlx-lsp initialized")
            .await;
        self.refresh_schema_with_message().await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let uri = params.text_document.uri.clone();
        if let Err(error) = self.open_document(params) {
            self.client
                .log_message(
                    MessageType::Error,
                    format!("could not open Rust document {uri}: {error:#}"),
                )
                .await;
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        self.change_document(params).await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.close_document(params);
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        match parse_settings(params.settings) {
            Ok(settings) => match self.apply_settings_and_refresh(settings).await {
                Ok(Some(stats)) => {
                    self.client
                        .log_message(MessageType::Info, stats.message())
                        .await;
                }
                Ok(None) => {}
                Err(error) => {
                    self.client
                        .log_message(MessageType::Warning, format!("{error:#}"))
                        .await;
                }
            },
            Err(error) => {
                self.client
                    .log_message(
                        MessageType::Warning,
                        format!("ignored invalid sqlx-lsp workspace settings: {error:#}"),
                    )
                    .await;
            }
        }
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<LspAny>> {
        self.handle_execute_command(params).await
    }

    async fn code_action(
        &self,
        params: CodeActionParams,
    ) -> Result<Option<Vec<CodeActionResponse>>> {
        self.code_actions(params)
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        self.completions(params)
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokens>> {
        let key = params.text_document.uri.to_string();
        let Some(document) = self.documents.get(&key) else {
            return Ok(None);
        };
        Ok(Some(SemanticTokens {
            result_id: None,
            data: semantic_tokens(&document),
        }))
    }
}
