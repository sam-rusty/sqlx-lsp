//! Which relations are visible at the cursor, and what columns they expose.
//! Covers catalog tables, CTEs, and derived tables (subqueries in FROM).

use crate::{
    Catalog, Relation,
    sql::{SqlToken, SqlTokenKind},
};

use super::context::{Nesting, is_name, is_relation_name, normalized_name, set_op_segment};

/// Caps recursion when derived tables nest (`FROM (SELECT * FROM (...) a) b`).
const MAX_INFERENCE_DEPTH: u32 = 4;

/// A column of a CTE or derived table, with whatever type information the
/// projection preserved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DerivedColumn {
    pub name: String,
    pub data_type: Option<String>,
    pub enum_values: Vec<String>,
}

pub(super) enum ScopedSource {
    /// A name to resolve against CTEs, then the catalog.
    Named {
        schema: Option<String>,
        name: String,
    },
    /// A subquery in FROM whose output columns were inferred.
    Derived { columns: Vec<DerivedColumn> },
}

pub(super) struct ScopedRelation {
    pub source: ScopedSource,
    pub alias: Option<String>,
    /// How many query levels away from the cursor the relation was declared:
    /// 0 for the cursor's own query, 1+ for enclosing queries (correlated
    /// subqueries see those too). SQL resolves unqualified names innermost
    /// first, so completion prefers and un-qualifies depth 0.
    pub depth: u32,
}

impl ScopedRelation {
    pub fn display_name(&self) -> &str {
        if let Some(alias) = &self.alias {
            return alias;
        }
        match &self.source {
            ScopedSource::Named { name, .. } => name,
            ScopedSource::Derived { .. } => "subquery",
        }
    }

    pub fn matches(&self, qualifier: &str) -> bool {
        if let Some(alias) = &self.alias
            && eq_name(alias, qualifier)
        {
            return true;
        }
        matches!(&self.source, ScopedSource::Named { name, .. } if eq_name(name, qualifier))
    }
}

/// The catalog plus CTEs visible at the cursor.
pub(super) struct Environment<'a> {
    pub catalog: &'a Catalog,
    /// Outermost first; later entries shadow earlier ones on lookup.
    ctes: Vec<(String, Vec<DerivedColumn>)>,
}

impl<'a> Environment<'a> {
    pub fn collect(
        nesting: &Nesting,
        tokens: &[SqlToken],
        sql: &str,
        catalog: &'a Catalog,
    ) -> Self {
        let mut environment = Self {
            catalog,
            ctes: Vec::new(),
        };

        // Root-first so outer CTEs are resolvable inside inner CTE bodies.
        let mut path = Vec::new();
        let mut group = Some(nesting.cursor_group);
        while let Some(current) = group {
            path.push(current);
            group = nesting.groups[current].parent;
        }
        for &group in path.iter().rev() {
            collect_ctes_in_group(
                &nesting.groups[group].tokens,
                nesting,
                tokens,
                sql,
                &mut environment,
            );
        }

        environment
    }

    pub fn cte(&self, name: &str) -> Option<&[DerivedColumn]> {
        self.ctes
            .iter()
            .rev()
            .find(|(cte_name, _)| eq_name(cte_name, name))
            .map(|(_, columns)| columns.as_slice())
    }

    pub fn cte_names(&self) -> impl Iterator<Item = &str> {
        self.ctes.iter().map(|(name, _)| name.as_str())
    }
}

