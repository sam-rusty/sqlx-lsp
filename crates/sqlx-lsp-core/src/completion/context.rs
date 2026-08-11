//! Where is the cursor? Parenthesis nesting, clause detection, and the small
//! lexical contexts (literal, quoted identifier, qualifier, cast) that decide
//! which completions make sense.

use std::ops::Range;

use crate::sql::{SqlToken, SqlTokenKind};

/// Parenthesis nesting of the token stream. Each group holds the flat indices
/// of the tokens directly inside it; the `(` and `)` tokens stay in the parent
/// group, so commas and operators seen in a group are always at its own depth.
pub(super) struct Nesting {
    pub groups: Vec<Group>,
    pub cursor_group: usize,
}

pub(super) struct Group {
    pub parent: Option<usize>,
    /// Flat index of the `(` token that opened this group.
    pub open_token: Option<usize>,
    /// Flat indices into the lexed token stream.
    pub tokens: Vec<usize>,
}

impl Nesting {
    pub fn new(tokens: &[SqlToken], sql: &str, cursor: usize) -> Self {
        let mut groups = vec![Group {
            parent: None,
            open_token: None,
            tokens: Vec::new(),
        }];
        let mut current = 0;
        let mut cursor_group = None;

        for (index, token) in tokens.iter().enumerate() {
            if cursor_group.is_none() && token.range.start >= cursor {
                cursor_group = Some(current);
            }
            if token.text(sql) == ")" {
                current = groups[current].parent.unwrap_or(0);
            }
            groups[current].tokens.push(index);
            if token.text(sql) == "(" {
                let child = groups.len();
                groups.push(Group {
                    parent: Some(current),
                    open_token: Some(index),
                    tokens: Vec::new(),
                });
                current = child;
            }
        }

        Self {
            groups,
            cursor_group: cursor_group.unwrap_or(current),
        }
    }

    pub fn child_opened_at(&self, open_token: usize) -> Option<usize> {
        self.groups
            .iter()
            .position(|group| group.open_token == Some(open_token))
    }
}

/// The clause the cursor sits in, refined enough to pick relevant suggestions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Clause {
    StatementStart,
    /// After WITH, between CTE definitions.
    WithList,
    SelectList,
    /// Expecting a relation name (after FROM, JOIN, or a comma in FROM).
    FromRelation,
    /// After a relation in FROM: alias position or the next clause keyword.
    FromItem,
    /// WHERE / ON / HAVING and boolean expressions.
    Condition,
    GroupBy,
    OrderBy,
    Limit,
    /// After INSERT [INTO], expecting the target relation.
    InsertTarget,
    /// After the INSERT target: expecting `(`, VALUES, or SELECT.
    InsertItem,
    /// Inside the INSERT column list parentheses.
    InsertColumns,
    /// After VALUES, outside a row.
    ValuesList,
    /// Inside a VALUES row.
    InsertValues,
    /// After UPDATE, expecting the target relation.
    UpdateTarget,
    /// After the UPDATE target, expecting SET.
    UpdateItem,
    SetColumn,
    SetValue,
    Returning,
    /// After ON CONFLICT, before or after the target parentheses.
    OnConflict,
    /// Inside ON CONFLICT ( ... ).
    ConflictTarget,
    /// After USING in a join, before the parentheses.
    JoinUsing,
    /// Inside USING ( ... ).
    UsingColumns,
    Unknown,
}

pub(super) struct ClauseContext {
    pub clause: Clause,
    /// The cursor is at the start of parentheses where a subquery is likely
    /// (e.g. right after `IN (`), so SELECT is worth suggesting.
    pub offers_select: bool,
}

