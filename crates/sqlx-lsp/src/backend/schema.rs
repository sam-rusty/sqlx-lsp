use sqlx_lsp_core::{Catalog, PostgresDatabase, Settings};
use tower_lsp::lsp_types::MessageType;

use super::{Backend, read_lock, write_lock};

impl Backend {
    pub(super) async fn refresh_schema_with_message(&self) {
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

    pub(super) async fn refresh_schema(&self) -> Result<SchemaStats, String> {
        let _refresh = self.refresh_lock.lock().await;
        self.refresh_schema_locked().await
    }

    pub(super) async fn apply_settings_and_refresh(
        &self,
        settings: Settings,
    ) -> Result<Option<SchemaStats>, String> {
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

    pub(super) async fn connected_database(&self) -> Result<PostgresDatabase, String> {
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

    async fn refresh_schema_locked(&self) -> Result<SchemaStats, String> {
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

#[derive(Clone, Copy, Debug)]
pub(super) struct SchemaStats {
    pub(super) schemas: usize,
    pub(super) relations: usize,
    pub(super) columns: usize,
}

impl SchemaStats {
    fn from_catalog(catalog: &Catalog) -> Self {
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

    pub(super) fn message(self) -> String {
        format!(
            "sqlx-lsp loaded {} schemas, {} relations, and {} columns",
            self.schemas, self.relations, self.columns
        )
    }
}
