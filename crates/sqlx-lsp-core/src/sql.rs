use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlTokenKind {
    Keyword,
    Identifier,
    QuotedIdentifier,
    Function,
    String,
    Number,
    Operator,
    Punctuation,
    Comment,
    Parameter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlToken {
    pub kind: SqlTokenKind,
    pub range: Range<usize>,
}

impl SqlToken {
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        &sql[self.range.clone()]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HighlightKind {
    Keyword,
    Function,
    String,
    Number,
    Operator,
    Comment,
    Parameter,
    Identifier,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlHighlight {
    pub kind: HighlightKind,
    pub range: Range<usize>,
}

pub fn highlight_sql(sql: &str) -> Vec<SqlHighlight> {
    lex_sql(sql)
        .into_iter()
        .filter_map(|token| {
            let kind = match token.kind {
                SqlTokenKind::Keyword => HighlightKind::Keyword,
                SqlTokenKind::Function => HighlightKind::Function,
                SqlTokenKind::String => HighlightKind::String,
                SqlTokenKind::Number => HighlightKind::Number,
                SqlTokenKind::Operator => HighlightKind::Operator,
                SqlTokenKind::Comment => HighlightKind::Comment,
                SqlTokenKind::Parameter => HighlightKind::Parameter,
                SqlTokenKind::Identifier | SqlTokenKind::QuotedIdentifier => {
                    HighlightKind::Identifier
                }
                SqlTokenKind::Punctuation => return None,
            };
            Some(SqlHighlight {
                kind,
                range: token.range,
            })
        })
        .collect()
}

/// A PostgreSQL-oriented lexer designed to remain useful for incomplete queries.
pub fn lex_sql(sql: &str) -> Vec<SqlToken> {
    let mut tokens = Vec::new();
    let mut index = 0;

    while index < sql.len() {
        let ch = sql[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        if ch.is_whitespace() {
            index += ch.len_utf8();
            continue;
        }

        if sql[index..].starts_with("--") {
            let end = sql[index..]
                .find('\n')
                .map(|offset| index + offset)
                .unwrap_or(sql.len());
            tokens.push(SqlToken {
                kind: SqlTokenKind::Comment,
                range: index..end,
            });
            index = end;
            continue;
        }

        if sql[index..].starts_with("/*") {
            let end = block_comment_end(sql, index);
            tokens.push(SqlToken {
                kind: SqlTokenKind::Comment,
                range: index..end,
            });
            index = end;
            continue;
        }

        if ch == '\'' {
            let end = quoted_end(sql, index, '\'');
            tokens.push(SqlToken {
                kind: SqlTokenKind::String,
                range: index..end,
            });
            index = end;
            continue;
        }

        if ch == '"' {
            let end = quoted_end(sql, index, '"');
            tokens.push(SqlToken {
                kind: SqlTokenKind::QuotedIdentifier,
                range: index..end,
            });
            index = end;
            continue;
        }

        if ch == '$' {
            if let Some(end) = parameter_end(sql, index) {
                tokens.push(SqlToken {
                    kind: SqlTokenKind::Parameter,
                    range: index..end,
                });
                index = end;
                continue;
            }
            if let Some(end) = dollar_quoted_end(sql, index) {
                tokens.push(SqlToken {
                    kind: SqlTokenKind::String,
                    range: index..end,
                });
                index = end;
                continue;
            }
        }

        if let Some(end) = prefixed_string_end(sql, index) {
            tokens.push(SqlToken {
                kind: SqlTokenKind::String,
                range: index..end,
            });
            index = end;
            continue;
        }

        if ch.is_ascii_digit() {
            let end = number_end(sql, index);
            tokens.push(SqlToken {
                kind: SqlTokenKind::Number,
                range: index..end,
            });
            index = end;
            continue;
        }

        if is_identifier_start(ch) {
            let end = identifier_end(sql, index);
            let word = &sql[index..end];
            let upper = word.to_ascii_uppercase();
            let rest_starts_call = sql[end..].trim_start().starts_with('(');
            let kind = if is_keyword(&upper) {
                SqlTokenKind::Keyword
            } else if rest_starts_call || is_builtin_function(&upper) {
                SqlTokenKind::Function
            } else {
                SqlTokenKind::Identifier
            };
            tokens.push(SqlToken {
                kind,
                range: index..end,
            });
            index = end;
            continue;
        }

        let end = index + ch.len_utf8();
        let kind = if is_operator(ch) {
            SqlTokenKind::Operator
        } else {
            SqlTokenKind::Punctuation
        };
        let end = if kind == SqlTokenKind::Operator {
            operator_end(sql, index)
        } else {
            end
        };
        tokens.push(SqlToken {
            kind,
            range: index..end,
        });
        index = end;
    }

    tokens
}

fn block_comment_end(sql: &str, start: usize) -> usize {
    let mut index = start + 2;
    let mut depth = 1_u32;
    while index < sql.len() {
        if sql[index..].starts_with("/*") {
            depth += 1;
            index += 2;
        } else if sql[index..].starts_with("*/") {
            depth -= 1;
            index += 2;
            if depth == 0 {
                return index;
            }
        } else {
            index += sql[index..].chars().next().unwrap().len_utf8();
        }
    }
    sql.len()
}

fn quoted_end(sql: &str, start: usize, quote: char) -> usize {
    let mut index = start + quote.len_utf8();
    while index < sql.len() {
        let ch = sql[index..].chars().next().unwrap();
        index += ch.len_utf8();
        if ch == quote {
            if sql[index..].starts_with(quote) {
                index += quote.len_utf8();
            } else {
                break;
            }
        }
    }
    index
}

fn prefixed_string_end(sql: &str, start: usize) -> Option<usize> {
    let prefix = sql.as_bytes().get(start)?.to_ascii_uppercase();
    if matches!(prefix, b'B' | b'N' | b'X') && sql.as_bytes().get(start + 1) == Some(&b'\'') {
        return Some(quoted_end(sql, start + 1, '\''));
    }
    if prefix == b'E' && sql.as_bytes().get(start + 1) == Some(&b'\'') {
        return Some(escape_quoted_end(sql, start + 1));
    }
    if prefix == b'U'
        && sql.as_bytes().get(start + 1) == Some(&b'&')
        && sql.as_bytes().get(start + 2) == Some(&b'\'')
    {
        return Some(quoted_end(sql, start + 2, '\''));
    }
    None
}

fn escape_quoted_end(sql: &str, start: usize) -> usize {
    let mut index = start + 1;
    while index < sql.len() {
        let ch = sql[index..].chars().next().unwrap();
        index += ch.len_utf8();
        if ch == '\\' {
            if let Some(escaped) = sql[index..].chars().next() {
                index += escaped.len_utf8();
            }
        } else if ch == '\'' {
            if sql[index..].starts_with('\'') {
                index += 1;
            } else {
                break;
            }
        }
    }
    index
}

fn parameter_end(sql: &str, start: usize) -> Option<usize> {
    let mut end = start + 1;
    let first = sql[end..].chars().next()?;
    if !first.is_ascii_digit() {
        return None;
    }
    while let Some(ch) = sql[end..].chars().next()
        && ch.is_ascii_digit()
    {
        end += 1;
    }
    Some(end)
}

fn dollar_quoted_end(sql: &str, start: usize) -> Option<usize> {
    let after_dollar = start + 1;
    let tag_end = sql[after_dollar..].find('$')? + after_dollar;
    let tag = &sql[after_dollar..tag_end];
    if !tag.is_empty()
        && (!tag.chars().next().is_some_and(is_identifier_start)
            || !tag.chars().all(is_identifier_continue))
    {
        return None;
    }
    let delimiter = &sql[start..=tag_end];
    let body_start = tag_end + 1;
    Some(
        sql[body_start..]
            .find(delimiter)
            .map(|offset| body_start + offset + delimiter.len())
            .unwrap_or(sql.len()),
    )
}

fn number_end(sql: &str, start: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut end = start;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if bytes.get(end) == Some(&b'.') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
        end += 1;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let exponent = end;
        end += 1;
        if matches!(bytes.get(end), Some(b'+' | b'-')) {
            end += 1;
        }
        let digits = end;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if digits == end {
            end = exponent;
        }
    }
    end
}

fn identifier_end(sql: &str, start: usize) -> usize {
    let mut end = start;
    while let Some(ch) = sql[end..].chars().next()
        && is_identifier_continue(ch)
    {
        end += ch.len_utf8();
    }
    end
}

fn operator_end(sql: &str, start: usize) -> usize {
    let mut end = start;
    while let Some(ch) = sql[end..].chars().next()
        && is_operator(ch)
    {
        end += ch.len_utf8();
    }
    end
}

fn is_identifier_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_identifier_continue(ch: char) -> bool {
    ch == '_' || ch == '$' || ch.is_alphanumeric()
}

fn is_operator(ch: char) -> bool {
    matches!(
        ch,
        '+' | '-'
            | '*'
            | '/'
            | '<'
            | '>'
            | '='
            | '~'
            | '!'
            | '@'
            | '#'
            | '%'
            | '^'
            | '&'
            | '|'
            | ':'
    )
}

pub fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "ALL"
            | "ALTER"
            | "AND"
            | "ANY"
            | "AS"
            | "ASC"
            | "BEGIN"
            | "BETWEEN"
            | "BY"
            | "CASE"
            | "CHECK"
            | "COLUMN"
            | "COMMIT"
            | "CONFLICT"
            | "CONSTRAINT"
            | "CREATE"
            | "CROSS"
            | "CURRENT_DATE"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "DEFAULT"
            | "DELETE"
            | "DESC"
            | "DISTINCT"
            | "DO"
            | "DROP"
            | "ELSE"
            | "END"
            | "EXCEPT"
            | "EXISTS"
            | "FALSE"
            | "FETCH"
            | "FOR"
            | "FOREIGN"
            | "FROM"
            | "FULL"
            | "GROUP"
            | "HAVING"
            | "ILIKE"
            | "IN"
            | "INDEX"
            | "INNER"
            | "INSERT"
            | "INTERSECT"
            | "INTO"
            | "IS"
            | "JOIN"
            | "LATERAL"
            | "LEFT"
            | "LIKE"
            | "LIMIT"
            | "NOT"
            | "NULL"
            | "NULLS"
            | "RECURSIVE"
            | "OFFSET"
            | "ON"
            | "OR"
            | "ORDER"
            | "OUTER"
            | "OVER"
            | "PARTITION"
            | "PRIMARY"
            | "REFERENCES"
            | "RETURNING"
            | "RIGHT"
            | "ROLLBACK"
            | "SELECT"
            | "SET"
            | "TABLE"
            | "THEN"
            | "TRUE"
            | "UNION"
            | "UNIQUE"
            | "UPDATE"
            | "USING"
            | "VALUES"
            | "VIEW"
            | "WHEN"
            | "WHERE"
            | "WITH"
    )
}

pub fn is_builtin_function(word: &str) -> bool {
    matches!(
        word,
        "ABS"
            | "ARRAY_AGG"
            | "AVG"
            | "CEIL"
            | "COALESCE"
            | "CONCAT"
            | "COUNT"
            | "CURRENT_SCHEMA"
            | "DATE_PART"
            | "DATE_TRUNC"
            | "DENSE_RANK"
            | "FLOOR"
            | "GREATEST"
            | "JSON_AGG"
            | "JSON_BUILD_OBJECT"
            | "LAG"
            | "LEAD"
            | "LEAST"
            | "LENGTH"
            | "LOWER"
            | "MAX"
            | "MIN"
            | "NOW"
            | "NULLIF"
            | "RANK"
            | "ROUND"
            | "ROW_NUMBER"
            | "STRING_AGG"
            | "SUBSTRING"
            | "SUM"
            | "TO_CHAR"
            | "TRIM"
            | "UPPER"
    )
}

pub const COMPLETION_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "JOIN",
    "LEFT JOIN",
    "RIGHT JOIN",
    "INNER JOIN",
    "WHERE",
    "GROUP BY",
    "ORDER BY",
    "AS",
    "ON",
    "AND",
    "OR",
    "IN",
    "IS NULL",
    "IS NOT NULL",
    "ASC",
    "DESC",
    "LIMIT",
    "OFFSET",
];