pub(super) fn clause_at_cursor(
    nesting: &Nesting,
    tokens: &[SqlToken],
    sql: &str,
    cursor: usize,
) -> ClauseContext {
    let mut group = nesting.cursor_group;
    let mut boundary = Boundary::Offset(cursor);
    let mut offers_select = false;
    let mut hops = 0;

    loop {
        let group_ref = &nesting.groups[group];
        let position = boundary.position(&group_ref.tokens, tokens);
        let (segment, segment_start) = set_op_segment(&group_ref.tokens, tokens, sql, position);
        if let Some(clause) = scan_clause(&segment[..position - segment_start], tokens, sql) {
            let clause = if hops == 0 {
                clause
            } else {
                clause_inside_parens(clause)
            };
            return ClauseContext {
                clause,
                offers_select,
            };
        }

        let Some(parent) = group_ref.parent else {
            return ClauseContext {
                clause: Clause::StatementStart,
                offers_select: true,
            };
        };
        let open_token = group_ref
            .open_token
            .expect("non-root groups are opened by a parenthesis");
        if hops == 0
            && let Some(previous) = previous_significant(tokens, open_token)
            && tokens[previous].kind == SqlTokenKind::Keyword
            && matches!(
                tokens[previous].text(sql).to_ascii_uppercase().as_str(),
                "IN" | "ANY" | "ALL" | "SOME" | "EXISTS"
            )
        {
            offers_select = true;
        }
        boundary = Boundary::Token(open_token);
        group = parent;
        hops += 1;
    }
}

enum Boundary {
    /// Byte offset in the SQL (the cursor itself).
    Offset(usize),
    /// Flat index of the `(` token we descended through.
    Token(usize),
}

impl Boundary {
    /// Number of the group's tokens that lie before this boundary.
    fn position(&self, indexes: &[usize], tokens: &[SqlToken]) -> usize {
        match *self {
            Self::Offset(offset) => indexes
                .iter()
                .take_while(|&&flat| tokens[flat].range.start < offset)
                .count(),
            Self::Token(open) => indexes.iter().take_while(|&&flat| flat < open).count(),
        }
    }
}

/// Restricts a group's tokens to the UNION/INTERSECT/EXCEPT arm containing
/// `position`. Returns the arm and its starting offset within `indexes`.
pub(super) fn set_op_segment<'a>(
    indexes: &'a [usize],
    tokens: &[SqlToken],
    sql: &str,
    position: usize,
) -> (&'a [usize], usize) {
    let mut start = 0;
    let mut end = indexes.len();
    for (index, &flat) in indexes.iter().enumerate() {
        let token = &tokens[flat];
        if token.kind == SqlTokenKind::Keyword
            && matches!(
                token.text(sql).to_ascii_uppercase().as_str(),
                "UNION" | "INTERSECT" | "EXCEPT"
            )
        {
            if index < position {
                start = index + 1;
            } else {
                end = index;
                break;
            }
        }
    }
    (&indexes[start..end], start)
}

fn scan_clause(indexes: &[usize], tokens: &[SqlToken], sql: &str) -> Option<Clause> {
    let mut clause = None;
    let mut pending_group = false;
    let mut pending_order = false;

    for &flat in indexes {
        let token = &tokens[flat];
        if token.kind == SqlTokenKind::Keyword {
            let upper = token.text(sql).to_ascii_uppercase();
            let next = match upper.as_str() {
                "WITH" => Some(Clause::WithList),
                "SELECT" => Some(Clause::SelectList),
                "FROM" | "JOIN" => Some(Clause::FromRelation),
                "WHERE" | "HAVING" | "ON" => Some(Clause::Condition),
                "CONFLICT" => Some(Clause::OnConflict),
                "GROUP" => {
                    pending_group = true;
                    None
                }
                "ORDER" => {
                    pending_order = true;
                    None
                }
                "BY" if pending_group => Some(Clause::GroupBy),
                "BY" if pending_order => Some(Clause::OrderBy),
                "LIMIT" | "OFFSET" | "FETCH" => Some(Clause::Limit),
                "INSERT" | "INTO" => Some(Clause::InsertTarget),
                "UPDATE" if clause != Some(Clause::OnConflict) => Some(Clause::UpdateTarget),
                "SET" => Some(Clause::SetColumn),
                "DELETE" => Some(Clause::Unknown),
                "RETURNING" => Some(Clause::Returning),
                "VALUES" => Some(Clause::ValuesList),
                "USING" => Some(Clause::JoinUsing),
                "UNION" | "INTERSECT" | "EXCEPT" => Some(Clause::StatementStart),
                _ => None,
            };
            if let Some(next) = next {
                clause = Some(next);
                pending_group = false;
                pending_order = false;
            }
            continue;
        }

        let text = token.text(sql);
        clause = match (clause, text) {
            (Some(Clause::FromRelation), _) if is_relation_name(token) => Some(Clause::FromItem),
            (Some(Clause::FromItem), ",") => Some(Clause::FromRelation),
            (Some(Clause::InsertTarget), _) if is_relation_name(token) => Some(Clause::InsertItem),
            (Some(Clause::UpdateTarget), _) if is_relation_name(token) => Some(Clause::UpdateItem),
            (Some(Clause::SetColumn), "=") => Some(Clause::SetValue),
            (Some(Clause::SetValue), ",") => Some(Clause::SetColumn),
            (current, _) => current,
        };
    }

    clause
}

