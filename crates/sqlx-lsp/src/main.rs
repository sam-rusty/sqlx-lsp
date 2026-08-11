use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::RwLock,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use dashmap::DashMap;
use sqlx_lsp_core::{
    CompletionKind as CoreCompletionKind, HighlightKind, LineIndex, Position as CorePosition,
    PostgresDatabase, QuerySafety, RustDocument, SchemaCache, Settings, complete, highlight_sql,
    plan_query,
};
use tokio::io::AsyncWriteExt;
use tower_lsp::{
    Client, LanguageServer, LspService, Server,
    jsonrpc::Result,
    lsp_types::{
        CodeActionParams, CodeActionProvider, CodeActionResponse, Command, CompletionItem,
        CompletionItemKind, CompletionItemTextEdit, CompletionOptions, CompletionParams,
        CompletionResponse, DidChangeConfigurationParams, DidChangeTextDocumentParams,
        DidCloseTextDocumentParams, DidOpenTextDocumentParams, ExecuteCommandOptions,
        ExecuteCommandParams, Full, InitializeParams, InitializeResult, InitializedParams, LspAny,
        MessageActionItem, MessageType, Position, Range, SemanticToken, SemanticTokens,
        SemanticTokensLegend, SemanticTokensOptions, SemanticTokensParams, SemanticTokensProvider,
        ServerCapabilities, ServerInfo, ShowDocumentParams, TextDocumentContentChangeEvent,
        TextDocumentSync, TextDocumentSyncKind, TextEdit, Uri, WorkDoneProgressOptions,
        WorkspaceFolders,
    },
};

#[derive(Debug)]
struct Backend {
    client: Client,
    documents: DashMap<String, DocumentState>,
    schema: SchemaCache,
    settings: RwLock<Settings>,
    workspace_root: RwLock<Option<PathBuf>>,
    database: tokio::sync::RwLock<Option<PostgresDatabase>>,
    refresh_lock: tokio::sync::Mutex<()>,
    semantic_refresh_supported: AtomicBool,
}

#[derive(Debug)]
struct DocumentState {
    version: i32,
    text: String,
    lines: LineIndex,
    rust: RustDocument,
}

impl DocumentState {
    fn new(text: String, version: i32) -> Self {
        let lines = LineIndex::new(&text);
        let rust = RustDocument::parse(&text).unwrap_or_default();
        Self {
            version,
            text,
            lines,
            rust,
        }
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let settings = params
            .initialization_options
            .clone()
            .and_then(parse_settings)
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
                    commands: vec![REFRESH_SCHEMA_COMMAND.into(), EXECUTE_QUERY_COMMAND.into()],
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
        self.documents.insert(
            params.text_document.uri.to_string(),
            DocumentState::new(params.text_document.text, params.text_document.version),
        );
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let key = params
            .text_document
            .text_document_identifier
            .uri
            .to_string();
        let new_version = params.text_document.version;
        let update = match self.documents.get_mut(&key) {
            None => Err((
                MessageType::Warning,
                format!("ignored a change for unopened document {key}"),
            )),
            Some(document) if new_version <= document.version => Err((
                MessageType::Warning,
                format!(
                    "ignored stale document version {new_version} for {key}; current version is {}",
                    document.version
                ),
            )),
            Some(mut document) => {
                match apply_content_changes(document.text.clone(), params.content_changes) {
                    Ok(text) => {
                        *document = DocumentState::new(text, new_version);
                        Ok(())
                    }
                    Err(error) => Err((
                        MessageType::Error,
                        format!("could not apply edit to {key}: {error}"),
                    )),
                }
            }
        };

        if let Err((message_type, error)) = update {
            self.client.log_message(message_type, error).await;
            return;
        }

        // Editors normally pull fresh semantic tokens after didChange. Some clients also
        // rely on the standard refresh request, so send it when they advertise support.
        if self.semantic_refresh_supported.load(Ordering::Relaxed) {
            let _ = self.client.semantic_tokens_refresh().await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        self.documents.remove(params.text_document.uri.as_str());
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        if let Some(settings) = parse_settings(params.settings) {
            match self.apply_settings_and_refresh(settings).await {
                Ok(Some(stats)) => {
                    self.client
                        .log_message(MessageType::Info, stats.message())
                        .await;
                }
                Ok(None) => {}
                Err(error) => {
                    self.client.log_message(MessageType::Warning, error).await;
                }
            }
        } else {
            self.client
                .log_message(
                    MessageType::Warning,
                    "ignored invalid sqlx-lsp workspace settings",
                )
                .await;
        }
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<LspAny>> {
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
                    self.client
                        .show_message(MessageType::Error, error.clone())
                        .await;
                    Ok(Some(serde_json::json!({ "error": error })))
                }
            },
            EXECUTE_QUERY_COMMAND => match self.execute_query(params.arguments).await {
                Ok(markdown) => {
                    let output = self.open_result_document(&markdown).await;
                    if let Err(error) = &output {
                        self.client
                            .log_message(MessageType::Warning, format!("{error}\n\n{markdown}"))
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
                    self.client
                        .show_message(MessageType::Error, error.clone())
                        .await;
                    Ok(Some(serde_json::json!({ "error": error })))
                }
            },
            _ => Ok(None),
        }
    }

