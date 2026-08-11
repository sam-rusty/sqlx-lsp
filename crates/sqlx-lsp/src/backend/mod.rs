mod actions;
mod completion;
mod documents;
mod language_server;
mod schema;

use std::{
    path::PathBuf,
    sync::{RwLock, atomic::AtomicBool},
};

use dashmap::DashMap;
use sqlx_lsp_core::{SchemaCache, Settings};
use tower_lsp::Client;

use crate::document::DocumentState;

const REFRESH_SCHEMA_COMMAND: &str = "sqlx-lsp.refreshSchema";

#[derive(Debug)]
pub(crate) struct Backend {
    client: Client,
    documents: DashMap<String, DocumentState>,
    schema: SchemaCache,
    settings: RwLock<Settings>,
    workspace_root: RwLock<Option<PathBuf>>,
    refresh_lock: tokio::sync::Mutex<()>,
    semantic_refresh_supported: AtomicBool,
    snippet_supported: AtomicBool,
}

impl Backend {
    pub(crate) fn new(client: Client) -> Self {
        Self {
            client,
            documents: DashMap::new(),
            schema: SchemaCache::default(),
            settings: RwLock::new(Settings::default()),
            workspace_root: RwLock::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
            semantic_refresh_supported: AtomicBool::new(false),
            snippet_supported: AtomicBool::new(false),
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
