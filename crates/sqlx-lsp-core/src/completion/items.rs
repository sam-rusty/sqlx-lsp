//! Turns resolved context into completion items: columns, relations, schemas,
//! keywords, functions, types, and enum values.

use std::collections::HashMap;
use std::ops::Range;

use crate::{Catalog, Relation, RelationKind, sql::BUILTIN_FUNCTIONS};

use super::{
    Completion, CompletionKind,
    context::Clause,
    matching::{match_keyword_case, match_name, unique_alias},
    scope::{ColumnInfo, Environment, ScopedRelation, relation_columns},
};

/// Types worth offering after `::` besides the catalog's user-defined ones.
pub(super) const BUILTIN_TYPES: &[&str] = &[
    "bigint",
    "boolean",
    "bytea",
    "date",
    "double precision",
    "inet",
    "int",
    "integer",
    "interval",
    "json",
    "jsonb",
    "numeric",
    "real",
    "smallint",
    "text",
    "time",
    "timestamp",
    "timestamptz",
    "uuid",
    "varchar",
];

/// Keywords that are grammatical at the cursor's clause. Small on purpose:
/// every entry a user does not want is noise.
pub(super) fn keywords_for(clause: Clause) -> &'static [&'static str] {
    match clause {
        Clause::StatementStart => &["SELECT", "INSERT INTO", "UPDATE", "DELETE FROM", "WITH"],
        Clause::WithList => &["AS"],
        Clause::SelectList => &["DISTINCT", "CASE", "AS", "FROM"],
        Clause::FromRelation | Clause::InsertTarget | Clause::UpdateTarget => &[],
        Clause::FromItem => &[
            "JOIN",
            "LEFT JOIN",
            "RIGHT JOIN",
            "FULL JOIN",
            "INNER JOIN",
            "CROSS JOIN",
            "ON",
            "USING",
            "AS",
            "WHERE",
            "GROUP BY",
            "ORDER BY",
            "LIMIT",
        ],
        Clause::Condition => &[
            "AND",
            "OR",
            "NOT",
            "IN",
            "IS NULL",
            "IS NOT NULL",
            "BETWEEN",
            "LIKE",
            "ILIKE",
            "EXISTS",
            "CASE",
            "GROUP BY",
            "ORDER BY",
            "LIMIT",
        ],
        Clause::GroupBy => &["HAVING", "ORDER BY", "LIMIT"],
        Clause::OrderBy => &[
            "ASC",
            "DESC",
            "NULLS FIRST",
            "NULLS LAST",
            "LIMIT",
            "OFFSET",
        ],
        Clause::Limit => &["OFFSET"],
        Clause::InsertItem => &["VALUES", "SELECT", "DEFAULT VALUES", "ON CONFLICT"],
        Clause::InsertColumns
        | Clause::ConflictTarget
        | Clause::UsingColumns
        | Clause::SetColumn => &[],
        Clause::ValuesList => &["ON CONFLICT", "RETURNING"],
        Clause::InsertValues => &["DEFAULT", "NULL"],
        Clause::UpdateItem => &["SET"],
        Clause::SetValue => &["NULL", "DEFAULT", "CASE"],
        Clause::Returning => &[],
        Clause::OnConflict => &["DO NOTHING", "DO UPDATE SET", "ON CONSTRAINT"],
        Clause::JoinUsing => &[],
        Clause::Unknown => &[],
    }
}

/// Whether column and function suggestions belong in this clause.
pub(super) fn is_value_clause(clause: Clause) -> bool {
    matches!(
        clause,
        Clause::SelectList
            | Clause::Condition
            | Clause::GroupBy
            | Clause::OrderBy
            | Clause::SetValue
            | Clause::Returning
            | Clause::InsertValues
    )
}

/// Whether relation (and schema / CTE) suggestions belong in this clause.
pub(super) fn is_relation_clause(clause: Clause) -> bool {
    matches!(
        clause,
        Clause::FromRelation | Clause::InsertTarget | Clause::UpdateTarget
    )
}

/// Whether only the DML target's columns belong in this clause.
pub(super) fn is_target_column_clause(clause: Clause) -> bool {
    matches!(
        clause,
        Clause::InsertColumns | Clause::SetColumn | Clause::ConflictTarget
    )
}