    async fn code_action(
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

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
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
        let completions = complete(&query.sql, sql_offset, &catalog)
            .into_iter()
            .enumerate()
            .filter_map(|(index, completion)| {
                let source_start = query.source_offset_at_sql(completion.replace_range.start)?;
                let source_end = query.source_offset_at_sql(completion.replace_range.end)?;
                let start = document.lines.position(&document.text, source_start)?;
                let end = document.lines.position(&document.text, source_end)?;
                Some(CompletionItem {
                    label: completion.label.clone(),
                    kind: Some(completion_item_kind(completion.kind)),
                    detail: completion.detail,
                    sort_text: Some(format!("{index:04}")),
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
                        new_text: completion.label,
                    })),
                    ..CompletionItem::default()
                })
            })
            .collect::<Vec<_>>();
        Ok(Some(CompletionResponse::CompletionItemList(completions)))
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

impl Backend {
    async fn execute_query(
        &self,
        arguments: Option<Vec<LspAny>>,
    ) -> std::result::Result<String, String> {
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

    async fn open_result_document(&self, markdown: &str) -> std::result::Result<PathBuf, String> {
        let directory = std::env::temp_dir().join("sqlx-lsp-results");
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|error| format!("could not create result directory: {error}"))?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let sequence = RESULT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let process = std::process::id();
        let path = directory.join(format!("result-{timestamp}-{process}-{sequence}.md"));
        write_result_file(&path, markdown)
            .await
            .map_err(|error| format!("could not write query result: {error}"))?;
        prune_result_documents(&directory, &path, MAX_RESULT_DOCUMENTS).await;
        let url = url::Url::from_file_path(&path)
            .map_err(|_| "could not convert result path to a file URI".to_string())?;
        let uri: Uri = url
            .as_str()
            .parse()
            .map_err(|error| format!("could not build result URI: {error}"))?;
        let shown = self
            .client
            .show_document(ShowDocumentParams {
                uri,
                external: Some(false),
                take_focus: Some(true),
                selection: None,
            })
            .await
            .map_err(|error| format!("the editor could not open the result document: {error}"))?;
        if !shown {
            return Err("the editor declined to open the result document".into());
        }
        Ok(path)
    }

    async fn refresh_schema_with_message(&self) {
        match self.refresh_schema().await {
            Ok(stats) => {
                self.client
                    .log_message(MessageType::Info, stats.message())
                    .await;
            }
            Err(error) => {
                self.client.log_message(MessageType::Warning, error).await;
            }
        }
    }

    async fn refresh_schema(&self) -> std::result::Result<SchemaStats, String> {
        let _refresh = self.refresh_lock.lock().await;
        self.refresh_schema_locked().await
    }

    async fn apply_settings_and_refresh(
        &self,
        settings: Settings,
    ) -> std::result::Result<Option<SchemaStats>, String> {
        let _refresh = self.refresh_lock.lock().await;
        let database_url_changed = {
            let mut current = write_lock(&self.settings);
            let changed = current.database_url != settings.database_url;
            *current = settings;
            changed
        };
        if database_url_changed {
            // Keep the last catalog for completion, but never execute against a database that is
            // no longer selected if connecting to the replacement fails.
            *self.database.write().await = None;
            return self.refresh_schema_locked().await.map(Some);
        }
        Ok(None)
    }

