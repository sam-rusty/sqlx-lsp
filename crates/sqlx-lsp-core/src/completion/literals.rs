//! Enum value suggestions: inside string literals (`status = 'act|'`), inside
//! quoted identifiers used as strings, and at unquoted value positions
//! (`status = |`, where the quotes are inserted for the user).
//!
//! A value is only ever suggested when the expression pins down which column
//! (or `::cast`) the literal feeds — never speculatively.

use std::ops::Range;

use crate::sql::{SqlToken, SqlTokenKind};

use super::{
    Completion, CompletionKind,
    context::{is_name, next_significant, normalized_name, previous_significant},
    matching::match_name,
    scope::{ColumnInfo, Environment, ScopedRelation, columns_for_reference},
};

/// Adds the enum values valid at a string literal, filtered by `prefix`.
/// When the literal has no closing quote yet, the inserted text supplies it.
#[allow(clippy::too_many_arguments)]
pub(super) fn add_enum_values_for_literal(
    tokens: &[SqlToken],
    sql: &str,
    literal_index: usize,
    prefix: &str,
    replace_range: Range<usize>,
    quote: char,
    closed: bool,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    for (value, detail) in enum_values_at(tokens, sql, literal_index, environment, scope) {
        if match_name(&value, prefix).is_some() {
            let mut insert_text = escape_quoted_text(&value, quote);
            if !closed {
                insert_text.push(quote);
            }
            output.push(Completion {
                label: value.clone(),
                insert_text,
                kind: CompletionKind::EnumMember,
                detail: Some(detail),
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
}

/// Adds enum values at an unquoted value position, inserting them fully
/// quoted (`'active'`).
#[allow(clippy::too_many_arguments)]
pub(super) fn add_enum_values_unquoted(
    tokens: &[SqlToken],
    sql: &str,
    cursor_token_position: usize,
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    for (value, detail) in enum_values_at(tokens, sql, cursor_token_position, environment, scope) {
        if match_name(&value, prefix).is_some() {
            output.push(Completion {
                label: format!("'{value}'"),
                insert_text: format!("'{}'", escape_quoted_text(&value, '\'')),
                kind: CompletionKind::EnumMember,
                detail: Some(detail),
                replace_range: replace_range.clone(),
                ..Completion::default()
            });
        }
    }
}

/// Value suggestions typed by the column a comparison or VALUES position pins
/// down: TRUE/FALSE for booleans, NOW() for date/time columns.
#[allow(clippy::too_many_arguments)]
pub(super) fn add_typed_value_suggestions(
    tokens: &[SqlToken],
    sql: &str,
    cursor_token_position: usize,
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    let Some((qualifier, column_name)) =
        column_reference_for_literal(tokens, sql, cursor_token_position, environment)
    else {
        return;
    };
    for column in columns_for_reference(environment, scope, qualifier.as_deref(), &column_name) {
        let Some(data_type) = &column.data_type else {
            continue;
        };
        let suggestions: &[&str] = if data_type.starts_with("bool") {
            &["TRUE", "FALSE"]
        } else if data_type.starts_with("timestamp")
            || data_type.starts_with("date")
            || data_type.starts_with("time")
        {
            &["NOW()"]
        } else {
            &[]
        };
        for suggestion in suggestions {
            if match_name(suggestion, prefix).is_none() {
                continue;
            }
            output.push(Completion {
                label: (*suggestion).into(),
                insert_text: (*suggestion).into(),
                kind: CompletionKind::Keyword,
                detail: Some(format!(
                    "{data_type} value for {}.{}",
                    column.owner, column.name
                )),
                replace_range: replace_range.clone(),
                sort_order: Some(0),
                ..Completion::default()
            });
        }
    }
}

/// Enum values valid at token position `index`, with their detail text.
fn enum_values_at(
    tokens: &[SqlToken],
    sql: &str,
    index: usize,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
) -> Vec<(String, String)> {
    if let Some(sql_type_values) = cast_enum_values(tokens, sql, index, environment) {
        return sql_type_values;
    }

    let Some((qualifier, column_name)) =
        column_reference_for_literal(tokens, sql, index, environment)
    else {
        return Vec::new();
    };

    columns_for_reference(environment, scope, qualifier.as_deref(), &column_name)
        .into_iter()
        .flat_map(column_enum_values)
        .collect()
}

fn column_enum_values(column: ColumnInfo) -> Vec<(String, String)> {
    let type_name = column.data_type.clone().unwrap_or_else(|| "enum".into());
    column
        .enum_values
        .iter()
        .map(|value| {
            (
                value.clone(),
                format!("{type_name} value for {}.{}", column.owner, column.name),
            )
        })
        .collect()
}

/// `'|'::account_status` — the cast right after the literal names the type.
fn cast_enum_values(
    tokens: &[SqlToken],
    sql: &str,
    index: usize,
    environment: &Environment<'_>,
) -> Option<Vec<(String, String)>> {
    let cast = next_significant(tokens, index + 1)?;
    if tokens[cast].text(sql) != "::" {
        return None;
    }
    let type_index = next_significant(tokens, cast + 1)?;
    if !is_name(&tokens[type_index]) {
        return None;
    }
    let sql_type = environment
        .catalog
        .type_named(&normalized_name(tokens[type_index].text(sql)))?;
    Some(
        sql_type
            .enum_values
            .iter()
            .map(|value| {
                (
                    value.clone(),
                    format!("{} value ({} cast)", sql_type.name, sql_type.name),
                )
            })
            .collect(),
    )
}

fn column_reference_for_literal(
    tokens: &[SqlToken],
    sql: &str,
    literal_index: usize,
    environment: &Environment<'_>,
) -> Option<(Option<String>, String)> {
    direct_comparison_column_reference(tokens, sql, literal_index)
        .or_else(|| in_list_column_reference(tokens, sql, literal_index))
        .or_else(|| between_column_reference(tokens, sql, literal_index))
        .or_else(|| insert_value_column_reference(tokens, sql, literal_index, environment))
}

fn direct_comparison_column_reference(
    tokens: &[SqlToken],
    sql: &str,
    literal_index: usize,
) -> Option<(Option<String>, String)> {
    if let Some(operator_index) = previous_significant(tokens, literal_index)
        && is_comparison_operator(&tokens[operator_index], sql)
    {
        return column_reference_before(tokens, sql, operator_index);
    }

    let operator_index = next_significant(tokens, literal_index + 1)?;
    is_comparison_operator(&tokens[operator_index], sql)
        .then(|| column_reference_after(tokens, sql, operator_index + 1))?
}

fn is_comparison_operator(token: &SqlToken, sql: &str) -> bool {
    token.kind == SqlTokenKind::Operator
        && matches!(token.text(sql), "=" | "!=" | "<>" | "<" | "<=" | ">" | ">=")
}

fn in_list_column_reference(
    tokens: &[SqlToken],
    sql: &str,
    literal_index: usize,
) -> Option<(Option<String>, String)> {
    let mut depth = 0_u32;
    let mut opening_parenthesis = None;
    for index in (0..literal_index).rev() {
        match tokens[index].text(sql) {
            ")" => depth += 1,
            "(" if depth == 0 => {
                opening_parenthesis = Some(index);
                break;
            }
            "(" => depth -= 1,
            _ => {}
        }
    }

    let opening_parenthesis = opening_parenthesis?;
    let in_index = previous_significant(tokens, opening_parenthesis)?;
    if tokens[in_index].kind != SqlTokenKind::Keyword
        || !tokens[in_index].text(sql).eq_ignore_ascii_case("IN")
    {
        return None;
    }

    let mut reference_end = in_index;
    if let Some(not_index) = previous_significant(tokens, in_index)
        && tokens[not_index].kind == SqlTokenKind::Keyword
        && tokens[not_index].text(sql).eq_ignore_ascii_case("NOT")
    {
        reference_end = not_index;
    }
    column_reference_before(tokens, sql, reference_end)
}

fn between_column_reference(
    tokens: &[SqlToken],
    sql: &str,
    literal_index: usize,
) -> Option<(Option<String>, String)> {
    let previous = previous_significant(tokens, literal_index)?;
    if tokens[previous].kind == SqlTokenKind::Keyword
        && tokens[previous].text(sql).eq_ignore_ascii_case("BETWEEN")
    {
        return column_reference_before(tokens, sql, previous);
    }

    if tokens[previous].kind != SqlTokenKind::Keyword
        || !tokens[previous].text(sql).eq_ignore_ascii_case("AND")
    {
        return None;
    }

    (0..previous).rev().find_map(|index| {
        (tokens[index].kind == SqlTokenKind::Keyword
            && tokens[index].text(sql).eq_ignore_ascii_case("BETWEEN"))
        .then(|| column_reference_before(tokens, sql, index))?
    })
}

fn insert_value_column_reference(
    tokens: &[SqlToken],
    sql: &str,
    literal_index: usize,
    environment: &Environment<'_>,
) -> Option<(Option<String>, String)> {
    let row_opening = values_row_opening(tokens, sql, literal_index)?;
    let values_index = (0..row_opening).rev().find(|index| {
        tokens[*index].kind == SqlTokenKind::Keyword
            && tokens[*index].text(sql).eq_ignore_ascii_case("VALUES")
    })?;
    let insert_index = (0..values_index).rev().find(|index| {
        tokens[*index].kind == SqlTokenKind::Keyword
            && tokens[*index].text(sql).eq_ignore_ascii_case("INSERT")
    })?;
    let into_index = next_significant(tokens, insert_index + 1)?;
    if tokens[into_index].kind != SqlTokenKind::Keyword
        || !tokens[into_index].text(sql).eq_ignore_ascii_case("INTO")
    {
        return None;
    }

    let first_name = next_significant(tokens, into_index + 1)?;
    if !is_relation_name(&tokens[first_name]) {
        return None;
    }
    let mut relation_index = first_name;
    let mut schema_name = None;
    if let Some(dot_index) =
        next_significant(tokens, first_name + 1).filter(|index| tokens[*index].text(sql) == ".")
    {
        relation_index = next_significant(tokens, dot_index + 1)?;
        if !is_relation_name(&tokens[relation_index]) {
            return None;
        }
        schema_name = Some(normalized_name(tokens[first_name].text(sql)));
    }
    let relation_name = normalized_name(tokens[relation_index].text(sql));
    let value_position = comma_separated_position(tokens, sql, row_opening, literal_index);

    let column_list_opening =
        (relation_index + 1..values_index).find(|index| tokens[*index].text(sql) == "(");
    let column_name = if let Some(column_list_opening) = column_list_opening {
        comma_separated_name(tokens, sql, column_list_opening, value_position)?
    } else {
        let relation = schema_name
            .as_deref()
            .map(|schema| environment.catalog.relation(schema, &relation_name))
            .unwrap_or_else(|| environment.catalog.relation_in_search_path(&relation_name))?;
        relation.columns.get(value_position)?.name.clone()
    };

    Some((Some(relation_name), column_name))
}

fn values_row_opening(tokens: &[SqlToken], sql: &str, literal_index: usize) -> Option<usize> {
    let mut depth = 0_u32;
    for index in (0..literal_index).rev() {
        match tokens[index].text(sql) {
            ")" => depth += 1,
            "(" if depth > 0 => depth -= 1,
            "(" => {
                let previous = previous_significant(tokens, index)?;
                let begins_first_row = tokens[previous].kind == SqlTokenKind::Keyword
                    && tokens[previous].text(sql).eq_ignore_ascii_case("VALUES");
                let begins_later_row = tokens[previous].text(sql) == ","
                    && previous_significant(tokens, previous)
                        .is_some_and(|before_comma| tokens[before_comma].text(sql) == ")");
                if begins_first_row || begins_later_row {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn comma_separated_position(tokens: &[SqlToken], sql: &str, opening: usize, item: usize) -> usize {
    let mut depth = 0_u32;
    let mut position = 0;
    for token in &tokens[opening + 1..item] {
        match token.text(sql) {
            "(" | "[" => depth += 1,
            ")" | "]" if depth > 0 => depth -= 1,
            "," if depth == 0 => position += 1,
            _ => {}
        }
    }
    position
}

fn comma_separated_name(
    tokens: &[SqlToken],
    sql: &str,
    opening: usize,
    wanted_position: usize,
) -> Option<String> {
    let mut position = 0;
    for token in &tokens[opening + 1..] {
        match token.text(sql) {
            ")" => return None,
            "," => position += 1,
            _ if position == wanted_position && is_name(token) => {
                return Some(normalized_name(token.text(sql)));
            }
            _ => {}
        }
    }
    None
}

fn column_reference_before(
    tokens: &[SqlToken],
    sql: &str,
    before: usize,
) -> Option<(Option<String>, String)> {
    let column_index = previous_significant(tokens, before)?;
    column_reference_at(tokens, sql, column_index)
}

fn column_reference_after(
    tokens: &[SqlToken],
    sql: &str,
    start: usize,
) -> Option<(Option<String>, String)> {
    let first = next_significant(tokens, start)?;
    if !is_name(&tokens[first]) {
        return None;
    }

    let Some(dot) =
        next_significant(tokens, first + 1).filter(|index| tokens[*index].text(sql) == ".")
    else {
        return Some((None, normalized_name(tokens[first].text(sql))));
    };
    let column = next_significant(tokens, dot + 1)?;
    is_name(&tokens[column]).then(|| {
        (
            Some(normalized_name(tokens[first].text(sql))),
            normalized_name(tokens[column].text(sql)),
        )
    })
}

fn column_reference_at(
    tokens: &[SqlToken],
    sql: &str,
    column_index: usize,
) -> Option<(Option<String>, String)> {
    if !is_name(&tokens[column_index]) {
        return None;
    }
    let column_name = normalized_name(tokens[column_index].text(sql));

    let Some(dot_index) =
        previous_significant(tokens, column_index).filter(|index| tokens[*index].text(sql) == ".")
    else {
        return Some((None, column_name));
    };
    let qualifier_index = previous_significant(tokens, dot_index)?;
    is_name(&tokens[qualifier_index]).then(|| {
        (
            Some(normalized_name(tokens[qualifier_index].text(sql))),
            column_name,
        )
    })
}

fn is_relation_name(token: &SqlToken) -> bool {
    is_name(token) || token.kind == SqlTokenKind::Function
}

pub(super) fn unescape_quoted_text(text: &str, quote: char) -> String {
    let doubled = format!("{quote}{quote}");
    text.replace(&doubled, &quote.to_string())
}

pub(super) fn escape_quoted_text(text: &str, quote: char) -> String {
    text.replace(quote, &format!("{quote}{quote}"))
}
