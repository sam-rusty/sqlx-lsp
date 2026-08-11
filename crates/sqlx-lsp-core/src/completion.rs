use std::{cmp::Ordering, ops::Range};

use crate::{
    Catalog, Relation, RelationKind,
    sql::{BUILTIN_FUNCTIONS, COMPLETION_KEYWORDS, SqlToken, SqlTokenKind, lex_sql},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompletionKind {
    Keyword,
    Function,
    Schema,
    Table,
    View,
    Column,
    Alias,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    /// SQL byte range that the client should replace.
    pub replace_range: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Clause {
    Select,
    From,
    Join,
    Expression,
    GroupBy,
    OrderBy,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScopedRelation {
    schema: Option<String>,
    name: String,
    alias: Option<String>,
}

pub fn complete(sql: &str, cursor: usize, catalog: &Catalog) -> Vec<Completion> {
    if cursor > sql.len() || !sql.is_char_boundary(cursor) {
        return Vec::new();
    }

    let replace_start = identifier_prefix_start(sql, cursor);
    let replace_range = replace_start..cursor;
    let prefix = &sql[replace_range.clone()];
    let qualifier = qualifier_before(sql, replace_start);
    let tokens = lex_sql(sql);
    let nesting = TokenNesting::new(&tokens, sql, cursor);
    let scope = query_scope(&nesting, sql);

    let mut completions = Vec::new();
    if let Some(qualifier) = qualifier {
        complete_qualified(
            &qualifier,
            prefix,
            replace_range,
            catalog,
            &scope,
            &mut completions,
        );
    } else {
        let clause = clause_at_cursor(nesting.tokens_at_cursor(), sql, replace_start);
        match clause {
            Clause::From | Clause::Join => {
                add_schemas(prefix, replace_range.clone(), catalog, &mut completions);
                add_relations(prefix, replace_range.clone(), catalog, &mut completions);
            }
            Clause::Select | Clause::Expression | Clause::GroupBy | Clause::OrderBy => {
                add_scope_values(
                    prefix,
                    replace_range.clone(),
                    catalog,
                    &scope,
                    &mut completions,
                );
            }
            Clause::Other => {}
        }
        add_words(
            prefix,
            replace_range.clone(),
            COMPLETION_KEYWORDS,
            CompletionKind::Keyword,
            &mut completions,
        );
        add_words(
            prefix,
            replace_range,
            BUILTIN_FUNCTIONS,
            CompletionKind::Function,
            &mut completions,
        );
    }

    deduplicate_and_sort(completions)
}

fn complete_qualified(
    qualifier: &str,
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    if let Some(scoped) = scope.iter().find(|relation| {
        relation
            .alias
            .as_deref()
            .is_some_and(|alias| eq_name(alias, qualifier))
            || eq_name(&relation.name, qualifier)
    }) && let Some(relation) = resolve_relation(catalog, scoped)
    {
        add_columns(prefix, replace_range, relation, output);
        return;
    }

    if let Some(schema) = catalog.schema(qualifier) {
        for relation in schema.relations.values() {
            if starts_with_name(&relation.name, prefix) {
                output.push(relation_completion(relation, replace_range.clone()));
            }
        }
    }
}

fn add_scope_values(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    scope: &[ScopedRelation],
    output: &mut Vec<Completion>,
) {
    for scoped in scope {
        if let Some(alias) = &scoped.alias
            && starts_with_name(alias, prefix)
        {
            output.push(Completion {
                label: alias.clone(),
                kind: CompletionKind::Alias,
                detail: Some(format!("alias for {}", qualified_name(scoped))),
                replace_range: replace_range.clone(),
            });
        }
        if let Some(relation) = resolve_relation(catalog, scoped) {
            add_columns(prefix, replace_range.clone(), relation, output);
        }
    }
}

fn add_columns(
    prefix: &str,
    replace_range: Range<usize>,
    relation: &Relation,
    output: &mut Vec<Completion>,
) {
    for column in &relation.columns {
        if starts_with_name(&column.name, prefix) {
            output.push(Completion {
                label: column.name.clone(),
                kind: CompletionKind::Column,
                detail: Some(format!(
                    "column of {}.{} ({})",
                    relation.schema, relation.name, column.data_type
                )),
                replace_range: replace_range.clone(),
            });
        }
    }
}

fn add_schemas(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    output: &mut Vec<Completion>,
) {
    for schema in catalog.schemas.values() {
        if starts_with_name(&schema.name, prefix) {
            output.push(Completion {
                label: schema.name.clone(),
                kind: CompletionKind::Schema,
                detail: Some("PostgreSQL schema".into()),
                replace_range: replace_range.clone(),
            });
        }
    }
}

fn add_relations(
    prefix: &str,
    replace_range: Range<usize>,
    catalog: &Catalog,
    output: &mut Vec<Completion>,
) {
    for schema in catalog.schemas.values() {
        for relation in schema.relations.values() {
            if starts_with_name(&relation.name, prefix) {
                output.push(relation_completion(relation, replace_range.clone()));
            }
        }
    }
}

fn relation_completion(relation: &Relation, replace_range: Range<usize>) -> Completion {
    let kind = match relation.kind {
        RelationKind::Table | RelationKind::ForeignTable => CompletionKind::Table,
        RelationKind::View | RelationKind::MaterializedView => CompletionKind::View,
    };
    Completion {
        label: relation.name.clone(),
        kind,
        detail: Some(format!(
            "{} in schema {}",
            relation_kind_name(relation.kind),
            relation.schema
        )),
        replace_range,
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

fn add_words(
    prefix: &str,
    replace_range: Range<usize>,
    words: &[&str],
    kind: CompletionKind,
    output: &mut Vec<Completion>,
) {
    output.extend(
        words
            .iter()
            .filter(|word| starts_with_name(word, prefix))
            .map(|word| Completion {
                label: (*word).into(),
                kind,
                detail: None,
                replace_range: replace_range.clone(),
            }),
    );
}

fn query_scope(nesting: &TokenNesting<'_>, sql: &str) -> Vec<ScopedRelation> {
    let mut relations = Vec::new();

    // Inner relations shadow outer ones, while relations from enclosing queries remain
    // available for correlated subqueries. Sibling subqueries and CTE bodies are excluded.
    let mut group = Some(nesting.cursor_group);
    while let Some(current) = group {
        relations.extend(query_scope_at_nesting_level(&nesting.groups[current], sql));
        group = nesting.parents[current];
    }

    relations
}

fn query_scope_at_nesting_level(tokens: &[&SqlToken], sql: &str) -> Vec<ScopedRelation> {
    let mut relations = Vec::new();
    let mut index = 0;
    let mut in_from = false;

    while index < tokens.len() {
        let text = tokens[index].text(sql);
        if is_keyword_text(tokens, index, sql, "FROM")
            || is_keyword_text(tokens, index, sql, "JOIN")
        {
            in_from = true;
            if let Some((relation, next)) = parse_relation(tokens, sql, index + 1) {
                relations.push(relation);
                index = next;
                continue;
            }
        } else if in_from
            && text == ","
            && let Some((relation, next)) = parse_relation(tokens, sql, index + 1)
        {
            relations.push(relation);
            index = next;
            continue;
        } else if is_clause_boundary(tokens, index, sql) {
            in_from = false;
        }
        index += 1;
    }

    relations
}

struct TokenNesting<'a> {
    groups: Vec<Vec<&'a SqlToken>>,
    parents: Vec<Option<usize>>,
    cursor_group: usize,
}

impl<'a> TokenNesting<'a> {
    fn new(tokens: &'a [SqlToken], sql: &str, cursor: usize) -> Self {
        let mut groups = vec![Vec::new()];
        let mut parents = vec![None];
        let mut current = 0;
        let mut cursor_group = None;

        for token in tokens {
            if cursor_group.is_none() && token.range.start >= cursor {
                cursor_group = Some(current);
            }
            if token.text(sql) == ")" {
                current = parents[current].unwrap_or(0);
            }
            groups[current].push(token);
            if token.text(sql) == "(" {
                let child = groups.len();
                groups.push(Vec::new());
                parents.push(Some(current));
                current = child;
            }
        }

        Self {
            groups,
            parents,
            cursor_group: cursor_group.unwrap_or(current),
        }
    }

    fn tokens_at_cursor(&self) -> &[&'a SqlToken] {
        &self.groups[self.cursor_group]
    }
}

fn parse_relation(
    tokens: &[&SqlToken],
    sql: &str,
    start: usize,
) -> Option<(ScopedRelation, usize)> {
    let first = *tokens.get(start)?;
    if !is_name(first) {
        return None;
    }
    let first_name = normalized_name(first.text(sql));
    let mut index = start + 1;
    let (schema, name) = if tokens
        .get(index)
        .is_some_and(|token| token.text(sql) == ".")
        && tokens.get(index + 1).is_some_and(|token| is_name(token))
    {
        let name = normalized_name(tokens[index + 1].text(sql));
        index += 2;
        (Some(first_name), name)
    } else {
        (None, first_name)
    };

    let alias = if is_keyword_text(tokens, index, sql, "AS") {
        index += 1;
        let alias = *tokens.get(index).filter(|token| is_name(token))?;
        index += 1;
        Some(normalized_name(alias.text(sql)))
    } else if let Some(alias) = tokens.get(index).filter(|token| is_name(token)) {
        index += 1;
        Some(normalized_name(alias.text(sql)))
    } else {
        None
    };

    Some((
        ScopedRelation {
            schema,
            name,
            alias,
        },
        index,
    ))
}

fn clause_at_cursor(tokens: &[&SqlToken], sql: &str, cursor: usize) -> Clause {
    let mut clause = Clause::Other;
    let mut pending_group = false;
    let mut pending_order = false;
    for token in tokens {
        if token.range.start >= cursor {
            break;
        }
        if token.kind != SqlTokenKind::Keyword {
            continue;
        }
        let keyword = token.text(sql).to_ascii_uppercase();
        match keyword.as_str() {
            "SELECT" => clause = Clause::Select,
            "FROM" => clause = Clause::From,
            "JOIN" => clause = Clause::Join,
            "WHERE" | "ON" | "HAVING" => clause = Clause::Expression,
            "GROUP" => pending_group = true,
            "ORDER" => pending_order = true,
            "BY" if pending_group => {
                clause = Clause::GroupBy;
                pending_group = false;
            }
            "BY" if pending_order => {
                clause = Clause::OrderBy;
                pending_order = false;
            }
            "LIMIT" | "OFFSET" | "RETURNING" | "VALUES" | "SET" => clause = Clause::Other,
            _ => {}
        }
    }
    clause
}

fn qualifier_before(sql: &str, prefix_start: usize) -> Option<String> {
    if prefix_start == 0 || sql.as_bytes().get(prefix_start - 1) != Some(&b'.') {
        return None;
    }
    let qualifier_end = prefix_start - 1;
    let qualifier_start = identifier_prefix_start(sql, qualifier_end);
    (qualifier_start < qualifier_end).then(|| normalized_name(&sql[qualifier_start..qualifier_end]))
}

fn identifier_prefix_start(sql: &str, cursor: usize) -> usize {
    let mut start = cursor;
    while start > 0 {
        let ch = sql[..start].chars().next_back().unwrap();
        if ch == '_' || ch == '$' || ch.is_alphanumeric() {
            start -= ch.len_utf8();
        } else {
            break;
        }
    }
    start
}

fn resolve_relation<'a>(catalog: &'a Catalog, scoped: &ScopedRelation) -> Option<&'a Relation> {
    scoped
        .schema
        .as_deref()
        .map(|schema| catalog.relation(schema, &scoped.name))
        .unwrap_or_else(|| catalog.relation_in_search_path(&scoped.name))
}

fn normalized_name(name: &str) -> String {
    name.strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
        .map(|name| name.replace("\"\"", "\""))
        .unwrap_or_else(|| name.to_string())
}

fn qualified_name(relation: &ScopedRelation) -> String {
    relation
        .schema
        .as_deref()
        .map(|schema| format!("{schema}.{}", relation.name))
        .unwrap_or_else(|| relation.name.clone())
}

fn is_name(token: &SqlToken) -> bool {
    matches!(
        token.kind,
        SqlTokenKind::Identifier | SqlTokenKind::QuotedIdentifier
    )
}

fn is_keyword_text(tokens: &[&SqlToken], index: usize, sql: &str, expected: &str) -> bool {
    tokens.get(index).is_some_and(|token| {
        token.kind == SqlTokenKind::Keyword && token.text(sql).eq_ignore_ascii_case(expected)
    })
}

fn is_clause_boundary(tokens: &[&SqlToken], index: usize, sql: &str) -> bool {
    ["WHERE", "GROUP", "ORDER", "LIMIT", "OFFSET", "HAVING"]
        .iter()
        .any(|keyword| is_keyword_text(tokens, index, sql, keyword))
}

fn starts_with_name(candidate: &str, prefix: &str) -> bool {
    candidate
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

fn eq_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn deduplicate_and_sort(completions: Vec<Completion>) -> Vec<Completion> {
    let mut completions = completions;
    completions.sort_unstable_by(|left, right| {
        completion_priority(left.kind)
            .cmp(&completion_priority(right.kind))
            .then_with(|| cmp_name(&left.label, &right.label))
            .then_with(|| left.detail.cmp(&right.detail))
            .then_with(|| left.label.cmp(&right.label))
    });
    completions.dedup_by(|right, left| {
        left.kind == right.kind
            && left.label.eq_ignore_ascii_case(&right.label)
            && left.detail == right.detail
    });
    completions
}

fn cmp_name(left: &str, right: &str) -> Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}

fn completion_priority(kind: CompletionKind) -> u8 {
    match kind {
        CompletionKind::Column => 0,
        CompletionKind::Alias => 1,
        CompletionKind::Table | CompletionKind::View => 2,
        CompletionKind::Schema => 3,
        CompletionKind::Function => 4,
        CompletionKind::Keyword => 5,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{Column, Schema};

    use super::*;

    fn catalog() -> Catalog {
        let users = Relation {
            schema: "public".into(),
            name: "users".into(),
            kind: RelationKind::Table,
            columns: vec![
                column("id", "uuid", 1),
                column("name", "text", 2),
                column("email", "text", 3),
            ],
        };
        let orders = Relation {
            schema: "public".into(),
            name: "orders".into(),
            kind: RelationKind::Table,
            columns: vec![column("id", "bigint", 1), column("user_id", "uuid", 2)],
        };
        let events = Relation {
            schema: "audit".into(),
            name: "events".into(),
            kind: RelationKind::View,
            columns: vec![column("created_at", "timestamptz", 1)],
        };
        Catalog {
            schemas: BTreeMap::from([
                (
                    "public".into(),
                    Schema {
                        name: "public".into(),
                        relations: BTreeMap::from([
                            ("users".into(), users),
                            ("orders".into(), orders),
                        ]),
                    },
                ),
                (
                    "audit".into(),
                    Schema {
                        name: "audit".into(),
                        relations: BTreeMap::from([("events".into(), events)]),
                    },
                ),
            ]),
        }
    }

    fn column(name: &str, data_type: &str, ordinal: i32) -> Column {
        Column {
            name: name.into(),
            data_type: data_type.into(),
            nullable: false,
            ordinal,
        }
    }

    fn labels(sql: &str) -> Vec<String> {
        complete(sql, sql.len(), &catalog())
            .into_iter()
            .map(|completion| completion.label)
            .collect()
    }

    #[test]
    fn alias_dot_completes_only_that_relations_columns() {
        let sql = "SELECT U. FROM users AS U";
        let cursor = sql.find("U.").unwrap() + 2;
        let labels: Vec<_> = complete(sql, cursor, &catalog())
            .into_iter()
            .map(|completion| completion.label)
            .collect();
        assert_eq!(labels, ["email", "id", "name"]);
    }

    #[test]
    fn join_alias_uses_the_joined_relation() {
        let sql = "SELECT O. FROM users U JOIN orders O ON O.user_id = U.id";
        let cursor = sql.find("O.").unwrap() + 2;
        let labels: Vec<_> = complete(sql, cursor, &catalog())
            .into_iter()
            .map(|completion| completion.label)
            .collect();
        assert_eq!(labels, ["id", "user_id"]);
        assert!(!labels.is_empty());
    }

    #[test]
    fn from_completes_schemas_tables_and_views() {
        let labels = labels("SELECT * FROM ");
        assert!(labels.contains(&"public".into()));
        assert!(labels.contains(&"audit".into()));
        assert!(labels.contains(&"users".into()));
        assert!(labels.contains(&"events".into()));
    }

    #[test]
    fn schema_dot_completes_its_relations() {
        assert_eq!(labels("SELECT * FROM audit."), ["events"]);
    }

    #[test]
    fn expression_clauses_complete_columns() {
        for sql in [
            "SELECT * FROM users U WHERE na",
            "SELECT name FROM users U GROUP BY na",
            "SELECT name FROM users U ORDER BY na",
        ] {
            let completions = complete(sql, sql.len(), &catalog());
            let name = completions
                .iter()
                .find(|completion| completion.label == "name")
                .unwrap();
            assert_eq!(name.kind, CompletionKind::Column);
            assert_eq!(&sql[name.replace_range.clone()], "na");
        }
    }

    #[test]
    fn select_sees_aliases_declared_later_in_the_query() {
        let sql = "SELECT  FROM users AS U";
        let cursor = sql.find("  ").unwrap() + 1;
        let completions = complete(sql, cursor, &catalog());
        assert!(completions.iter().any(|completion| {
            completion.label == "U" && completion.kind == CompletionKind::Alias
        }));
        assert!(completions.iter().any(|completion| {
            completion.label == "COUNT" && completion.kind == CompletionKind::Function
        }));
    }

    #[test]
    fn main_query_does_not_see_relations_inside_a_cte() {
        let sql = "WITH recent AS (SELECT * FROM orders O) SELECT  FROM users U";
        let cursor = sql.rfind("SELECT  ").unwrap() + "SELECT ".len();
        let labels = complete(sql, cursor, &catalog())
            .into_iter()
            .map(|completion| completion.label)
            .collect::<Vec<_>>();

        assert!(labels.contains(&"name".into()));
        assert!(!labels.contains(&"user_id".into()));
    }

    #[test]
    fn correlated_subquery_sees_its_own_and_enclosing_relations() {
        let sql = "SELECT * FROM users U WHERE EXISTS (SELECT  FROM orders O)";
        let cursor = sql.rfind("SELECT  ").unwrap() + "SELECT ".len();
        let labels = complete(sql, cursor, &catalog())
            .into_iter()
            .map(|completion| completion.label)
            .collect::<Vec<_>>();

        assert!(labels.contains(&"user_id".into()));
        assert!(labels.contains(&"name".into()));
    }

    #[test]
    fn subquery_does_not_see_relations_from_a_sibling_subquery() {
        let sql = "SELECT * FROM users U WHERE EXISTS (SELECT 1 FROM orders O) \
                   AND EXISTS (SELECT  FROM audit.events E)";
        let cursor = sql.rfind("SELECT  ").unwrap() + "SELECT ".len();
        let labels = complete(sql, cursor, &catalog())
            .into_iter()
            .map(|completion| completion.label)
            .collect::<Vec<_>>();

        assert!(labels.contains(&"created_at".into()));
        assert!(labels.contains(&"name".into()));
        assert!(!labels.contains(&"user_id".into()));
    }

    #[test]
    fn nested_from_does_not_change_the_outer_select_clause() {
        let sql = "SELECT (SELECT id FROM orders),  FROM users";
        let cursor = sql.find("),  FROM").unwrap() + "), ".len();
        let completions = complete(sql, cursor, &catalog());

        assert!(completions.iter().any(|completion| {
            completion.label == "name" && completion.kind == CompletionKind::Column
        }));
        assert!(!completions.iter().any(|completion| {
            completion.label == "orders" && completion.kind == CompletionKind::Table
        }));
    }
}