/// What an otherwise-uninformative parenthesized group means, given the clause
/// its parent was in right before the `(`.
fn clause_inside_parens(parent: Clause) -> Clause {
    match parent {
        Clause::InsertItem => Clause::InsertColumns,
        Clause::ValuesList => Clause::InsertValues,
        Clause::OnConflict => Clause::ConflictTarget,
        Clause::JoinUsing => Clause::UsingColumns,
        // A bare `(` after FROM starts a derived table.
        Clause::FromRelation => Clause::StatementStart,
        other => other,
    }
}

/// The cursor is inside a `'...'` string literal.
pub(super) struct LiteralContext {
    pub token_index: usize,
    pub prefix_range: Range<usize>,
    pub replace_range: Range<usize>,
    /// The quoted token has its closing quote. When it does not, completions
    /// replace only up to the cursor and append the closing quote themselves,
    /// leaving any text after the cursor untouched.
    pub closed: bool,
}

/// The cursor is inside a `"..."` quoted identifier.
pub(super) struct QuotedIdentifierContext {
    pub token_index: usize,
    pub prefix_range: Range<usize>,
    pub replace_range: Range<usize>,
    /// See [`LiteralContext::closed`].
    pub closed: bool,
}

pub(super) fn literal_context_at_cursor(
    tokens: &[SqlToken],
    sql: &str,
    cursor: usize,
) -> Option<LiteralContext> {
    quote_context(tokens, sql, cursor, SqlTokenKind::String, '\'').map(
        |(token_index, prefix_range, replace_range, closed)| LiteralContext {
            token_index,
            prefix_range,
            replace_range,
            closed,
        },
    )
}

pub(super) fn quoted_identifier_context_at_cursor(
    tokens: &[SqlToken],
    sql: &str,
    cursor: usize,
) -> Option<QuotedIdentifierContext> {
    quote_context(tokens, sql, cursor, SqlTokenKind::QuotedIdentifier, '"').map(
        |(token_index, prefix_range, replace_range, closed)| QuotedIdentifierContext {
            token_index,
            prefix_range,
            replace_range,
            closed,
        },
    )
}

fn quote_context(
    tokens: &[SqlToken],
    sql: &str,
    cursor: usize,
    kind: SqlTokenKind,
    quote: char,
) -> Option<(usize, Range<usize>, Range<usize>, bool)> {
    tokens.iter().enumerate().find_map(|(token_index, token)| {
        if token.kind != kind || !token.text(sql).starts_with(quote) {
            return None;
        }
        let text = token.text(sql);
        let trailing_quotes = text
            .as_bytes()
            .iter()
            .rev()
            .take_while(|byte| **byte == quote as u8)
            .count();
        let has_closing_quote = text.len() > 1 && trailing_quotes % 2 == 1;
        // An unterminated token swallows everything to the end of the SQL;
        // replacing all of that would drag trailing formatting up to the
        // cursor, so replace only what was typed.
        let content_start = token.range.start + quote.len_utf8();
        let content_end = if has_closing_quote {
            token.range.end - 1
        } else {
            cursor
        };
        (content_start <= cursor && cursor <= content_end).then_some((
            token_index,
            content_start..cursor,
            content_start..content_end,
            has_closing_quote,
        ))
    })
}

/// True when the cursor is inside a token (comment or exotic string form) where
/// completions would be noise. Unterminated tokens swallow the end of the SQL,
/// so a cursor at the very end still counts as inside.
pub(super) fn cursor_in_opaque_token(tokens: &[SqlToken], sql: &str, cursor: usize) -> bool {
    tokens.iter().any(|token| {
        matches!(token.kind, SqlTokenKind::Comment | SqlTokenKind::String)
            && token.range.start < cursor
            && (cursor < token.range.end
                || (cursor == token.range.end && token.range.end == sql.len()))
    })
}

