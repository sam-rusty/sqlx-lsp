//! Context-aware SQL completion.
//!
//! Pipeline: [`context`] finds where the cursor is (nesting, clause, literal,
//! qualifier, cast), [`scope`] resolves which relations are visible there
//! (tables, CTEs, derived tables), [`items`] and [`literals`] produce the
//! suggestions that are grammatical at that spot, and [`ranking`] orders them.

mod context;
mod items;
mod joins;
mod literals;
mod matching;
mod ranking;
mod scope;

use std::ops::Range;

use crate::Catalog;
use crate::sql::{SqlToken, lex_sql};

use context::{
    Clause, ClauseContext, Nesting, cast_before, clause_at_cursor, cursor_in_opaque_token,
    identifier_prefix_start, keyword_continuations, keyword_immediately_before,
    literal_context_at_cursor, qualifier_chain_before, quoted_identifier_context_at_cursor,
};
use items::{
    add_column, add_column_list_expansion, add_cte_names, add_functions, add_insert_scaffolds,
    add_keywords, add_relations, add_schemas, add_scope_values, add_select_aliases, add_types,
    is_relation_clause, is_target_column_clause, is_value_clause, relation_completion,
};
use joins::{add_join_condition_suggestions, add_join_relation_suggestions};
use literals::{
    add_enum_values_for_literal, add_enum_values_unquoted, add_typed_value_suggestions,
    escape_quoted_text, unescape_quoted_text,
};
use matching::match_name;
use scope::{
    Environment, ScopedRelation, dml_target, query_scope, relation_columns, select_list_aliases,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CompletionKind {
    #[default]
    Keyword,
    Function,
    Schema,
    Table,
    View,
    Column,
    Alias,
    EnumMember,
    Type,
    /// A ready-made join clause or condition derived from foreign keys.
    JoinCondition,
    /// An expansion of `*` into the explicit column list.
    ColumnList,
    /// A multi-part statement scaffold, e.g. `users (name) VALUES ($1)`.
    Scaffold,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Completion {
    pub label: String,
    pub insert_text: String,
    /// Snippet form of `insert_text` (LSP snippet syntax), when tab stops
    /// improve on plain insertion, e.g. `COUNT($1)`.
    pub snippet: Option<String>,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    /// Longer companion text (comments, signatures, defaults) for the
    /// completion's documentation popup.
    pub documentation: Option<String>,
    /// SQL byte range that the client should replace.
    pub replace_range: Range<usize>,
    /// Explicit ordering within a kind (e.g. table column ordinal). Lower
    /// sorts first; `None` sorts after any `Some` and falls back to name.
    pub sort_order: Option<u32>,
    /// The client should preselect this item.
    pub preselect: bool,
}

pub fn complete(sql: &str, cursor: usize, catalog: &Catalog) -> Vec<Completion> {
    if cursor > sql.len() || !sql.is_char_boundary(cursor) {
        return Vec::new();
    }

    let tokens = lex_sql(sql);
    let nesting = Nesting::new(&tokens, sql, cursor);
    let environment = Environment::collect(&nesting, &tokens, sql, catalog);
    let scope = query_scope(&nesting, &tokens, sql, &environment, cursor);

    if let Some(literal) = literal_context_at_cursor(&tokens, sql, cursor) {
        let prefix = unescape_quoted_text(&sql[literal.prefix_range.clone()], '\'');
        let mut completions = Vec::new();
        add_enum_values_for_literal(
            &tokens,
            sql,
            literal.token_index,
            &prefix,
            literal.replace_range,
            '\'',
            literal.closed,
            &environment,
            &scope,
            &mut completions,
        );
        return ranking::deduplicate_and_sort(completions, &prefix);
    }

    if let Some(quoted) = quoted_identifier_context_at_cursor(&tokens, sql, cursor) {
        let prefix = unescape_quoted_text(&sql[quoted.prefix_range.clone()], '"');
        let completions = quoted_identifier_completions(
            sql,
            &tokens,
            &nesting,
            &environment,
            &scope,
            quoted.token_index,
            quoted.prefix_range,
            quoted.replace_range,
            quoted.closed,
            cursor,
        );
        return ranking::deduplicate_and_sort(completions, &prefix);
    }

    if cursor_in_opaque_token(&tokens, sql, cursor) {
        return Vec::new();
    }

    let replace_start = identifier_prefix_start(sql, cursor);
    let replace_range = replace_start..cursor;
    let prefix = &sql[replace_range.clone()];
    let mut completions = Vec::new();

    if cast_before(sql, replace_start) {
        add_types(prefix, replace_range, catalog, &mut completions);
        return ranking::deduplicate_and_sort(completions, prefix);
    }

    let qualifier_chain = qualifier_chain_before(sql, replace_start);
    if !qualifier_chain.is_empty() {
        complete_qualified(
            &qualifier_chain,
            prefix,
            replace_range,
            &environment,
            &scope,
            None,
            &mut completions,
        );
        return ranking::deduplicate_and_sort(completions, prefix);
    }

    if let Some(words) = keyword_continuations(&tokens, sql, replace_start) {
        add_keywords(prefix, replace_range.clone(), words, &mut completions);
        if !completions.is_empty() {
            return ranking::deduplicate_and_sort(completions, prefix);
        }
    }

    let ClauseContext {
        clause,
        offers_select,
    } = clause_at_cursor(&nesting, &tokens, sql, replace_start);

    add_identifier_items(
        clause,
        prefix,
        replace_range.clone(),
        &environment,
        &scope,
        &nesting,
        &tokens,
        sql,
        cursor,
        replace_start,
        None,
        &mut completions,
    );

    if is_value_clause(clause) || clause == Clause::InsertValues {
        add_functions(
            prefix,
            replace_range.clone(),
            environment.catalog,
            &mut completions,
        );
        let cursor_token_position = tokens
            .iter()
            .position(|token| token.range.start >= replace_start)
            .unwrap_or(tokens.len());
        add_enum_values_unquoted(
            &tokens,
            sql,
            cursor_token_position,
            prefix,
            replace_range.clone(),
            &environment,
            &scope,
            &mut completions,
        );
        add_typed_value_suggestions(
            &tokens,
            sql,
            cursor_token_position,
            prefix,
            replace_range.clone(),
            &environment,
            &scope,
            &mut completions,
        );
    }

    let keywords = items::keywords_for(clause);
    add_keywords(prefix, replace_range.clone(), keywords, &mut completions);
    if offers_select && !keywords.contains(&"SELECT") {
        add_keywords(prefix, replace_range, &["SELECT"], &mut completions);
    }

    ranking::deduplicate_and_sort(completions, prefix)
}

/// A quote context the completion is being inserted into: which quote
/// character to escape for, and whether the closing quote already exists
/// (when it does not, the inserted text supplies it).
#[derive(Clone, Copy)]
struct QuoteContext {
    quote: char,
    closed: bool,
}

impl QuoteContext {
    fn apply(self, completions: &mut [Completion]) {
        for completion in completions {
            completion.insert_text = escape_quoted_text(&completion.insert_text, self.quote);
            if !self.closed {
                completion.insert_text.push(self.quote);
            }
        }
    }
}

/// Identifier suggestions (columns, relations, schemas, CTEs) appropriate for
/// the clause. `quote_context` escapes inserted names for a quote context.
/// `anchor` is where the typed prefix (or quoted token) starts, used to see
/// which keyword the user just passed (JOIN, ON).
#[allow(clippy::too_many_arguments)]
fn add_identifier_items(
    clause: Clause,
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    cursor: usize,
    anchor: usize,
    quote_context: Option<QuoteContext>,
    output: &mut Vec<Completion>,
) {
    let before = output.len();
    let keyword_before = keyword_immediately_before(tokens, sql, anchor);

    if is_relation_clause(clause) {
        add_schemas(prefix, replace_range.clone(), environment.catalog, output);
        let taken_names: Vec<&str> = scope.iter().map(|scoped| scoped.display_name()).collect();
        add_relations(
            prefix,
            replace_range.clone(),
            environment.catalog,
            (clause == Clause::FromRelation).then_some(taken_names.as_slice()),
            output,
        );
        if clause == Clause::FromRelation {
            add_cte_names(prefix, replace_range.clone(), environment, output);
            if keyword_before.as_deref() == Some("JOIN") {
                add_join_relation_suggestions(
                    prefix,
                    replace_range.clone(),
                    environment,
                    scope,
                    output,
                );
            }
        }
        if clause == Clause::InsertTarget {
            add_insert_scaffolds(prefix, replace_range.clone(), environment.catalog, output);
        }
    } else if is_target_column_clause(clause) {
        if let Some(target) = dml_target(nesting, tokens, sql, cursor) {
            for column in relation_columns(environment, &target) {
                add_column(prefix, replace_range.clone(), &column, true, output);
            }
        }
    } else if clause == Clause::UsingColumns {
        for scoped in scope {
            for column in relation_columns(environment, scoped) {
                add_column(prefix, replace_range.clone(), &column, false, output);
            }
        }
    } else if is_value_clause(clause) && clause != Clause::InsertValues {
        add_scope_values(prefix, replace_range.clone(), environment, scope, output);
        if clause == Clause::SelectList && prefix.is_empty() {
            add_column_list_expansion(replace_range.clone(), environment, scope, output);
        }
        if matches!(clause, Clause::OrderBy | Clause::GroupBy) {
            let aliases = select_list_aliases(nesting, tokens, sql, cursor);
            add_select_aliases(prefix, replace_range.clone(), &aliases, output);
        }
        if clause == Clause::Condition && keyword_before.as_deref() == Some("ON") {
            add_join_condition_suggestions(prefix, replace_range, environment, scope, output);
        }
    }

    if let Some(quote_context) = quote_context {
        quote_context.apply(&mut output[before..]);
    }
}

#[allow(clippy::too_many_arguments)]
fn quoted_identifier_completions(
    sql: &str,
    tokens: &[SqlToken],
    nesting: &Nesting,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    token_index: usize,
    prefix_range: Range<usize>,
    replace_range: Range<usize>,
    closed: bool,
    cursor: usize,
) -> Vec<Completion> {
    let prefix = unescape_quoted_text(&sql[prefix_range], '"');
    let quote_context = QuoteContext { quote: '"', closed };
    let mut completions = Vec::new();

    // Some people write "active" meaning a string literal; keep enum values
    // working there.
    add_enum_values_for_literal(
        tokens,
        sql,
        token_index,
        &prefix,
        replace_range.clone(),
        '"',
        closed,
        environment,
        scope,
        &mut completions,
    );

    let token_start = tokens[token_index].range.start;
    let qualifier_chain = qualifier_chain_before(sql, token_start);
    if !qualifier_chain.is_empty() {
        complete_qualified(
            &qualifier_chain,
            &prefix,
            replace_range,
            environment,
            scope,
            Some(quote_context),
            &mut completions,
        );
        return completions;
    }

    let ClauseContext { clause, .. } = clause_at_cursor(nesting, tokens, sql, token_start);
    add_identifier_items(
        clause,
        &prefix,
        replace_range,
        environment,
        scope,
        nesting,
        tokens,
        sql,
        cursor,
        token_start,
        Some(quote_context),
        &mut completions,
    );
    completions
}

/// Completions after dotted qualifiers. One segment: the relation's columns
/// when the qualifier is in scope, otherwise the schema's relations. Two
/// segments (`schema.table.`): that catalog relation's columns.
fn complete_qualified(
    qualifiers: &[String],
    prefix: &str,
    replace_range: Range<usize>,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    quote_context: Option<QuoteContext>,
    output: &mut Vec<Completion>,
) {
    let before = output.len();

    match qualifiers {
        [qualifier] => {
            for scoped in scope.iter().filter(|scoped| scoped.matches(qualifier)) {
                for column in relation_columns(environment, scoped) {
                    add_column(prefix, replace_range.clone(), &column, false, output);
                }
            }

            if output.len() == before
                && let Some(schema) = environment.catalog.schema(qualifier)
            {
                for relation in schema.relations.values() {
                    if match_name(&relation.name, prefix).is_some() {
                        output.push(relation_completion(relation, replace_range.clone(), None));
                    }
                }
            }
        }
        [schema, table] => {
            if let Some(relation) = environment.catalog.relation(schema, table) {
                for column in &relation.columns {
                    let column = scope::ColumnInfo {
                        name: column.name.clone(),
                        data_type: Some(column.data_type.clone()),
                        enum_values: column.enum_values.clone(),
                        owner: format!("{}.{}", relation.schema, relation.name),
                        ordinal: u32::try_from(column.ordinal).ok(),
                        nullable: Some(column.nullable),
                        default: column.default.clone(),
                        comment: column.comment.clone(),
                    };
                    add_column(prefix, replace_range.clone(), &column, false, output);
                }
            }
        }
        _ => {}
    }

    if let Some(quote_context) = quote_context {
        quote_context.apply(&mut output[before..]);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{Column, ForeignKey, Relation, RelationKind, Schema, SqlType};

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
                enum_column(
                    "status",
                    "account_status",
                    4,
                    &["active", "archived", "on'hold"],
                ),
            ],
            primary_key: vec!["id".into()],
            foreign_keys: Vec::new(),
            comment: None,
        };
        let orders = Relation {
            schema: "public".into(),
            name: "orders".into(),
            kind: RelationKind::Table,
            columns: vec![column("id", "bigint", 1), column("user_id", "uuid", 2)],
            primary_key: vec!["id".into()],
            foreign_keys: vec![ForeignKey {
                columns: vec!["user_id".into()],
                referenced_schema: "public".into(),
                referenced_relation: "users".into(),
                referenced_columns: vec!["id".into()],
            }],
            comment: None,
        };
        let events = Relation {
            schema: "audit".into(),
            name: "events".into(),
            kind: RelationKind::View,
            columns: vec![column("created_at", "timestamptz", 1)],
            primary_key: Vec::new(),
            foreign_keys: Vec::new(),
            comment: None,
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
            types: BTreeMap::from([(
                ("public".into(), "account_status".into()),
                SqlType {
                    schema: "public".into(),
                    name: "account_status".into(),
                    enum_values: vec!["active".into(), "archived".into(), "on'hold".into()],
                },
            )]),
            functions: BTreeMap::new(),
        }
    }

    fn column(name: &str, data_type: &str, ordinal: i32) -> Column {
        Column {
            name: name.into(),
            data_type: data_type.into(),
            enum_values: Vec::new(),
            nullable: false,
            ordinal,
            default: None,
            comment: None,
        }
    }

    fn enum_column(name: &str, data_type: &str, ordinal: i32, values: &[&str]) -> Column {
        Column {
            name: name.into(),
            data_type: data_type.into(),
            enum_values: values.iter().map(|value| (*value).into()).collect(),
            nullable: false,
            ordinal,
            default: None,
            comment: None,
        }
    }

    fn complete_at_marker(marked_sql: &str) -> (String, Vec<Completion>) {
        let cursor = marked_sql.find('|').expect("test SQL has a cursor marker");
        let sql = marked_sql.replacen('|', "", 1);
        let completions = complete(&sql, cursor, &catalog());
        (sql, completions)
    }

    fn labels_at_marker(marked_sql: &str) -> Vec<String> {
        complete_at_marker(marked_sql)
            .1
            .into_iter()
            .map(|completion| completion.label)
            .collect()
    }

    fn labels(sql: &str) -> Vec<String> {
        complete(sql, sql.len(), &catalog())
            .into_iter()
            .map(|completion| completion.label)
            .collect()
    }

    #[test]
    fn alias_dot_completes_only_that_relations_columns() {
        assert_eq!(
            labels_at_marker("SELECT U.| FROM users AS U"),
            ["email", "id", "name", "status"]
        );
    }

    #[test]
    fn join_alias_uses_the_joined_relation() {
        assert_eq!(
            labels_at_marker("SELECT O.| FROM users U JOIN orders O ON O.user_id = U.id"),
            ["id", "user_id"]
        );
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
    fn from_does_not_suggest_unrelated_keywords_or_functions() {
        let labels = labels("SELECT * FROM ");
        assert!(!labels.contains(&"SELECT".into()));
        assert!(!labels.contains(&"WHERE".into()));
        assert!(!labels.contains(&"COUNT".into()));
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
        let (_, completions) = complete_at_marker("SELECT | FROM users AS U");
        assert!(completions.iter().any(|completion| {
            completion.label == "U" && completion.kind == CompletionKind::Alias
        }));
        assert!(completions.iter().any(|completion| {
            completion.label == "COUNT" && completion.kind == CompletionKind::Function
        }));
    }

    #[test]
    fn incomplete_alias_keeps_the_relation_in_scope() {
        let (_, completions) = complete_at_marker("SELECT | FROM users AS");
        assert!(completions.iter().any(|completion| {
            completion.label == "name" && completion.kind == CompletionKind::Column
        }));
    }

    #[test]
    fn main_query_does_not_see_relations_inside_a_cte() {
        let labels =
            labels_at_marker("WITH recent AS (SELECT * FROM orders O) SELECT | FROM users U");
        assert!(labels.contains(&"name".into()));
        assert!(!labels.contains(&"user_id".into()));
    }

    #[test]
    fn cte_name_completes_in_from() {
        let labels = labels_at_marker("WITH recent AS (SELECT * FROM orders) SELECT * FROM re|");
        assert!(labels.contains(&"recent".into()));
    }

    #[test]
    fn cte_columns_complete_through_its_name_and_alias() {
        assert_eq!(
            labels_at_marker("WITH recent AS (SELECT * FROM orders) SELECT recent.| FROM recent"),
            ["id", "user_id"]
        );
        let labels = labels_at_marker(
            "WITH recent AS (SELECT id, user_id FROM orders) SELECT | FROM recent",
        );
        assert!(labels.contains(&"user_id".into()));
    }

    #[test]
    fn cte_explicit_column_list_overrides_inferred_names() {
        assert_eq!(
            labels_at_marker(
                "WITH recent (order_id, buyer) AS (SELECT id, user_id FROM orders) \
                 SELECT recent.| FROM recent"
            ),
            ["buyer", "order_id"]
        );
    }

    #[test]
    fn derived_table_columns_complete_through_the_alias() {
        assert_eq!(
            labels_at_marker("SELECT t.| FROM (SELECT id, name AS full_name FROM users) t"),
            ["full_name", "id"]
        );
    }

    #[test]
    fn correlated_subquery_sees_its_own_and_enclosing_relations() {
        let labels =
            labels_at_marker("SELECT * FROM users U WHERE EXISTS (SELECT | FROM orders O)");
        assert!(labels.contains(&"user_id".into()));
        assert!(labels.contains(&"name".into()));
    }

    #[test]
    fn subquery_does_not_see_relations_from_a_sibling_subquery() {
        let labels = labels_at_marker(
            "SELECT * FROM users U WHERE EXISTS (SELECT 1 FROM orders O) \
             AND EXISTS (SELECT | FROM audit.events E)",
        );
        assert!(labels.contains(&"created_at".into()));
        assert!(labels.contains(&"name".into()));
        assert!(!labels.contains(&"user_id".into()));
    }

    #[test]
    fn union_arms_do_not_share_scope() {
        let labels = labels_at_marker("SELECT name FROM users WHERE | UNION SELECT id FROM orders");
        assert!(labels.contains(&"name".into()));
        assert!(!labels.contains(&"user_id".into()));

        let labels = labels_at_marker("SELECT name FROM users UNION SELECT id FROM orders WHERE |");
        assert!(labels.contains(&"user_id".into()));
        assert!(!labels.contains(&"name".into()));
    }

    #[test]
    fn nested_from_does_not_change_the_outer_select_clause() {
        let (_, completions) = complete_at_marker("SELECT (SELECT id FROM orders), | FROM users");
        assert!(completions.iter().any(|completion| {
            completion.label == "name" && completion.kind == CompletionKind::Column
        }));
        assert!(!completions.iter().any(|completion| {
            completion.label == "orders" && completion.kind == CompletionKind::Table
        }));
    }

    #[test]
    fn insert_into_completes_relations() {
        let labels = labels_at_marker("INSERT INTO us|");
        assert!(labels.contains(&"users".into()));
        assert!(!labels.contains(&"SELECT".into()));
    }

    #[test]
    fn after_a_from_relation_only_clause_keywords_follow() {
        let labels = labels_at_marker("SELECT * FROM users |");
        assert!(labels.contains(&"JOIN".into()));
        assert!(labels.contains(&"WHERE".into()));
        assert!(!labels.contains(&"orders".into()));
        assert!(!labels.contains(&"COUNT".into()));
    }

    #[test]
    fn insert_column_list_completes_target_columns_only() {
        let (_, completions) = complete_at_marker("INSERT INTO users (na|)");
        let labels: Vec<_> = completions
            .iter()
            .map(|completion| completion.label.as_str())
            .collect();
        assert_eq!(labels, ["name"]);
        assert_eq!(completions[0].kind, CompletionKind::Column);
    }

    #[test]
    fn update_set_completes_target_columns_only() {
        let labels = labels_at_marker("UPDATE users SET |");
        assert!(labels.contains(&"status".into()));
        assert!(!labels.contains(&"users".into()));
        assert!(!labels.contains(&"SELECT".into()));
    }

    #[test]
    fn set_value_offers_quoted_enum_values() {
        let labels = labels_at_marker("UPDATE users SET status = |");
        assert!(labels.contains(&"'active'".into()));
        assert!(labels.contains(&"NULL".into()));
    }

    #[test]
    fn where_comparison_offers_quoted_enum_values() {
        let (_, completions) = complete_at_marker("SELECT * FROM users WHERE status = ac|");
        let active = completions
            .iter()
            .find(|completion| completion.label == "'active'")
            .unwrap();
        assert_eq!(active.insert_text, "'active'");
        assert_eq!(active.kind, CompletionKind::EnumMember);
    }

    #[test]
    fn returning_completes_columns() {
        let labels = labels_at_marker("INSERT INTO users (name) VALUES ('Sam') RETURNING |");
        assert!(labels.contains(&"id".into()));
        assert!(labels.contains(&"status".into()));
    }

    #[test]
    fn on_conflict_target_completes_target_columns() {
        let labels = labels_at_marker("INSERT INTO users (name) VALUES ('Sam') ON CONFLICT (|)");
        assert!(labels.contains(&"email".into()));
        assert!(!labels.contains(&"user_id".into()));
    }

    #[test]
    fn do_update_set_completes_target_columns() {
        let labels = labels_at_marker(
            "INSERT INTO users (name) VALUES ('Sam') ON CONFLICT (email) DO UPDATE SET |",
        );
        assert!(labels.contains(&"status".into()));
    }

    #[test]
    fn join_using_completes_scope_columns() {
        let labels = labels_at_marker("SELECT * FROM users JOIN orders USING (|)");
        assert!(labels.contains(&"id".into()));
        assert!(labels.contains(&"user_id".into()));
    }

    #[test]
    fn cast_completes_type_names() {
        let (_, completions) = complete_at_marker("SELECT * FROM users WHERE status = $1::acc|");
        let account_status = completions
            .iter()
            .find(|completion| completion.label == "account_status")
            .unwrap();
        assert_eq!(account_status.kind, CompletionKind::Type);

        let labels = labels_at_marker("SELECT id::|");
        assert!(labels.contains(&"bigint".into()));
        assert!(labels.contains(&"account_status".into()));
    }

    #[test]
    fn literal_before_cast_completes_the_types_enum_values() {
        assert_eq!(
            labels_at_marker("SELECT '|'::account_status"),
            ["active", "archived", "on'hold"]
        );
    }

    #[test]
    fn keyword_continuations_complete_multi_word_keywords() {
        assert_eq!(labels_at_marker("SELECT name FROM users GROUP |"), ["BY"]);
        assert_eq!(
            labels_at_marker("SELECT * FROM users LEFT |"),
            ["JOIN", "OUTER JOIN"]
        );
        assert_eq!(
            labels_at_marker("SELECT * FROM users WHERE name IS |"),
            ["DISTINCT FROM", "NOT NULL", "NULL"]
        );
    }

    #[test]
    fn statement_start_offers_statement_keywords_only() {
        let labels = labels_at_marker("|");
        assert!(labels.contains(&"SELECT".into()));
        assert!(labels.contains(&"INSERT INTO".into()));
        assert!(!labels.contains(&"AND".into()));
        assert!(!labels.contains(&"COUNT".into()));
    }

    #[test]
    fn comments_do_not_complete_even_at_end_of_input() {
        for sql in [
            "SELECT 1 -- no completions he|",
            "SELECT 1 /* block comment|",
        ] {
            let (_, completions) = complete_at_marker(sql);
            assert!(completions.is_empty(), "unexpected completions for {sql}");
        }
    }

    #[test]
    fn custom_text_literals_do_not_complete_sql_words() {
        for sql in [
            "SELECT * FROM users WHERE name IN ('|')",
            "SELECT * FROM users WHERE name IN ('A|')",
        ] {
            let (_, completions) = complete_at_marker(sql);
            assert!(completions.is_empty(), "unexpected completions for {sql}");
        }
    }

    #[test]
    fn quoted_identifier_completes_column_names() {
        let (_, completions) = complete_at_marker(r#"SELECT "na|" FROM users"#);
        let name = completions
            .iter()
            .find(|completion| completion.label == "name")
            .unwrap();
        assert_eq!(name.kind, CompletionKind::Column);
        assert_eq!(name.insert_text, "name");
    }

    #[test]
    fn enum_literals_complete_only_the_columns_variants() {
        for sql in [
            "SELECT * FROM users WHERE status IN ('|')",
            "SELECT * FROM users WHERE status NOT IN ('|')",
        ] {
            let (_, completions) = complete_at_marker(sql);
            assert_eq!(
                completions
                    .iter()
                    .map(|completion| completion.label.as_str())
                    .collect::<Vec<_>>(),
                ["active", "archived", "on'hold"]
            );
            assert!(
                completions
                    .iter()
                    .all(|completion| completion.kind == CompletionKind::EnumMember)
            );
        }
    }

    #[test]
    fn quoted_identifier_still_offers_enum_values_first() {
        let (_, completions) = complete_at_marker(r#"SELECT * FROM users WHERE status IN ("|")"#);
        let enum_labels: Vec<_> = completions
            .iter()
            .take_while(|completion| completion.kind == CompletionKind::EnumMember)
            .map(|completion| completion.label.as_str())
            .collect();
        assert_eq!(enum_labels, ["active", "archived", "on'hold"]);
    }

    #[test]
    fn enum_literals_complete_in_direct_comparisons() {
        for sql in [
            "SELECT * FROM users WHERE status = '|'",
            "SELECT * FROM users U WHERE U.status <> '|'",
            "SELECT * FROM users U WHERE '|' = U.status",
            "UPDATE users SET status = '|'",
        ] {
            let (_, completions) = complete_at_marker(sql);
            assert_eq!(
                completions
                    .iter()
                    .map(|completion| completion.label.as_str())
                    .collect::<Vec<_>>(),
                ["active", "archived", "on'hold"],
                "wrong enum completions for {sql}"
            );
        }
    }

    #[test]
    fn enum_literals_complete_for_both_between_bounds() {
        for sql in [
            "SELECT * FROM users WHERE status BETWEEN '|' AND 'archived'",
            "SELECT * FROM users WHERE status BETWEEN 'active' AND '|'",
        ] {
            let (_, completions) = complete_at_marker(sql);
            assert!(
                completions
                    .iter()
                    .all(|completion| completion.kind == CompletionKind::EnumMember),
                "unexpected completion kind for {sql}"
            );
            assert_eq!(completions.len(), 3, "missing enum values for {sql}");
        }
    }

    #[test]
    fn non_enum_literals_still_do_not_complete_in_comparisons() {
        for sql in [
            "SELECT * FROM users WHERE name = '|'",
            "SELECT * FROM users WHERE '|' <> name",
        ] {
            let (_, completions) = complete_at_marker(sql);
            assert!(completions.is_empty(), "unexpected completions for {sql}");
        }
    }

    #[test]
    fn enum_literals_complete_in_insert_values() {
        for sql in [
            "INSERT INTO users (name, status) VALUES ('Sam', '|')",
            "INSERT INTO public.users (status) VALUES ('active'), ('|')",
            "INSERT INTO users VALUES ($1, $2, $3, '|')",
            "INSERT INTO users (name, status) VALUES ('Sam', COALESCE('|', 'active'))",
        ] {
            let (_, completions) = complete_at_marker(sql);
            assert_eq!(
                completions
                    .iter()
                    .map(|completion| completion.label.as_str())
                    .collect::<Vec<_>>(),
                ["active", "archived", "on'hold"],
                "wrong enum completions for {sql}"
            );
        }
    }

    #[test]
    fn non_enum_insert_values_do_not_complete() {
        let (_, completions) =
            complete_at_marker("INSERT INTO users (name, status) VALUES ('|', 'active')");
        assert!(completions.is_empty());
    }

    #[test]
    fn enum_completion_filters_and_replaces_the_literal_contents() {
        let (sql, completions) =
            complete_at_marker("SELECT * FROM users U WHERE U.status IN ('ac|')");
        assert_eq!(completions.len(), 1);
        let completion = &completions[0];
        assert_eq!(completion.label, "active");
        assert_eq!(completion.insert_text, "active");
        assert_eq!(&sql[completion.replace_range.clone()], "ac");
    }

    #[test]
    fn unterminated_literal_supplies_the_closing_quote() {
        let (sql, completions) = complete_at_marker("SELECT * FROM users WHERE status = 'ac|");
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].insert_text, "active'");
        assert_eq!(&sql[completions[0].replace_range.clone()], "ac");
    }

    #[test]
    fn unterminated_literal_leaves_trailing_formatting_untouched() {
        // The unterminated string swallows the newline and indentation; the
        // edit must stop at the cursor instead of dragging them away.
        let (sql, completions) = complete_at_marker("SELECT * FROM users WHERE status = 'ac|\n  ");
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].insert_text, "active'");
        assert_eq!(&sql[completions[0].replace_range.clone()], "ac");
    }

    #[test]
    fn terminated_literal_does_not_double_the_closing_quote() {
        let (_, completions) = complete_at_marker("SELECT * FROM users WHERE status = 'ac|'");
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].insert_text, "active");
    }

    #[test]
    fn unterminated_quoted_identifier_supplies_the_closing_quote() {
        let (_, completions) = complete_at_marker(r#"SELECT * FROM users WHERE "na|"#);
        let name = completions
            .iter()
            .find(|completion| completion.label == "name")
            .unwrap();
        assert_eq!(name.insert_text, "name\"");
    }

    #[test]
    fn enum_completion_escapes_quotes_in_inserted_text() {
        let (_, completions) = complete_at_marker("SELECT * FROM users WHERE status IN ('on|')");
        let completion = completions
            .iter()
            .find(|completion| completion.label == "on'hold")
            .unwrap();
        assert_eq!(completion.insert_text, "on''hold");
    }

    #[test]
    fn functions_carry_call_snippets() {
        let (_, completions) = complete_at_marker("SELECT COU| FROM users");
        let count = completions
            .iter()
            .find(|completion| completion.label == "COUNT")
            .unwrap();
        assert_eq!(count.snippet.as_deref(), Some("COUNT($1)"));
    }

    #[test]
    fn lowercase_prefix_yields_lowercase_keywords_and_functions() {
        let (_, completions) = complete_at_marker("SELECT cou| FROM users");
        let count = completions
            .iter()
            .find(|completion| completion.label == "count")
            .unwrap();
        assert_eq!(count.snippet.as_deref(), Some("count($1)"));

        let labels = labels_at_marker("sel|");
        assert!(labels.contains(&"select".into()));
    }

    #[test]
    fn join_offers_foreign_key_related_tables_with_condition() {
        let (_, completions) = complete_at_marker("SELECT * FROM users U JOIN |");
        let join = completions
            .iter()
            .find(|completion| completion.kind == CompletionKind::JoinCondition)
            .unwrap();
        assert_eq!(join.insert_text, "orders O ON O.user_id = U.id");

        let (_, completions) = complete_at_marker("SELECT * FROM orders O JOIN |");
        let join = completions
            .iter()
            .find(|completion| completion.kind == CompletionKind::JoinCondition)
            .unwrap();
        assert_eq!(join.insert_text, "users U ON U.id = O.user_id");
    }

    #[test]
    fn join_suggestions_avoid_taken_aliases() {
        // O is taken, so a second join on orders gets O2.
        let (_, completions) =
            complete_at_marker("SELECT * FROM users U JOIN orders O ON O.user_id = U.id JOIN |");
        let join = completions
            .iter()
            .find(|completion| {
                completion.kind == CompletionKind::JoinCondition
                    && completion.insert_text.starts_with("orders")
            })
            .unwrap();
        assert_eq!(join.insert_text, "orders O2 ON O2.user_id = U.id");
    }

    #[test]
    fn on_offers_the_foreign_key_condition() {
        let (_, completions) = complete_at_marker("SELECT * FROM users U JOIN orders O ON |");
        let condition = completions
            .iter()
            .find(|completion| completion.kind == CompletionKind::JoinCondition)
            .unwrap();
        assert_eq!(condition.insert_text, "O.user_id = U.id");
    }

    #[test]
    fn word_initials_and_substrings_match_fuzzily() {
        let (_, completions) = complete_at_marker("SELECT uid| FROM orders");
        assert!(completions.iter().any(|completion| {
            completion.label == "user_id" && completion.kind == CompletionKind::Column
        }));

        let (_, completions) = complete_at_marker("SELECT mail| FROM users");
        assert!(completions.iter().any(|completion| {
            completion.label == "email" && completion.kind == CompletionKind::Column
        }));
    }

    #[test]
    fn prefix_matches_rank_before_fuzzy_matches() {
        // "id" is a prefix of "id" and only a substring of "user_id".
        let (_, completions) = complete_at_marker("SELECT id| FROM orders");
        let columns: Vec<_> = completions
            .iter()
            .filter(|completion| completion.kind == CompletionKind::Column)
            .map(|completion| completion.label.as_str())
            .collect();
        assert_eq!(columns, ["id", "user_id"]);
    }

    #[test]
    fn from_relations_carry_alias_snippets() {
        let (_, completions) = complete_at_marker("SELECT * FROM use|");
        let users = completions
            .iter()
            .find(|completion| completion.label == "users")
            .unwrap();
        assert_eq!(users.snippet.as_deref(), Some("users ${1:U}"));
    }

    #[test]
    fn alias_snippets_avoid_aliases_taken_anywhere_in_the_query() {
        // The outer query holds U; a self-join or subquery on users gets U2.
        let (_, completions) =
            complete_at_marker("SELECT * FROM users U WHERE U.id IN (SELECT user_id FROM use|)");
        let users = completions
            .iter()
            .find(|completion| completion.label == "users")
            .unwrap();
        assert_eq!(users.snippet.as_deref(), Some("users ${1:U2}"));
    }

    #[test]
    fn insert_target_has_no_alias_snippet_but_offers_scaffold() {
        let (_, completions) = complete_at_marker("INSERT INTO use|");
        let users = completions
            .iter()
            .find(|completion| completion.label == "users")
            .unwrap();
        assert_eq!(users.snippet, None);

        let scaffold = completions
            .iter()
            .find(|completion| completion.kind == CompletionKind::Scaffold)
            .unwrap();
        assert_eq!(
            scaffold.snippet.as_deref(),
            Some("users (id, name, email, status) VALUES ($1, $2, $3, $4)")
        );
    }

    #[test]
    fn subquery_columns_prefer_the_inner_query_and_stay_unqualified() {
        // `name` exists on users both inside and outside the subquery; SQL
        // resolves the inner one, so the completion must not qualify it with
        // the outer alias.
        let (_, completions) = complete_at_marker(
            "SELECT U.name FROM users U JOIN orders O ON O.user_id = U.id \
             WHERE O.user_id IN (SELECT na| FROM users U2)",
        );
        let name = completions
            .iter()
            .find(|completion| completion.label == "name")
            .unwrap();
        assert_eq!(name.insert_text, "name");
    }

    #[test]
    fn correlated_columns_insert_qualified_and_rank_after_inner_columns() {
        let (_, completions) =
            complete_at_marker("SELECT U.name FROM users U WHERE U.id IN (SELECT | FROM orders O)");
        // user_id is unique to the inner orders: unqualified, first.
        let user_id = completions
            .iter()
            .find(|completion| completion.label == "user_id")
            .unwrap();
        assert_eq!(user_id.insert_text, "user_id");
        // email comes from the enclosing query: qualified.
        let email = completions
            .iter()
            .find(|completion| completion.label == "email")
            .unwrap();
        assert_eq!(email.insert_text, "U.email");

        let column_labels: Vec<_> = completions
            .iter()
            .filter(|completion| completion.kind == CompletionKind::Column)
            .map(|completion| completion.label.as_str())
            .collect();
        let inner_position = column_labels.iter().position(|&l| l == "user_id").unwrap();
        let outer_position = column_labels.iter().position(|&l| l == "email").unwrap();
        assert!(inner_position < outer_position);
    }

    #[test]
    fn ambiguous_columns_insert_qualified() {
        let (_, completions) =
            complete_at_marker("SELECT | FROM users U JOIN orders O ON O.user_id = U.id");
        let ids: Vec<_> = completions
            .iter()
            .filter(|completion| completion.label == "id")
            .map(|completion| completion.insert_text.as_str())
            .collect();
        assert!(ids.contains(&"U.id"));
        assert!(ids.contains(&"O.id"));

        let name = completions
            .iter()
            .find(|completion| completion.label == "name")
            .unwrap();
        assert_eq!(name.insert_text, "name");
    }

    #[test]
    fn select_list_offers_column_expansion() {
        let (_, completions) = complete_at_marker("SELECT | FROM users");
        let expansion = completions
            .iter()
            .find(|completion| completion.kind == CompletionKind::ColumnList)
            .unwrap();
        assert_eq!(expansion.insert_text, "id, name, email, status");

        let (_, completions) =
            complete_at_marker("SELECT | FROM users U JOIN orders O ON O.user_id = U.id");
        let expansion = completions
            .iter()
            .find(|completion| completion.kind == CompletionKind::ColumnList)
            .unwrap();
        assert_eq!(
            expansion.insert_text,
            "U.id, U.name, U.email, U.status, O.id, O.user_id"
        );
    }

    #[test]
    fn order_by_offers_select_list_aliases() {
        let labels =
            labels_at_marker("SELECT COUNT(*) AS total FROM users GROUP BY name ORDER BY |");
        assert!(labels.contains(&"total".into()));
    }

    #[test]
    fn insert_columns_order_by_ordinal_not_name() {
        let (_, completions) = complete_at_marker("INSERT INTO users (|)");
        let columns: Vec<_> = completions
            .iter()
            .filter(|completion| completion.kind == CompletionKind::Column)
            .map(|completion| completion.label.as_str())
            .collect();
        assert_eq!(columns, ["id", "name", "email", "status"]);
    }

    #[test]
    fn schema_qualified_table_completes_columns() {
        assert_eq!(
            labels("SELECT public.users."),
            ["email", "id", "name", "status"]
        );
    }

    #[test]
    fn boolean_and_timestamp_values_complete_typed_suggestions() {
        let labels = labels_at_marker("SELECT * FROM audit.events E WHERE E.created_at > |");
        assert!(labels.contains(&"NOW()".into()));
    }

    #[test]
    fn case_keyword_carries_snippet() {
        let (_, completions) = complete_at_marker("SELECT CAS| FROM users");
        let case = completions
            .iter()
            .find(|completion| completion.label == "CASE")
            .unwrap();
        assert_eq!(
            case.snippet.as_deref(),
            Some("CASE WHEN $1 THEN $2 ELSE $3 END")
        );
    }

    #[test]
    fn first_item_is_preselected_when_typing() {
        let (_, completions) = complete_at_marker("SELECT na| FROM users");
        assert!(completions[0].preselect);
        assert!(
            completions
                .iter()
                .skip(1)
                .all(|completion| !completion.preselect)
        );

        let (_, completions) = complete_at_marker("SELECT | FROM users");
        assert!(completions.iter().all(|completion| !completion.preselect));
    }

    #[test]
    fn column_documentation_carries_metadata() {
        let mut catalog = catalog();
        let users = catalog
            .schemas
            .get_mut("public")
            .unwrap()
            .relations
            .get_mut("users")
            .unwrap();
        users.columns[1].comment = Some("Display name".into());
        users.columns[1].default = Some("''::text".into());

        let sql = "SELECT na FROM users";
        let completions = complete(sql, "SELECT na".len(), &catalog);
        let name = completions
            .iter()
            .find(|completion| completion.label == "name")
            .unwrap();
        let documentation = name.documentation.as_deref().unwrap();
        assert!(documentation.contains("Display name"));
        assert!(documentation.contains("Default: ''::text"));
        assert!(documentation.contains("NOT NULL"));
    }
}
