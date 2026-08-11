//! Foreign-key-aware join suggestions, DataGrip-style: after `JOIN` the
//! related tables come with their ON condition prefilled; after `ON` the
//! likely condition between the joined relations is offered whole.

use std::ops::Range;

use crate::{ForeignKey, Relation};

use super::{
    Completion, CompletionKind,
    matching::{match_name, unique_alias},
    scope::{Environment, ScopedRelation, eq_name, resolve_catalog_relation},
};

/// After `JOIN `: for every relation in scope, offer the relations related to
/// it by a foreign key, with alias and ON condition ready
/// (`orders o ON o.user_id = u.id`).
pub(super) fn add_join_relation_suggestions(
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    let taken_names: Vec<&str> = scope.iter().map(|scoped| scoped.display_name()).collect();
    for scoped in scope {
        let Some(relation) = resolve_catalog_relation(environment.catalog, scoped) else {
            continue;
        };
        let scoped_name = scoped.display_name();

        // Relations this one references: users via orders.user_id.
        for foreign_key in &relation.foreign_keys {
            if let Some(target) = environment.catalog.relation(
                &foreign_key.referenced_schema,
                &foreign_key.referenced_relation,
            ) {
                add_join_suggestion(
                    prefix,
                    replace_range.clone(),
                    target,
                    &foreign_key.referenced_columns,
                    scoped_name,
                    &foreign_key.columns,
                    &taken_names,
                    output,
                );
            }
        }

        // Relations referencing this one: orders via orders.user_id → users.
        for schema in environment.catalog.schemas.values() {
            for candidate in schema.relations.values() {
                for foreign_key in &candidate.foreign_keys {
                    if references(foreign_key, relation) {
                        add_join_suggestion(
                            prefix,
                            replace_range.clone(),
                            candidate,
                            &foreign_key.columns,
                            scoped_name,
                            &foreign_key.referenced_columns,
                            &taken_names,
                            output,
                        );
                    }
                }
            }
        }
    }
}

fn references(foreign_key: &ForeignKey, relation: &Relation) -> bool {
    eq_name(&foreign_key.referenced_schema, &relation.schema)
        && eq_name(&foreign_key.referenced_relation, &relation.name)
}

/// One `table alias ON alias.col = scoped.col` completion; multi-column keys
/// AND their column pairs. The alias avoids the names already in the query.
#[allow(clippy::too_many_arguments)]
fn add_join_suggestion(
    prefix: &str,
    replace_range: Range<usize>,
    target: &Relation,
    target_columns: &[String],
    scoped_name: &str,
    scoped_columns: &[String],
    taken_names: &[&str],
    output: &mut Vec<Completion>,
) {
    if match_name(&target.name, prefix).is_none()
        || target_columns.is_empty()
        || target_columns.len() != scoped_columns.len()
    {
        return;
    }
    let alias = unique_alias(&target.name, taken_names);
    let condition = join_condition(&alias, target_columns, scoped_name, scoped_columns);
    let insert_text = format!("{} {alias} ON {condition}", target.name);
    output.push(Completion {
        label: insert_text.clone(),
        insert_text,
        kind: CompletionKind::JoinCondition,
        detail: Some(format!("join on foreign key to {}", scoped_name)),
        replace_range,
        sort_order: Some(0),
        ..Completion::default()
    });
}

/// After `ON `: the foreign-key condition between any two relations in scope
/// (`o.user_id = u.id`).
pub(super) fn add_join_condition_suggestions(
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    for left in scope {
        let Some(left_relation) = resolve_catalog_relation(environment.catalog, left) else {
            continue;
        };
        for right in scope {
            if std::ptr::eq(left, right) {
                continue;
            }
            let Some(right_relation) = resolve_catalog_relation(environment.catalog, right) else {
                continue;
            };
            for foreign_key in &left_relation.foreign_keys {
                if !references(foreign_key, right_relation)
                    || foreign_key.columns.len() != foreign_key.referenced_columns.len()
                    || foreign_key.columns.is_empty()
                {
                    continue;
                }
                let condition = join_condition(
                    left.display_name(),
                    &foreign_key.columns,
                    right.display_name(),
                    &foreign_key.referenced_columns,
                );
                if match_name(&condition, prefix).is_none() {
                    continue;
                }
                output.push(Completion {
                    label: condition.clone(),
                    insert_text: condition,
                    kind: CompletionKind::JoinCondition,
                    detail: Some("foreign key join condition".into()),
                    replace_range: replace_range.clone(),
                    sort_order: Some(0),
                    ..Completion::default()
                });
            }
        }
    }
}

fn join_condition(
    left_name: &str,
    left_columns: &[String],
    right_name: &str,
    right_columns: &[String],
) -> String {
    left_columns
        .iter()
        .zip(right_columns)
        .map(|(left, right)| format!("{left_name}.{left} = {right_name}.{right}"))
        .collect::<Vec<_>>()
        .join(" AND ")
}
