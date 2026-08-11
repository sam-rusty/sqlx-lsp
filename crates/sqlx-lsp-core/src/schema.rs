use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub schemas: BTreeMap<String, Schema>,
    /// User-defined types usable in casts, keyed by `(schema, name)`.
    pub types: BTreeMap<(String, String), SqlType>,
    /// User-defined functions, keyed by `(schema, name)`. Overloads collapse
    /// to one entry; completion only needs the name and a representative
    /// signature.
    pub functions: BTreeMap<(String, String), SqlFunction>,
}

/// A user-defined function or aggregate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlFunction {
    pub schema: String,
    pub name: String,
    /// Argument list as PostgreSQL prints it, e.g. `integer, text`.
    pub arguments: String,
    pub result: Option<String>,
    pub comment: Option<String>,
}

/// A named type such as an enum, usable in `::type` casts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlType {
    pub schema: String,
    pub name: String,
    pub enum_values: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schema {
    pub name: String,
    pub relations: BTreeMap<String, Relation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relation {
    pub schema: String,
    pub name: String,
    pub kind: RelationKind,
    pub columns: Vec<Column>,
    /// Column names of the primary key, in key order.
    pub primary_key: Vec<String>,
    pub foreign_keys: Vec<ForeignKey>,
    pub comment: Option<String>,
}

/// A foreign key from this relation to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    /// Referencing columns in the owning relation, in key order.
    pub columns: Vec<String>,
    pub referenced_schema: String,
    pub referenced_relation: String,
    /// Referenced columns, parallel to `columns`.
    pub referenced_columns: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelationKind {
    Table,
    View,
    MaterializedView,
    ForeignTable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub enum_values: Vec<String>,
    pub nullable: bool,
    pub ordinal: i32,
    /// The column's DEFAULT expression as PostgreSQL prints it.
    pub default: Option<String>,
    pub comment: Option<String>,
}

impl Catalog {
    pub fn schema(&self, name: &str) -> Option<&Schema> {
        self.schemas.get(name).or_else(|| {
            self.schemas
                .values()
                .find(|schema| eq_name(&schema.name, name))
        })
    }

    pub fn relation(&self, schema: &str, name: &str) -> Option<&Relation> {
        let schema = self.schema(schema)?;
        schema.relations.get(name).or_else(|| {
            schema
                .relations
                .values()
                .find(|relation| eq_name(&relation.name, name))
        })
    }

    pub fn type_named(&self, name: &str) -> Option<&SqlType> {
        let mut fallback = None;
        for sql_type in self.types.values() {
            if eq_name(&sql_type.name, name) {
                if sql_type.schema == "public" {
                    return Some(sql_type);
                }
                fallback.get_or_insert(sql_type);
            }
        }
        fallback
    }

    pub fn relation_in_search_path(&self, name: &str) -> Option<&Relation> {
        self.relation("public", name).or_else(|| {
            self.schemas.values().find_map(|schema| {
                schema.relations.get(name).or_else(|| {
                    schema
                        .relations
                        .values()
                        .find(|relation| eq_name(&relation.name, name))
                })
            })
        })
    }
}

fn eq_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_path_lookup_is_case_insensitive_outside_public() {
        let relation = Relation {
            schema: "Audit".into(),
            name: "Events".into(),
            kind: RelationKind::View,
            columns: Vec::new(),
            primary_key: Vec::new(),
            foreign_keys: Vec::new(),
            comment: None,
        };
        let catalog = Catalog {
            schemas: BTreeMap::from([(
                "Audit".into(),
                Schema {
                    name: "Audit".into(),
                    relations: BTreeMap::from([("Events".into(), relation)]),
                },
            )]),
            types: BTreeMap::new(),
            functions: BTreeMap::new(),
        };

        assert_eq!(
            catalog
                .relation_in_search_path("events")
                .map(|relation| relation.name.as_str()),
            Some("Events")
        );
    }
}