pub const BUILTIN_FUNCTIONS: &[&str] = &[
    "ABS",
    "ARRAY_AGG",
    "AVG",
    "CEIL",
    "COALESCE",
    "CONCAT",
    "COUNT",
    "CURRENT_SCHEMA",
    "DATE_PART",
    "DATE_TRUNC",
    "DENSE_RANK",
    "FLOOR",
    "GREATEST",
    "JSON_AGG",
    "JSON_BUILD_OBJECT",
    "LAG",
    "LEAD",
    "LEAST",
    "LENGTH",
    "LOWER",
    "MAX",
    "MIN",
    "NOW",
    "NULLIF",
    "RANK",
    "ROUND",
    "ROW_NUMBER",
    "STRING_AGG",
    "SUBSTRING",
    "SUM",
    "TO_CHAR",
    "TRIM",
    "UPPER",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexes_postgres_syntax_and_incomplete_input() {
        let sql = "SELECT U.name, count(*) FROM users U WHERE U.id = $1 AND U.note = 'it''s";
        let tokens = lex_sql(sql);
        let meaningful: Vec<_> = tokens
            .iter()
            .map(|token| (token.kind, token.text(sql)))
            .collect();

        assert!(meaningful.contains(&(SqlTokenKind::Keyword, "SELECT")));
        assert!(meaningful.contains(&(SqlTokenKind::Function, "count")));
        assert!(meaningful.contains(&(SqlTokenKind::Parameter, "$1")));
        assert!(meaningful.contains(&(SqlTokenKind::String, "'it''s")));
    }

    #[test]
    fn supports_nested_comments_and_dollar_quoted_strings() {
        let sql = "/* outer /* nested */ done */ SELECT $tag$hello 'world'$tag$";
        let tokens = lex_sql(sql);
        assert_eq!(tokens[0].kind, SqlTokenKind::Comment);
        assert_eq!(tokens[0].text(sql), "/* outer /* nested */ done */");
        assert_eq!(tokens[2].kind, SqlTokenKind::String);
        assert_eq!(tokens[2].text(sql), "$tag$hello 'world'$tag$");
    }

    #[test]
    fn escape_string_prefix_keeps_escaped_quotes_inside_the_literal() {
        let sql = r"SELECT E'not \'DELETE'";
        let tokens = lex_sql(sql);

        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[1].kind, SqlTokenKind::String);
        assert_eq!(tokens[1].text(sql), r"E'not \'DELETE'");
    }

    #[test]
    fn highlights_identifiers_without_punctuation() {
        let highlights = highlight_sql("SELECT users.id FROM users");
        assert_eq!(highlights[0].kind, HighlightKind::Keyword);
        assert!(
            highlights
                .iter()
                .any(|highlight| highlight.kind == HighlightKind::Identifier)
        );
        assert_eq!(highlights.len(), 5);
    }
}