    async fn connected_database(&self) -> std::result::Result<PostgresDatabase, String> {
        if let Some(database) = self.database.read().await.clone() {
            return Ok(database);
        }

        let _refresh = self.refresh_lock.lock().await;
        // Initialization or another execution may have connected while this caller waited.
        if let Some(database) = self.database.read().await.clone() {
            return Ok(database);
        }
        self.refresh_schema_locked().await?;
        self.database
            .read()
            .await
            .clone()
            .ok_or_else(|| "PostgreSQL is not connected".to_string())
    }

    async fn refresh_schema_locked(&self) -> std::result::Result<SchemaStats, String> {
        let settings = read_lock(&self.settings).clone();
        let workspace_root = read_lock(&self.workspace_root).clone();
        let resolved = settings
            .resolve_database_url(workspace_root.as_deref())
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                "sqlx-lsp: DATABASE_URL was not found in settings, the environment, or .env"
                    .to_string()
            })?;

        let database = PostgresDatabase::connect(resolved.expose())
            .await
            .map_err(|error| error.to_string())?;
        let catalog = database
            .load_catalog()
            .await
            .map_err(|error| error.to_string())?;
        let stats = SchemaStats::from_catalog(&catalog);

        // Only replace live state after both connection and introspection succeed.
        self.schema.replace(catalog);
        *self.database.write().await = Some(database);
        Ok(stats)
    }
}

const REFRESH_SCHEMA_COMMAND: &str = "sqlx-lsp.refreshSchema";
const EXECUTE_QUERY_COMMAND: &str = "sqlx-lsp.executeQuery";
const CONFIRM_MUTATION_TITLE: &str = "Execute mutating query";
const MAX_RESULT_DOCUMENTS: usize = 20;
static RESULT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

async fn write_result_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }

    let mut file = options.open(path).await?;
    file.write_all(contents.as_bytes()).await
}

