use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use futures_util::TryStreamExt;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use thiserror::Error;

use crate::{Catalog, Column, ForeignKey, Relation, RelationKind, Schema, SqlFunction, SqlType};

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
    CASE WHEN t.typtype = 'e' THEN ARRAY(
        SELECT e.enumlabel::text
        FROM pg_catalog.pg_enum AS e
        WHERE e.enumtypid = t.oid
        ORDER BY e.enumsortorder
    ) END AS enum_values,
    NOT a.attnotnull AS nullable,
    a.attnum::int4 AS ordinal,
    pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) AS column_default,
    pg_catalog.col_description(c.oid, a.attnum) AS column_comment,
    pg_catalog.obj_description(c.oid, 'pg_class') AS relation_comment
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_attribute AS a
    ON a.attrelid = c.oid
   AND a.attnum > 0
   AND NOT a.attisdropped
LEFT JOIN pg_catalog.pg_type AS t ON t.oid = a.atttypid
LEFT JOIN pg_catalog.pg_attrdef AS ad
    ON ad.adrelid = c.oid
   AND ad.adnum = a.attnum
WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname, c.relname, a.attnum
"#;

const TYPES_SQL: &str = r#"
SELECT
    n.nspname AS schema_name,
    t.typname AS type_name,
    ARRAY(
        SELECT e.enumlabel::text
        FROM pg_catalog.pg_enum AS e
        WHERE e.enumtypid = t.oid
        ORDER BY e.enumsortorder
    ) AS enum_values
FROM pg_catalog.pg_type AS t
JOIN pg_catalog.pg_namespace AS n ON n.oid = t.typnamespace
WHERE t.typtype = 'e'
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname, t.typname
"#;

const KEYS_SQL: &str = r#"
SELECT
    n.nspname AS schema_name,
    c.relname AS relation_name,
    con.contype::text AS constraint_type,
    ARRAY(
        SELECT a.attname::text
        FROM unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
        JOIN pg_catalog.pg_attribute AS a
          ON a.attrelid = con.conrelid AND a.attnum = k.attnum
        ORDER BY k.ord
    ) AS columns,
    fn.nspname AS referenced_schema,
    fc.relname AS referenced_relation,
    CASE WHEN con.contype = 'f' THEN ARRAY(
        SELECT a.attname::text
        FROM unnest(con.confkey) WITH ORDINALITY AS k(attnum, ord)
        JOIN pg_catalog.pg_attribute AS a
          ON a.attrelid = con.confrelid AND a.attnum = k.attnum
        ORDER BY k.ord
    ) END AS referenced_columns
FROM pg_catalog.pg_constraint AS con
JOIN pg_catalog.pg_class AS c ON c.oid = con.conrelid
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_class AS fc ON fc.oid = con.confrelid
LEFT JOIN pg_catalog.pg_namespace AS fn ON fn.oid = fc.relnamespace
WHERE con.contype IN ('p', 'f')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname, c.relname, con.conname
"#;

const FUNCTIONS_SQL: &str = r#"
SELECT
    n.nspname AS schema_name,
    p.proname AS function_name,
    pg_catalog.pg_get_function_arguments(p.oid) AS arguments,
    pg_catalog.pg_get_function_result(p.oid) AS result,
    pg_catalog.obj_description(p.oid, 'pg_proc') AS comment
FROM pg_catalog.pg_proc AS p
JOIN pg_catalog.pg_namespace AS n ON n.oid = p.pronamespace
WHERE p.prokind IN ('f', 'a', 'w')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
  AND n.nspname NOT LIKE 'pg_temp_%'
ORDER BY n.nspname, p.proname
"#;

#[derive(Debug)]
pub struct PostgresDatabase {
    pool: PgPool,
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
            let relation_comment: Option<String> = row
                .try_get("relation_comment")
                .map_err(PostgresError::Schema)?;
            let relation = schema
                .relations
                .entry(relation_name.clone())
                .or_insert_with(|| Relation {
                    schema: schema_name.clone(),
                    name: relation_name,
                    kind,
                    columns: Vec::new(),
                    primary_key: Vec::new(),
                    foreign_keys: Vec::new(),
                    comment: relation_comment,
                });