fn collect_ctes_in_group(
    indexes: &[usize],
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    environment: &mut Environment<'_>,
) {
    let mut position = 0;
    while position < indexes.len() {
        if !is_keyword(tokens, indexes[position], sql, "WITH") {
            position += 1;
            continue;
        }
        position += 1;
        if position < indexes.len() && is_keyword(tokens, indexes[position], sql, "RECURSIVE") {
            position += 1;
        }

        loop {
            let Some(&name_flat) = indexes.get(position) else {
                return;
            };
            // The name lexes as Function when directly followed by an
            // explicit column list: `WITH x (a, b) AS ...`.
            if !is_relation_name(&tokens[name_flat]) {
                break;
            }
            let name = normalized_name(tokens[name_flat].text(sql));
            position += 1;

            // Optional explicit column list: WITH x (a, b) AS (...)
            let mut explicit_columns = None;
            if let Some(&flat) = indexes.get(position)
                && tokens[flat].text(sql) == "("
                && !is_keyword_at(indexes, position, tokens, sql, "AS")
            {
                if let Some(child) = nesting.child_opened_at(flat) {
                    explicit_columns = Some(column_names_in_group(
                        &nesting.groups[child].tokens,
                        tokens,
                        sql,
                    ));
                }
                position += 2; // skip '(' and ')'
            }

            if !indexes
                .get(position)
                .is_some_and(|&flat| is_keyword(tokens, flat, sql, "AS"))
            {
                break;
            }
            position += 1;
            let Some(&body_open) = indexes.get(position) else {
                return;
            };
            if tokens[body_open].text(sql) != "(" {
                break;
            }
            let Some(body) = nesting.child_opened_at(body_open) else {
                return;
            };
            position += 2; // skip '(' and ')'

            let columns = match explicit_columns {
                Some(names) => names
                    .into_iter()
                    .map(|name| DerivedColumn {
                        name,
                        data_type: None,
                        enum_values: Vec::new(),
                    })
                    .collect(),
                None => infer_output_columns(body, nesting, tokens, sql, environment, 0),
            };
            environment.ctes.push((name, columns));

            if indexes
                .get(position)
                .is_some_and(|&flat| tokens[flat].text(sql) == ",")
            {
                position += 1;
            } else {
                break;
            }
        }
    }
}

fn is_keyword_at(
    indexes: &[usize],
    position: usize,
    tokens: &[SqlToken],
    sql: &str,
    expected: &str,
) -> bool {
    indexes
        .get(position)
        .is_some_and(|&flat| is_keyword(tokens, flat, sql, expected))
}

fn column_names_in_group(indexes: &[usize], tokens: &[SqlToken], sql: &str) -> Vec<String> {
    indexes
        .iter()
        .filter(|&&flat| is_name(&tokens[flat]))
        .map(|&flat| normalized_name(tokens[flat].text(sql)))
        .collect()
}

/// Relations visible at the cursor: the cursor's own query first, then each
/// enclosing query (for correlated subqueries). Sibling subqueries, CTE
/// bodies, and other UNION arms are excluded.
pub(super) fn query_scope(
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    environment: &Environment<'_>,
    cursor: usize,
) -> Vec<ScopedRelation> {
    let mut relations = Vec::new();
    let mut group = nesting.cursor_group;
    let mut query_depth = 0;
    let mut boundary_position = nesting.groups[group]
        .tokens
        .iter()
        .take_while(|&&flat| tokens[flat].range.start < cursor)
        .count();

    loop {
        let group_ref = &nesting.groups[group];
        let (segment, _) = set_op_segment(&group_ref.tokens, tokens, sql, boundary_position);
        let mut found = relations_in_segment(segment, nesting, tokens, sql, environment, 0);
        for relation in &mut found {
            relation.depth = query_depth;
        }
        relations.extend(found);

        let Some(parent) = group_ref.parent else {
            return relations;
        };
        // Only a parenthesized group that starts its own query pushes the
        // enclosing relations a level out; plain expression parens
        // (`WHERE (a = b|)`) stay in the same query.
        if segment_starts_query(segment, tokens, sql) {
            query_depth += 1;
        }
        let open_token = group_ref
            .open_token
            .expect("non-root groups are opened by a parenthesis");
        boundary_position = nesting.groups[parent]
            .tokens
            .iter()
            .take_while(|&&flat| flat < open_token)
            .count();
        group = parent;
    }
}

fn segment_starts_query(segment: &[usize], tokens: &[SqlToken], sql: &str) -> bool {
    segment.iter().any(|&flat| {
        ["SELECT", "INSERT", "UPDATE", "DELETE", "VALUES"]
            .iter()
            .any(|keyword| is_keyword(tokens, flat, sql, keyword))
    })
}