pub(super) fn identifier_prefix_start(sql: &str, cursor: usize) -> usize {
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

fn qualifier_segment_before(sql: &str, prefix_start: usize) -> Option<(String, usize)> {
    if prefix_start == 0 || sql.as_bytes().get(prefix_start - 1) != Some(&b'.') {
        return None;
    }
    let qualifier_end = prefix_start - 1;
    let qualifier_start = identifier_prefix_start(sql, qualifier_end);
    (qualifier_start < qualifier_end).then(|| {
        (
            normalized_name(&sql[qualifier_start..qualifier_end]),
            qualifier_start,
        )
    })
}

/// The dotted qualifiers before the identifier being typed, outermost first:
/// `public.users.|` → `["public", "users"]`. At most two levels.
pub(super) fn qualifier_chain_before(sql: &str, prefix_start: usize) -> Vec<String> {
    let mut chain = Vec::new();
    let mut position = prefix_start;
    for _ in 0..2 {
        let Some((name, start)) = qualifier_segment_before(sql, position) else {
            break;
        };
        chain.push(name);
        position = start;
    }
    chain.reverse();
    chain
}

/// The keyword immediately before the prefix being completed, uppercased.
pub(super) fn keyword_immediately_before(
    tokens: &[SqlToken],
    sql: &str,
    replace_start: usize,
) -> Option<String> {
    let previous = tokens
        .iter()
        .rev()
        .find(|token| token.kind != SqlTokenKind::Comment && token.range.end <= replace_start)?;
    (previous.kind == SqlTokenKind::Keyword).then(|| previous.text(sql).to_ascii_uppercase())
}

/// True when the identifier being typed follows a `::` cast operator.
pub(super) fn cast_before(sql: &str, prefix_start: usize) -> bool {
    sql[..prefix_start].trim_end().ends_with("::")
}

pub(super) fn previous_significant(tokens: &[SqlToken], before: usize) -> Option<usize> {
    (0..before)
        .rev()
        .find(|index| tokens[*index].kind != SqlTokenKind::Comment)
}

pub(super) fn next_significant(tokens: &[SqlToken], start: usize) -> Option<usize> {
    (start..tokens.len()).find(|index| tokens[*index].kind != SqlTokenKind::Comment)
}

/// The keyword just typed, when it can only be continued by specific words
/// (`GROUP` → `BY`). Returning these alone beats listing the whole grammar.
pub(super) fn keyword_continuations(
    tokens: &[SqlToken],
    sql: &str,
    replace_start: usize,
) -> Option<&'static [&'static str]> {
    let previous = tokens
        .iter()
        .rev()
        .find(|token| token.kind != SqlTokenKind::Comment && token.range.end <= replace_start)?;
    if previous.kind != SqlTokenKind::Keyword {
        return None;
    }
    let continuations: &[&str] = match previous.text(sql).to_ascii_uppercase().as_str() {
        "GROUP" | "ORDER" | "PARTITION" => &["BY"],
        "LEFT" | "RIGHT" | "FULL" => &["JOIN", "OUTER JOIN"],
        "INNER" | "CROSS" | "OUTER" => &["JOIN"],
        "IS" => &["NULL", "NOT NULL", "DISTINCT FROM"],
        "NULLS" => &["FIRST", "LAST"],
        "INSERT" => &["INTO"],
        "DELETE" => &["FROM"],
        "DO" => &["NOTHING", "UPDATE SET"],
        _ => return None,
    };
    Some(continuations)
}

pub(super) fn normalized_name(name: &str) -> String {
    name.strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
        .map(|name| name.replace("\"\"", "\""))
        .unwrap_or_else(|| name.to_string())
}

pub(super) fn is_name(token: &SqlToken) -> bool {
    matches!(
        token.kind,
        SqlTokenKind::Identifier | SqlTokenKind::QuotedIdentifier
    )
}

/// Relation names may lex as Function when directly followed by `(`, as in
/// `INSERT INTO users (...)`.
pub(super) fn is_relation_name(token: &SqlToken) -> bool {
    is_name(token) || token.kind == SqlTokenKind::Function
}