            let column_name: Option<String> =
                row.try_get("column_name").map_err(PostgresError::Schema)?;
            if let Some(name) = column_name {
                relation.columns.push(Column {
                    name,
                    data_type: row.try_get("data_type").map_err(PostgresError::Schema)?,
                    enum_values: row
                        .try_get::<Option<Vec<String>>, _>("enum_values")
                        .map_err(PostgresError::Schema)?
                        .unwrap_or_default(),
                    nullable: row.try_get("nullable").map_err(PostgresError::Schema)?,
                    ordinal: row.try_get("ordinal").map_err(PostgresError::Schema)?,
                    default: row
                        .try_get("column_default")
                        .map_err(PostgresError::Schema)?,
                    comment: row
                        .try_get("column_comment")
                        .map_err(PostgresError::Schema)?,
                });
            }
        }

        let mut key_rows = sqlx::query(KEYS_SQL).fetch(&self.pool);
        while let Some(row) = key_rows.try_next().await.map_err(PostgresError::Schema)? {
            let schema_name: String = row.try_get("schema_name").map_err(PostgresError::Schema)?;
            let relation_name: String = row
                .try_get("relation_name")
                .map_err(PostgresError::Schema)?;
            let constraint_type: String = row
                .try_get("constraint_type")
                .map_err(PostgresError::Schema)?;
            let columns: Vec<String> = row.try_get("columns").map_err(PostgresError::Schema)?;
            let Some(relation) = catalog
                .schemas
                .get_mut(&schema_name)
                .and_then(|schema| schema.relations.get_mut(&relation_name))
            else {
                continue;
            };
            match constraint_type.as_str() {
                "p" => relation.primary_key = columns,
                "f" => {
                    let (
                        Some(referenced_schema),
                        Some(referenced_relation),
                        Some(referenced_columns),
                    ) = (
                        row.try_get::<Option<String>, _>("referenced_schema")
                            .map_err(PostgresError::Schema)?,
                        row.try_get::<Option<String>, _>("referenced_relation")
                            .map_err(PostgresError::Schema)?,
                        row.try_get::<Option<Vec<String>>, _>("referenced_columns")
                            .map_err(PostgresError::Schema)?,
                    )
                    else {
                        continue;
                    };
                    relation.foreign_keys.push(ForeignKey {
                        columns,
                        referenced_schema,
                        referenced_relation,
                        referenced_columns,
                    });
                }
                _ => {}
            }
        }

        let mut function_rows = sqlx::query(FUNCTIONS_SQL).fetch(&self.pool);
        while let Some(row) = function_rows
            .try_next()
            .await
            .map_err(PostgresError::Schema)?
        {
            let schema: String = row.try_get("schema_name").map_err(PostgresError::Schema)?;
            let name: String = row
                .try_get("function_name")
                .map_err(PostgresError::Schema)?;
            catalog.functions.insert(
                (schema.clone(), name.clone()),
                SqlFunction {
                    schema,
                    name,
                    arguments: row
                        .try_get::<Option<String>, _>("arguments")
                        .map_err(PostgresError::Schema)?
                        .unwrap_or_default(),
                    result: row.try_get("result").map_err(PostgresError::Schema)?,
                    comment: row.try_get("comment").map_err(PostgresError::Schema)?,
                },
            );
        }

        let mut type_rows = sqlx::query(TYPES_SQL).fetch(&self.pool);
        while let Some(row) = type_rows.try_next().await.map_err(PostgresError::Schema)? {
            let schema: String = row.try_get("schema_name").map_err(PostgresError::Schema)?;
            let name: String = row.try_get("type_name").map_err(PostgresError::Schema)?;
            catalog.types.insert(
                (schema.clone(), name.clone()),
                SqlType {
                    schema,
                    name,
                    enum_values: row
                        .try_get::<Option<Vec<String>>, _>("enum_values")
                        .map_err(PostgresError::Schema)?
                        .unwrap_or_default(),
                },
            );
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