/// The relation an INSERT or UPDATE in scope targets — the only relation whose
/// columns belong in SET, INSERT column lists, and ON CONFLICT targets.
pub(super) fn dml_target(
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    cursor: usize,
) -> Option<ScopedRelation> {
    let mut group = Some(nesting.cursor_group);
    while let Some(current) = group {
        let indexes = &nesting.groups[current].tokens;
        for (position, &flat) in indexes.iter().enumerate() {
            let is_target_keyword = is_keyword(tokens, flat, sql, "UPDATE")
                && !preceded_by_do(indexes, position, tokens, sql)
                || is_keyword(tokens, flat, sql, "INTO");
            if is_target_keyword
                && tokens[flat].range.start < cursor
                && let Some((relation, _)) =
                    parse_named_relation(indexes, position + 1, tokens, sql)
            {
                return Some(relation);
            }
        }
        group = nesting.groups[current].parent;
    }
    None
}

/// `DO UPDATE` in ON CONFLICT does not introduce a new target.
fn preceded_by_do(indexes: &[usize], position: usize, tokens: &[SqlToken], sql: &str) -> bool {
    position
        .checked_sub(1)
        .is_some_and(|previous| is_keyword(tokens, indexes[previous], sql, "DO"))
}

fn relations_in_segment(
    indexes: &[usize],
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    environment: &Environment<'_>,
    depth: u32,
) -> Vec<ScopedRelation> {
    let mut relations = Vec::new();
    let mut position = 0;
    let mut in_from = false;

    while position < indexes.len() {
        let flat = indexes[position];
        let text = tokens[flat].text(sql);
        if is_keyword(tokens, flat, sql, "UPDATE")
            && !preceded_by_do(indexes, position, tokens, sql)
            || (is_keyword(tokens, flat, sql, "INTO")
                && position
                    .checked_sub(1)
                    .is_some_and(|previous| is_keyword(tokens, indexes[previous], sql, "INSERT")))
        {
            if let Some((relation, next)) = parse_named_relation(indexes, position + 1, tokens, sql)
            {
                relations.push(relation);
                position = next;
                continue;
            }
        } else if is_keyword(tokens, flat, sql, "FROM") || is_keyword(tokens, flat, sql, "JOIN") {
            in_from = true;
            if let Some((relation, next)) = parse_relation(
                indexes,
                position + 1,
                nesting,
                tokens,
                sql,
                environment,
                depth,
            ) {
                relations.push(relation);
                position = next;
                continue;
            }
        } else if in_from
            && text == ","
            && let Some((relation, next)) = parse_relation(
                indexes,
                position + 1,
                nesting,
                tokens,
                sql,
                environment,
                depth,
            )
        {
            relations.push(relation);
            position = next;
            continue;
        } else if is_clause_boundary(tokens, flat, sql) {
            in_from = false;
        }
        position += 1;
    }

    relations
}

/// Parses a FROM-list item at `start`: a (possibly schema-qualified) relation
/// name or a parenthesized subquery, with an optional alias.
fn parse_relation(
    indexes: &[usize],
    start: usize,
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    environment: &Environment<'_>,
    depth: u32,
) -> Option<(ScopedRelation, usize)> {
    let &first = indexes.get(start)?;

    if tokens[first].text(sql) == "(" && depth < MAX_INFERENCE_DEPTH {
        let child = nesting.child_opened_at(first)?;
        let columns = infer_output_columns(child, nesting, tokens, sql, environment, depth + 1);
        // The ')' is the next token at this level; the alias follows it.
        let after_close = start + 2;
        let (alias, next) = parse_alias(indexes, after_close, tokens, sql);
        return Some((
            ScopedRelation {
                source: ScopedSource::Derived { columns },
                alias,
                depth: 0,
            },
            next,
        ));
    }

    parse_named_relation(indexes, start, tokens, sql)
}