/// `use_ordinal` orders the columns by their position in the table instead of
/// alphabetically — the order people think in for INSERT lists and SET.
pub(super) fn add_column(
    prefix: &str,
    replace_range: Range<usize>,
    column: &ColumnInfo,
    use_ordinal: bool,
    output: &mut Vec<Completion>,
) {
    if match_name(&column.name, prefix).is_none() {
        return;
    }
    let detail = match &column.data_type {
        Some(data_type) => format!("column of {} ({data_type})", column.owner),
        None => format!("column of {}", column.owner),
    };
    output.push(Completion {
        label: column.name.clone(),
        insert_text: column.name.clone(),
        kind: CompletionKind::Column,
        detail: Some(detail),
        documentation: column_documentation(column),
        replace_range,
        sort_order: if use_ordinal { column.ordinal } else { None },
        ..Completion::default()
    });
}

fn column_documentation(column: &ColumnInfo) -> Option<String> {
    let mut lines = Vec::new();
    if let Some(comment) = &column.comment {
        lines.push(comment.clone());
    }
    if let Some(default) = &column.default {
        lines.push(format!("Default: {default}"));
    }
    if column.nullable == Some(false) {
        lines.push("NOT NULL".into());
    }
    if !column.enum_values.is_empty() {
        lines.push(format!("Values: {}", column.enum_values.join(", ")));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Columns of every relation in scope, plus each relation's alias (or name)
/// for qualifying. Following SQL's innermost-first name resolution, a column
/// is inserted qualified (`U.id`) only when its bare name would be ambiguous
/// in the cursor's own query, or when it belongs to an enclosing query;
/// columns of the cursor's query also rank above correlated ones.
pub(super) fn add_scope_values(
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    let mut innermost_counts: HashMap<String, usize> = HashMap::new();
    for scoped in scope.iter().filter(|scoped| scoped.depth == 0) {
        for column in relation_columns(environment, scoped) {
            *innermost_counts
                .entry(column.name.to_ascii_lowercase())
                .or_default() += 1;
        }
    }

    for scoped in scope {
        let display = scoped.display_name();
        if match_name(display, prefix).is_some() {
            output.push(Completion {
                label: display.to_string(),
                insert_text: display.to_string(),
                kind: CompletionKind::Alias,
                detail: Some(
                    match &scoped.alias {
                        Some(_) => "alias in scope",
                        None => "relation in scope",
                    }
                    .into(),
                ),
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
        for column in relation_columns(environment, scoped) {
            let before = output.len();
            add_column(prefix, replace_range.clone(), &column, false, output);
            let ambiguous_here = scoped.depth == 0
                && innermost_counts
                    .get(&column.name.to_ascii_lowercase())
                    .is_some_and(|&count| count > 1);
            for completion in &mut output[before..] {
                if ambiguous_here || scoped.depth > 0 {
                    completion.insert_text = format!("{display}.{}", completion.insert_text);
                }
                completion.sort_order = Some(scoped.depth);
            }
        }
    }
}

/// One item that expands to the full column list, DataGrip-style
/// (`SELECT * ⇥ SELECT id, name, email`). Columns are qualified when more
/// than one relation is in scope.
pub(super) fn add_column_list_expansion(
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    // Only the cursor's own query; expanding correlated relations' columns
    // would not be valid output columns here.
    let own: Vec<&ScopedRelation> = scope.iter().filter(|scoped| scoped.depth == 0).collect();
    let qualify = own.len() > 1;
    let mut names = Vec::new();
    for scoped in own {
        let display = scoped.display_name();
        for column in relation_columns(environment, scoped) {
            if qualify {
                names.push(format!("{display}.{}", column.name));
            } else {
                names.push(column.name);
            }
        }
    }
    if names.is_empty() {
        return;
    }
    let list = names.join(", ");
    output.push(Completion {
        label: format!("* ({} columns)", names.len()),
        insert_text: list,
        kind: CompletionKind::ColumnList,
        detail: Some("expand to explicit column list".into()),
        replace_range,
        ..Completion::default()
    });
}

/// SELECT-list aliases, for ORDER BY / GROUP BY.
pub(super) fn add_select_aliases(
    prefix: &str,
    replace_range: Range<usize>,
    aliases: &[String],
    output: &mut Vec<Completion>,
) {
    for alias in aliases {
        if match_name(alias, prefix).is_some() {
            output.push(Completion {
                label: alias.clone(),
                insert_text: alias.clone(),
                kind: CompletionKind::Alias,
                detail: Some("select list alias".into()),
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
}

pub(super) fn add_schemas(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    output: &mut Vec<Completion>,
) {
    for schema in catalog.schemas.values() {
        if match_name(&schema.name, prefix).is_some() {
            output.push(Completion {
                label: schema.name.clone(),
                insert_text: schema.name.clone(),
                kind: CompletionKind::Schema,
                detail: Some("schema".into()),
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
}

/// `alias_snippet` appends a tab-stopped default alias (`users ${1:u}`) for
/// FROM/JOIN positions.
pub(super) fn add_relations(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    alias_snippet: Option<&[&str]>,
    output: &mut Vec<Completion>,
) {
    for schema in catalog.schemas.values() {
        for relation in schema.relations.values() {
            if match_name(&relation.name, prefix).is_some() {
                output.push(relation_completion(
                    relation,
                    replace_range.clone(),
                    alias_snippet,
                ));
            }
        }
    }
}

pub(super) fn add_cte_names(
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    output: &mut Vec<Completion>,
) {
    for name in environment.cte_names() {
        if match_name(name, prefix).is_some() {
            output.push(Completion {
                label: name.to_string(),
                insert_text: name.to_string(),
                kind: CompletionKind::Table,
                detail: Some("common table expression".into()),
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
}

/// `alias_snippet` carries the alias names already used in the query; when
/// present, the completion appends a tab-stopped alias that avoids them.
pub(super) fn relation_completion(
    relation: &Relation,
    replace_range: Range<usize>,
    alias_snippet: Option<&[&str]>,
) -> Completion {
    let kind = match relation.kind {
        RelationKind::Table | RelationKind::ForeignTable => CompletionKind::Table,
        RelationKind::View | RelationKind::MaterializedView => CompletionKind::View,
    };
    let snippet = alias_snippet.map(|taken| {
        format!(
            "{} ${{1:{}}}",
            relation.name,
            unique_alias(&relation.name, taken)
        )
    });
    Completion {
        label: relation.name.clone(),
        insert_text: relation.name.clone(),
        snippet,
        kind,
        detail: Some(format!(
            "{} in schema {}",
            relation_kind_name(relation.kind),
            relation.schema
        )),
        documentation: relation.comment.clone(),
        replace_range,
        ..Completion::default()
    }
}

/// A full INSERT scaffold per relation: `users (name, status) VALUES ($1, $2)`
/// listing the columns a row must provide (NOT NULL without a default), or
/// every column when the relation has no such constraint.
pub(super) fn add_insert_scaffolds(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    output: &mut Vec<Completion>,
) {
    for schema in catalog.schemas.values() {
        for relation in schema.relations.values() {
            if relation.columns.is_empty() || match_name(&relation.name, prefix).is_none() {
                continue;
            }
            let required: Vec<&str> = relation
                .columns
                .iter()
                .filter(|column| !column.nullable && column.default.is_none())
                .map(|column| column.name.as_str())
                .collect();
            let columns: Vec<&str> = if required.is_empty() {
                relation
                    .columns
                    .iter()
                    .map(|column| column.name.as_str())
                    .collect()
            } else {
                required
            };
            let column_list = columns.join(", ");
            let tab_stops: Vec<String> = (1..=columns.len())
                .map(|index| format!("${index}"))
                .collect();
            output.push(Completion {
                label: format!("{} ({column_list}) VALUES (…)", relation.name),
                insert_text: format!("{} ({column_list}) VALUES ()", relation.name),
                snippet: Some(format!(
                    "{} ({column_list}) VALUES ({})",
                    relation.name,
                    tab_stops.join(", ")
                )),
                kind: CompletionKind::Scaffold,
                detail: Some(format!(
                    "insert scaffold for {}.{}",
                    relation.schema, relation.name
                )),
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
}

fn relation_kind_name(kind: RelationKind) -> &'static str {
    match kind {
        RelationKind::Table => "table",
        RelationKind::View => "view",
        RelationKind::MaterializedView => "materialized view",
        RelationKind::ForeignTable => "foreign table",
    }
}

pub(super) fn add_keywords(
    prefix: &str,
    replace_range: Range<usize>,
    words: &[&str],
    output: &mut Vec<Completion>,
) {
    output.extend(
        words
            .iter()
            .filter(|word| match_name(word, prefix).is_some())
            .map(|word| {
                let cased = match_keyword_case(word, prefix);
                let snippet = keyword_snippet(word, &cased);
                Completion {
                    label: cased.clone(),
                    insert_text: cased,
                    snippet,
                    kind: CompletionKind::Keyword,
                    replace_range: replace_range.clone(),
                    ..Completion::default()
                }
            }),
    );
}

/// Tab-stopped skeletons for keywords that open a multi-part construct.
fn keyword_snippet(word: &str, cased: &str) -> Option<String> {
    let template = match word {
        "CASE" => "CASE WHEN $1 THEN $2 ELSE $3 END",
        "BETWEEN" => "BETWEEN $1 AND $2",
        _ => return None,
    };
    Some(if cased.chars().any(|ch| ch.is_ascii_lowercase()) {
        template.to_ascii_lowercase()
    } else {
        template.to_string()
    })
}

pub(super) fn add_functions(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    output: &mut Vec<Completion>,
) {
    output.extend(
        BUILTIN_FUNCTIONS
            .iter()
            .filter(|word| match_name(word, prefix).is_some())
            .map(|word| {
                let cased = match_keyword_case(word, prefix);
                let snippet = builtin_function_snippet(word, &cased);
                Completion {
                    label: cased.clone(),
                    insert_text: cased,
                    snippet: Some(snippet),
                    kind: CompletionKind::Function,
                    replace_range: replace_range.clone(),
                    ..Completion::default()
                }
            }),
    );

    for function in catalog.functions.values() {
        if match_name(&function.name, prefix).is_none() {
            continue;
        }
        let snippet = if function.arguments.is_empty() {
            format!("{}()", function.name)
        } else {
            format!("{}($1)", function.name)
        };
        let mut documentation = format!("{}({})", function.name, function.arguments);
        if let Some(result) = &function.result {
            documentation.push_str(&format!(" → {result}"));
        }
        if let Some(comment) = &function.comment {
            documentation.push_str(&format!("\n{comment}"));
        }
        output.push(Completion {
            label: function.name.clone(),
            insert_text: function.name.clone(),
            snippet: Some(snippet),
            kind: CompletionKind::Function,
            detail: Some(format!("function in schema {}", function.schema)),
            documentation: Some(documentation),
            replace_range: replace_range.clone(),
            ..Completion::default()
        });
    }
}

/// Call snippets with useful tab stops per builtin; `$1` in the parens
/// otherwise.
fn builtin_function_snippet(word: &str, cased: &str) -> String {
    let template = match word {
        "COALESCE" | "NULLIF" | "GREATEST" | "LEAST" => "($1, $2)",
        "DATE_TRUNC" | "DATE_PART" => "('${1:day}', $2)",
        "TO_CHAR" => "($1, '${2:YYYY-MM-DD}')",
        "STRING_AGG" => "($1, '${2:, }')",
        "JSON_BUILD_OBJECT" => "('${1:key}', $2)",
        "LAG" | "LEAD" => "($1) OVER ($2)",
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" => "() OVER ($1)",
        "NOW" | "CURRENT_SCHEMA" => "()",
        _ => "($1)",
    };
    if cased.chars().any(|ch| ch.is_ascii_lowercase()) {
        format!("{cased}{}", template.to_ascii_lowercase())
    } else {
        format!("{cased}{template}")
    }
}

/// Type names for a `::` cast: user-defined enum types first, then builtins.
pub(super) fn add_types(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    output: &mut Vec<Completion>,
) {
    for sql_type in catalog.types.values() {
        if match_name(&sql_type.name, prefix).is_some() {
            let documentation = (!sql_type.enum_values.is_empty())
                .then(|| format!("Values: {}", sql_type.enum_values.join(", ")));
            output.push(Completion {
                label: sql_type.name.clone(),
                insert_text: sql_type.name.clone(),
                kind: CompletionKind::Type,
                detail: Some(format!("enum type in schema {}", sql_type.schema)),
                documentation,
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
    for name in BUILTIN_TYPES {
        if match_name(name, prefix).is_some() {
            output.push(Completion {
                label: (*name).into(),
                insert_text: (*name).into(),
                kind: CompletionKind::Type,
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
}
