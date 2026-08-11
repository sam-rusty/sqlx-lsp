mod actions;
mod completion;
mod documents;
mod language_server;
mod query;
mod schema;

use std::{
    path::PathBuf,
    sync::{RwLock, atomic::AtomicBool},
};

use dashmap::DashMap;
use sqlx_lsp_core::{PostgresDatabase, SchemaCache, Settings};
use tower_lsp::Client;

use crate::document::DocumentState;

const REFRESH_SCHEMA_COMMAND: &str = "sqlx-lsp.refreshSchema";
const EXECUTE_QUERY_COMMAND: &str = "sqlx-lsp.executeQuery";
const CONFIRM_MUTATION_TITLE: &str = "Execute mutating query";

#[derive(Debug)]
pub(crate) struct Backend {
    client: Client,
    documents: DashMap<String, DocumentState>,
    schema: SchemaCache,
    settings: RwLock<Settings>,
    workspace_root: RwLock<Option<PathBuf>>,
    database: tokio::sync::RwLock<Option<PostgresDatabase>>,
    refresh_lock: tokio::sync::Mutex<()>,
    semantic_refresh_supported: AtomicBool,
}

impl Backend {
    pub(crate) fn new(client: Client) -> Self {
        Self {
            client,
            documents: DashMap::new(),
            schema: SchemaCache::default(),
            settings: RwLock::new(Settings::default()),
            workspace_root: RwLock::new(None),
            database: tokio::sync::RwLock::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
            semantic_refresh_supported: AtomicBool::new(false),
        }
    }
}

fn read_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