fn parse_named_relation(
    indexes: &[usize],
    start: usize,
    tokens: &[SqlToken],
    sql: &str,
) -> Option<(ScopedRelation, usize)> {
    let &first = indexes.get(start)?;
    if !is_relation_name(&tokens[first]) {
        return None;
    }
    let first_name = normalized_name(tokens[first].text(sql));
    let mut position = start + 1;
    let (schema, name) = if indexes
        .get(position)
        .is_some_and(|&flat| tokens[flat].text(sql) == ".")
        && indexes
            .get(position + 1)
            .is_some_and(|&flat| is_relation_name(&tokens[flat]))
    {
        let name = normalized_name(tokens[indexes[position + 1]].text(sql));
        position += 2;
        (Some(first_name), name)
    } else {
        (None, first_name)
    };

    let (alias, position) = parse_alias(indexes, position, tokens, sql);
    Some((
        ScopedRelation {
            source: ScopedSource::Named { schema, name },
            alias,
            depth: 0,
        },
        position,
    ))
}

/// `AS alias`, a bare alias, or nothing. An `AS` with the alias still untyped
/// degrades to no alias instead of failing the whole relation.
fn parse_alias(
    indexes: &[usize],
    start: usize,
    tokens: &[SqlToken],
    sql: &str,
) -> (Option<String>, usize) {
    let mut position = start;
    if indexes
        .get(position)
        .is_some_and(|&flat| is_keyword(tokens, flat, sql, "AS"))
    {
        position += 1;
    }
    match indexes.get(position) {
        Some(&flat) if is_name(&tokens[flat]) => {
            (Some(normalized_name(tokens[flat].text(sql))), position + 1)
        }
        _ => (None, position),
    }
}

/// Infers the output columns of a subquery or CTE body from its SELECT list.
fn infer_output_columns(
    group: usize,
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    environment: &Environment<'_>,
    depth: u32,
) -> Vec<DerivedColumn> {
    if depth >= MAX_INFERENCE_DEPTH {
        return Vec::new();
    }
    let indexes = &nesting.groups[group].tokens;
    let Some(select_position) = indexes
        .iter()
        .position(|&flat| is_keyword(tokens, flat, sql, "SELECT"))
    else {
        return Vec::new();
    };
    // Only the first arm of a UNION; the arms must be column-compatible anyway.
    let (segment, segment_start) = set_op_segment(indexes, tokens, sql, select_position);
    let scope = relations_in_segment(segment, nesting, tokens, sql, environment, depth + 1);

    let select_position = select_position - segment_start;
    let list_end = segment[select_position + 1..]
        .iter()
        .position(|&flat| is_select_list_end(tokens, flat, sql))
        .map(|offset| select_position + 1 + offset)
        .unwrap_or(segment.len());
    let list = &segment[select_position + 1..list_end];

    let mut columns = Vec::new();
    for item in list.split(|&flat| tokens[flat].text(sql) == ",") {
        infer_item_columns(item, tokens, sql, environment, &scope, &mut columns);
    }
    columns
}

fn is_select_list_end(tokens: &[SqlToken], flat: usize, sql: &str) -> bool {
    ["FROM", "WHERE", "GROUP", "ORDER", "LIMIT", "HAVING"]
        .iter()
        .any(|keyword| is_keyword(tokens, flat, sql, keyword))
}

fn infer_item_columns(
    item: &[usize],
    tokens: &[SqlToken],
    sql: &str,
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    output: &mut Vec<DerivedColumn>,
) {
    // Skip a leading DISTINCT on the first item.
    let item = match item {
        [first, rest @ ..] if is_keyword(tokens, *first, sql, "DISTINCT") => rest,
        _ => item,
    };

    match item {
        [] => {}
        [star] if tokens[*star].text(sql) == "*" => {
            for scoped in scope {
                append_relation_columns(environment, scoped, output);
            }
        }
        [qualifier, dot, star]
            if tokens[*dot].text(sql) == "." && tokens[*star].text(sql) == "*" =>
        {
            let qualifier = normalized_name(tokens[*qualifier].text(sql));
            if let Some(scoped) = scope.iter().find(|scoped| scoped.matches(&qualifier)) {
                append_relation_columns(environment, scoped, output);
            }
        }
        _ => {
            let (expression, alias) = split_alias(item, tokens, sql);
            let origin = match expression {
                [column] if is_name(&tokens[*column]) => {
                    Some((None, normalized_name(tokens[*column].text(sql))))
                }
                [qualifier, dot, column]
                    if tokens[*dot].text(sql) == "." && is_name(&tokens[*column]) =>
                {
                    Some((
                        Some(normalized_name(tokens[*qualifier].text(sql))),
                        normalized_name(tokens[*column].text(sql)),
                    ))
                }
                _ => None,
            };

            match (origin, alias) {
                (Some((qualifier, column_name)), alias) => {
                    let resolved =
                        find_column(environment, scope, qualifier.as_deref(), &column_name);
                    output.push(DerivedColumn {
                        name: alias.unwrap_or(column_name),
                        data_type: resolved
                            .as_ref()
                            .and_then(|column| column.data_type.clone()),
                        enum_values: resolved
                            .map(|column| column.enum_values)
                            .unwrap_or_default(),
                    });
                }
                (None, Some(alias)) => output.push(DerivedColumn {
                    name: alias,
                    data_type: None,
                    enum_values: Vec::new(),
                }),
                (None, None) => {}
            }
        }
    }
}

