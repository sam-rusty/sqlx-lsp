use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub schemas: BTreeMap<String, Schema>,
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
    pub nullable: bool,
    pub ordinal: i32,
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
        };
        let catalog = Catalog {
            schemas: BTreeMap::from([(
                "Audit".into(),
                Schema {
                    name: "Audit".into(),
                    relations: BTreeMap::from([("Events".into(), relation)]),
                },
            )]),
        };

        assert_eq!(
            catalog
                .relation_in_search_path("events")
                .map(|relation| relation.name.as_str()),
            Some("Events")
        );
    }
}
