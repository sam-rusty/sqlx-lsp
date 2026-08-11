use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use futures_util::TryStreamExt;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use thiserror::Error;

use crate::{Catalog, Column, Relation, RelationKind, Schema};

const SCHEMAS_SQL: &str = r#"
SELECT n.nspname AS schema_name
FROM pg_catalog.pg_namespace AS n
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname
"#;

const RELATIONS_SQL: &str = r#"
SELECT
    n.nspname AS schema_name,
    c.relname AS relation_name,
    c.relkind::text AS relation_kind,
    a.attname AS column_name,
    pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
    NOT a.attnotnull AS nullable,
    a.attnum::int4 AS ordinal
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_attribute AS a
    ON a.attrelid = c.oid
   AND a.attnum > 0
   AND NOT a.attisdropped
WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname, c.relname, a.attnum
"#;

#[derive(Clone, Debug)]
pub struct PostgresDatabase {
    pub(crate) pool: PgPool,
}

#[derive(Debug, Error)]
pub enum PostgresError {
    #[error("could not connect to PostgreSQL: {0}")]
    Connect(#[source] sqlx::Error),
    #[error("could not load the PostgreSQL schema: {0}")]
    Schema(#[source] sqlx::Error),
}

impl PostgresDatabase {
    pub async fn connect(database_url: &str) -> Result<Self, PostgresError> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(database_url)
            .await
            .map_err(PostgresError::Connect)?;
        Ok(Self { pool })
    }

    pub async fn load_catalog(&self) -> Result<Catalog, PostgresError> {
        let mut catalog = Catalog::default();
        let mut schema_rows = sqlx::query(SCHEMAS_SQL).fetch(&self.pool);
        while let Some(row) = schema_rows
            .try_next()
            .await
            .map_err(PostgresError::Schema)?
        {
            let name: String = row.try_get("schema_name").map_err(PostgresError::Schema)?;
            catalog.schemas.insert(
                name.clone(),
                Schema {
                    name,
                    relations: BTreeMap::new(),
                },
            );
        }

        drop(schema_rows);

        let mut relation_rows = sqlx::query(RELATIONS_SQL).fetch(&self.pool);
        while let Some(row) = relation_rows
            .try_next()
            .await
            .map_err(PostgresError::Schema)?
        {
            let schema_name: String = row.try_get("schema_name").map_err(PostgresError::Schema)?;
            let relation_name: String = row
                .try_get("relation_name")
                .map_err(PostgresError::Schema)?;
            let relation_kind: String = row
                .try_get("relation_kind")
                .map_err(PostgresError::Schema)?;
            let kind = match relation_kind.as_str() {
                "r" | "p" => RelationKind::Table,
                "v" => RelationKind::View,
                "m" => RelationKind::MaterializedView,
                "f" => RelationKind::ForeignTable,
                _ => continue,
            };

            let schema = catalog
                .schemas
                .entry(schema_name.clone())
                .or_insert_with(|| Schema {
                    name: schema_name.clone(),
                    relations: BTreeMap::new(),
                });
            let relation = schema
                .relations
                .entry(relation_name.clone())
                .or_insert_with(|| Relation {
                    schema: schema_name.clone(),
                    name: relation_name,
                    kind,
                    columns: Vec::new(),
                });

            let column_name: Option<String> =
                row.try_get("column_name").map_err(PostgresError::Schema)?;
            if let Some(name) = column_name {
                relation.columns.push(Column {
                    name,
                    data_type: row.try_get("data_type").map_err(PostgresError::Schema)?,
                    nullable: row.try_get("nullable").map_err(PostgresError::Schema)?,
                    ordinal: row.try_get("ordinal").map_err(PostgresError::Schema)?,
                });
            }
        }

        Ok(catalog)
    }
}

#[derive(Debug, Default)]
pub struct SchemaCache {
    catalog: RwLock<Arc<Catalog>>,
}

impl SchemaCache {
    pub fn snapshot(&self) -> Arc<Catalog> {
        self.catalog
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn replace(&self, catalog: Catalog) {
        *self
            .catalog
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(catalog);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_the_catalog_does_not_mutate_existing_snapshots() {
        let cache = SchemaCache::default();
        let old = cache.snapshot();
        let mut new = Catalog::default();
        new.schemas.insert(
            "public".into(),
            Schema {
                name: "public".into(),
                relations: BTreeMap::new(),
            },
        );

        cache.replace(new);
        assert!(old.schemas.is_empty());
        assert!(cache.snapshot().schemas.contains_key("public"));
    }
}