async fn prune_result_documents(directory: &Path, current: &Path, limit: usize) {
    let Ok(mut entries) = tokio::fs::read_dir(directory).await else {
        return;
    };
    let mut documents = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with("result-") || !name.ends_with(".md") {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        documents.push((modified, entry.path()));
    }

    let remove_count = documents.len().saturating_sub(limit.max(1));
    documents.sort_unstable_by(|(left_time, left_path), (right_time, right_path)| {
        left_time
            .cmp(right_time)
            .then_with(|| left_path.cmp(right_path))
    });
    let mut removed = 0;
    for (_, path) in documents {
        if removed == remove_count {
            break;
        }
        if path != current && tokio::fs::remove_file(path).await.is_ok() {
            removed += 1;
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SchemaStats {
    schemas: usize,
    relations: usize,
    columns: usize,
}

impl SchemaStats {
    fn from_catalog(catalog: &sqlx_lsp_core::Catalog) -> Self {
        let schemas = catalog.schemas.len();
        let relations = catalog
            .schemas
            .values()
            .map(|schema| schema.relations.len())
            .sum();
        let columns = catalog
            .schemas
            .values()
            .flat_map(|schema| schema.relations.values())
            .map(|relation| relation.columns.len())
            .sum();
        Self {
            schemas,
            relations,
            columns,
        }
    }

    fn message(self) -> String {
        format!(
            "sqlx-lsp loaded {} schemas, {} relations, and {} columns",
            self.schemas, self.relations, self.columns
        )
    }
}

fn parse_settings(value: LspAny) -> Option<Settings> {
    serde_json::from_value(value.clone()).ok().or_else(|| {
        value
            .get("sqlx-lsp")
            .cloned()
            .and_then(|settings| serde_json::from_value(settings).ok())
    })
}

fn workspace_root(params: &InitializeParams) -> Option<PathBuf> {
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

fn read_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn query_for_execution(
    document: &DocumentState,
    source_offset: usize,
    expected_version: i32,
) -> std::result::Result<String, String> {
    if document.version != expected_version {
        return Err("the Rust document changed; invoke the code action again".into());
    }
    document
        .rust
        .query_at_source_offset(source_offset)
        .map(|query| query.sql.clone())
        .ok_or_else(|| "the SQLx query moved; invoke the code action again".to_string())
}

fn apply_content_changes(
    mut text: String,
    changes: Vec<TextDocumentContentChangeEvent>,
) -> std::result::Result<String, String> {
    for change in changes {
        match change {
            TextDocumentContentChangeEvent::TextDocumentContentChangeWholeDocument(change) => {
                text = change.text;
            }
            TextDocumentContentChangeEvent::TextDocumentContentChangePartial(change) => {
                let lines = LineIndex::new(&text);
                let start = lines
                    .offset(
                        &text,
                        CorePosition {
                            line: change.range.start.line,
                            character: change.range.start.character,
                        },
                    )
                    .ok_or_else(|| {
                        format!("invalid edit start position: {:?}", change.range.start)
                    })?;
                let end = lines
                    .offset(
                        &text,
                        CorePosition {
                            line: change.range.end.line,
                            character: change.range.end.character,
                        },
                    )
                    .ok_or_else(|| format!("invalid edit end position: {:?}", change.range.end))?;
                if start > end {
                    return Err(format!(
                        "edit range starts after it ends: {:?}",
                        change.range
                    ));
                }
                text.replace_range(start..end, &change.text);
            }
        }
    }

    Ok(text)
}

const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "keyword",
    "function",
    "string",
    "number",
    "operator",
    "comment",
    "parameter",
    "variable",
];

#[derive(Clone, Copy, Debug)]
struct AbsoluteSemanticToken {
    line: u32,
    start: u32,
    length: u32,
    token_type: u32,
}

fn semantic_tokens(document: &DocumentState) -> Vec<SemanticToken> {
    let mut absolute = Vec::new();
    for query in document.rust.queries() {
        for highlight in highlight_sql(&query.sql) {
            let Some(source_start) = query.source_offset_at_sql(highlight.range.start) else {
                continue;
            };
            let Some(source_end) = query.source_offset_at_sql(highlight.range.end) else {
                continue;
            };
            push_source_tokens(
                document,
                source_start,
                source_end,
                semantic_token_type(highlight.kind),
                &mut absolute,
            );
        }
    }
    absolute.sort_by_key(|token| (token.line, token.start));

    let mut previous_line = 0;
    let mut previous_start = 0;
    absolute
        .into_iter()
        .map(|token| {
            let delta_line = token.line - previous_line;
            let delta_start = if delta_line == 0 {
                token.start - previous_start
            } else {
                token.start
            };
            previous_line = token.line;
            previous_start = token.start;
            SemanticToken {
                delta_line,
                delta_start,
                length: token.length,
                token_type: token.token_type,
                token_modifiers_bitset: 0,
            }
        })
        .collect()
}

fn push_source_tokens(
    document: &DocumentState,
    source_start: usize,
    source_end: usize,
    token_type: u32,
    output: &mut Vec<AbsoluteSemanticToken>,
) {
    let mut segment_start = source_start;
    while segment_start < source_end {
        let line_break = document.text[segment_start..source_end]
            .find('\n')
            .map(|offset| segment_start + offset)
            .unwrap_or(source_end);
        let segment_end = if line_break > segment_start
            && document.text.as_bytes().get(line_break - 1) == Some(&b'\r')
        {
            line_break - 1
        } else {
            line_break
        };
        if segment_start < segment_end
            && let (Some(start), Some(end)) = (
                document.lines.position(&document.text, segment_start),
                document.lines.position(&document.text, segment_end),
            )
            && start.line == end.line
            && start.character < end.character
        {
            output.push(AbsoluteSemanticToken {
                line: start.line,
                start: start.character,
                length: end.character - start.character,
                token_type,
            });
        }
        if line_break == source_end {
            break;
        }
        segment_start = line_break + 1;
    }
}

fn semantic_token_type(kind: HighlightKind) -> u32 {
    match kind {
        HighlightKind::Keyword => 0,
        HighlightKind::Function => 1,
        HighlightKind::String => 2,
        HighlightKind::Number => 3,
        HighlightKind::Operator => 4,
        HighlightKind::Comment => 5,
        HighlightKind::Parameter => 6,
        HighlightKind::Identifier => 7,
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "sqlx_lsp=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
    let (service, socket) = LspService::new(|client| Backend {
        client,
        documents: DashMap::new(),
        schema: SchemaCache::default(),
        settings: RwLock::new(Settings::default()),
        workspace_root: RwLock::new(None),
        database: tokio::sync::RwLock::new(None),
        refresh_lock: tokio::sync::Mutex::new(()),
        semantic_refresh_supported: AtomicBool::new(false),
    });
    Server::new(stdin, stdout, socket).serve(service).await;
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower_lsp::lsp_types::TextDocumentContentChangePartial;

    #[test]
    fn incremental_newline_edit_reparses_and_rehighlights_the_query() {
        let original = r##"fn f() { sqlx::query!(r#"SELECT U.code FROM users AS U WHERE U.code = $1"#, id); }"##;
        let space_after_where = original.find("WHERE ").unwrap() + "WHERE".len();
        let original_document = DocumentState::new(original.into(), 1);
        let start = original_document
            .lines
            .position(original, space_after_where)
            .unwrap();
        let end = original_document
            .lines
            .position(original, space_after_where + 1)
            .unwrap();
        let change = TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
            TextDocumentContentChangePartial::new(
                Range {
                    start: Position {
                        line: start.line,
                        character: start.character,
                    },
                    end: Position {
                        line: end.line,
                        character: end.character,
                    },
                },
                None,
                "\n        ".into(),
            ),
        );

        let updated = apply_content_changes(original.into(), vec![change]).unwrap();
        let updated_document = DocumentState::new(updated, 2);
        let query = updated_document.rust.queries().first().unwrap();
        assert!(query.sql.contains("WHERE\n        U.code"));

        let mut line = 0;
        let mut start = 0;
        let has_identifier_after_newline =
            semantic_tokens(&updated_document).into_iter().any(|token| {
                line += token.delta_line;
                start = if token.delta_line == 0 {
                    start + token.delta_start
                } else {
                    token.delta_start
                };
                line == 1 && start == 8 && token.length == 1 && token.token_type == 7
            });
        assert!(has_identifier_after_newline);
    }

    #[test]
    fn applies_multiple_incremental_changes_in_protocol_order() {
        let changes = vec![
            TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
                TextDocumentContentChangePartial::new(
                    Range {
                        start: Position {
                            line: 0,
                            character: 1,
                        },
                        end: Position {
                            line: 0,
                            character: 1,
                        },
                    },
                    None,
                    "\n".into(),
                ),
            ),
            TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
                TextDocumentContentChangePartial::new(
                    Range {
                        start: Position {
                            line: 1,
                            character: 1,
                        },
                        end: Position {
                            line: 1,
                            character: 2,
                        },
                    },
                    None,
                    "X".into(),
                ),
            ),
        ];

        assert_eq!(
            apply_content_changes("abc".into(), changes).unwrap(),
            "a\nbX"
        );
    }

    #[test]
    fn stale_code_actions_cannot_execute_a_changed_query() {
        let original = DocumentState::new("sqlx::query!(\"SELECT 1\")".into(), 7);
        let source_offset = original.text.find("SELECT").unwrap();
        assert_eq!(
            query_for_execution(&original, source_offset, 7).as_deref(),
            Ok("SELECT 1")
        );

        let changed = DocumentState::new("sqlx::query!(\"DELETE FROM users\")".into(), 8);
        assert_eq!(
            query_for_execution(&changed, source_offset, 7),
            Err("the Rust document changed; invoke the code action again".into())
        );
    }

    #[test]
    fn semantic_tokens_exclude_crlf_line_delimiters() {
        let document = DocumentState::new("sqlx::query!(r#\"SELECT 'one\r\ntwo'\"#)".into(), 1);
        let tokens = semantic_tokens(&document);

        assert!(tokens.iter().all(|token| token.length > 0));
        assert!(tokens.iter().any(|token| token.delta_line == 1));
    }

    #[tokio::test]
    async fn result_documents_are_private_and_bounded() {
        let sequence = RESULT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "sqlx-lsp-result-test-{}-{sequence}",
            std::process::id()
        ));
        tokio::fs::create_dir(&directory).await.unwrap();

        let mut current = PathBuf::new();
        for index in 0..4 {
            current = directory.join(format!("result-{index}.md"));
            write_result_file(&current, "sensitive result")
                .await
                .unwrap();
        }
        prune_result_documents(&directory, &current, 2).await;

        let mut entries = tokio::fs::read_dir(&directory).await.unwrap();
        let mut retained = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            retained.push(entry.path());
        }
        assert_eq!(retained.len(), 2);
        assert!(retained.contains(&current));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = tokio::fs::metadata(&current)
                .await
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        tokio::fs::remove_dir_all(directory).await.unwrap();
    }
}