/// Splits a trailing alias off a SELECT-list item: `expr AS name`, or a bare
/// `expr name` when the last token can only be an alias.
fn split_alias<'a>(
    item: &'a [usize],
    tokens: &[SqlToken],
    sql: &str,
) -> (&'a [usize], Option<String>) {
    let [rest @ .., last] = item else {
        return (item, None);
    };
    if !is_name(&tokens[*last]) {
        return (item, None);
    }
    let Some(before) = rest.last() else {
        return (item, None);
    };
    let before = &tokens[*before];
    let alias = if is_keyword_token(before, sql, "AS") {
        Some((
            &item[..item.len() - 2],
            normalized_name(tokens[*last].text(sql)),
        ))
    } else if before.text(sql) != "."
        && before.kind != SqlTokenKind::Operator
        && (before.kind != SqlTokenKind::Keyword || is_keyword_token(before, sql, "END"))
    {
        Some((rest, normalized_name(tokens[*last].text(sql))))
    } else {
        None
    };
    match alias {
        Some((expression, alias)) => (expression, Some(alias)),
        None => (item, None),
    }
}

/// A resolved column, borrowed from the catalog or owned when derived.
pub(super) struct ColumnInfo {
    pub name: String,
    pub data_type: Option<String>,
    pub enum_values: Vec<String>,
    /// Where the column comes from, for completion detail text.
    pub owner: String,
    /// Position in the table (1-based), when known from the catalog.
    pub ordinal: Option<u32>,
    pub nullable: Option<bool>,
    pub default: Option<String>,
    pub comment: Option<String>,
}

/// All columns of a scoped relation, resolving CTEs before the catalog.
pub(super) fn relation_columns(
    environment: &Environment<'_>,
    scoped: &ScopedRelation,
) -> Vec<ColumnInfo> {
    let mut output = Vec::new();
    append_column_info(environment, scoped, &mut output);
    output
}

fn append_column_info(
    environment: &Environment<'_>,
    scoped: &ScopedRelation,
    output: &mut Vec<ColumnInfo>,
) {
    match &scoped.source {
        ScopedSource::Derived { columns } => {
            let owner = scoped.display_name().to_string();
            output.extend(columns.iter().map(|column| ColumnInfo {
                name: column.name.clone(),
                data_type: column.data_type.clone(),
                enum_values: column.enum_values.clone(),
                owner: owner.clone(),
                ordinal: None,
                nullable: None,
                default: None,
                comment: None,
            }));
        }
        ScopedSource::Named { schema, name } => {
            if schema.is_none()
                && let Some(columns) = environment.cte(name)
            {
                output.extend(columns.iter().map(|column| ColumnInfo {
                    name: column.name.clone(),
                    data_type: column.data_type.clone(),
                    enum_values: column.enum_values.clone(),
                    owner: name.clone(),
                    ordinal: None,
                    nullable: None,
                    default: None,
                    comment: None,
                }));
                return;
            }
            if let Some(relation) = resolve_catalog_relation(environment.catalog, scoped) {
                output.extend(relation.columns.iter().map(|column| ColumnInfo {
                    name: column.name.clone(),
                    data_type: Some(column.data_type.clone()),
                    enum_values: column.enum_values.clone(),
                    owner: format!("{}.{}", relation.schema, relation.name),
                    ordinal: u32::try_from(column.ordinal).ok(),
                    nullable: Some(column.nullable),
                    default: column.default.clone(),
                    comment: column.comment.clone(),
                }));
            }
        }
    }
}

fn append_relation_columns(
    environment: &Environment<'_>,
    scoped: &ScopedRelation,
    output: &mut Vec<DerivedColumn>,
) {
    for column in relation_columns(environment, scoped) {
        output.push(DerivedColumn {
            name: column.name,
            data_type: column.data_type,
            enum_values: column.enum_values,
        });
    }
}

/// Finds one column by (optional qualifier, name) within the scope.
pub(super) fn find_column(
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    qualifier: Option<&str>,
    column_name: &str,
) -> Option<ColumnInfo> {
    let candidates: Vec<&ScopedRelation> = match qualifier {
        Some(qualifier) => scope
            .iter()
            .filter(|scoped| scoped.matches(qualifier))
            .collect(),
        None => scope.iter().collect(),
    };
    candidates.iter().find_map(|scoped| {
        relation_columns(environment, scoped)
            .into_iter()
            .find(|column| eq_name(&column.name, column_name))
    })
}

/// Every (owner, column) in scope matching the reference; ambiguous
/// unqualified references legitimately match several relations.
pub(super) fn columns_for_reference(
    environment: &Environment<'_>,
    scope: &[ScopedRelation],
    qualifier: Option<&str>,
    column_name: &str,
) -> Vec<ColumnInfo> {
    scope
        .iter()
        .filter(|scoped| qualifier.is_none_or(|qualifier| scoped.matches(qualifier)))
        .filter_map(|scoped| {
            relation_columns(environment, scoped)
                .into_iter()
                .find(|column| eq_name(&column.name, column_name))
        })
        .collect()
}

pub(super) fn resolve_catalog_relation<'a>(
    catalog: &'a Catalog,
    scoped: &ScopedRelation,
) -> Option<&'a Relation> {
    let ScopedSource::Named { schema, name } = &scoped.source else {
        return None;
    };
    schema
        .as_deref()
        .map(|schema| catalog.relation(schema, name))
        .unwrap_or_else(|| catalog.relation_in_search_path(name))
}

/// Aliases declared in the SELECT list of the cursor's own query, for ORDER
/// BY / GROUP BY suggestions (`SELECT count(*) AS total ... ORDER BY total`).
pub(super) fn select_list_aliases(
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    cursor: usize,
) -> Vec<String> {
    let group_ref = &nesting.groups[nesting.cursor_group];
    let boundary = group_ref
        .tokens
        .iter()
        .take_while(|&&flat| tokens[flat].range.start < cursor)
        .count();
    let (segment, _) = set_op_segment(&group_ref.tokens, tokens, sql, boundary);

    let Some(select_position) = segment
        .iter()
        .position(|&flat| is_keyword(tokens, flat, sql, "SELECT"))
    else {
        return Vec::new();
    };
    let list_end = segment[select_position + 1..]
        .iter()
        .position(|&flat| is_select_list_end(tokens, flat, sql))
        .map(|offset| select_position + 1 + offset)
        .unwrap_or(segment.len());

    segment[select_position + 1..list_end]
        .split(|&flat| tokens[flat].text(sql) == ",")
        .filter_map(|item| split_alias(item, tokens, sql).1)
        .collect()
}

fn is_keyword(tokens: &[SqlToken], flat: usize, sql: &str, expected: &str) -> bool {
    is_keyword_token(&tokens[flat], sql, expected)
}

fn is_keyword_token(token: &SqlToken, sql: &str, expected: &str) -> bool {
    token.kind == SqlTokenKind::Keyword && token.text(sql).eq_ignore_ascii_case(expected)
}

fn is_clause_boundary(tokens: &[SqlToken], flat: usize, sql: &str) -> bool {
    [
        "WHERE",
        "GROUP",
        "ORDER",
        "LIMIT",
        "OFFSET",
        "HAVING",
        "ON",
        "SET",
        "RETURNING",
    ]
    .iter()
    .any(|keyword| is_keyword(tokens, flat, sql, keyword))
}

pub(super) fn eq_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}
