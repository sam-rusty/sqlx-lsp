use std::ops::Range;

use thiserror::Error;
use tree_sitter::{Node, Parser};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacroKind {
    Query,
    QueryAs,
    QueryScalar,
    DynamicQueryAs,
    DynamicQueryScalar,
}

impl MacroKind {
    fn from_path(path: &str) -> Option<Self> {
        match path.rsplit("::").next()? {
            "query" => Some(Self::Query),
            "query_as" => Some(Self::QueryAs),
            "query_scalar" => Some(Self::QueryScalar),
            "dynamic_query_as" => Some(Self::DynamicQueryAs),
            "dynamic_query_scalar" => Some(Self::DynamicQueryScalar),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct EmbeddedQuery {
    pub kind: MacroKind,
    /// The byte range of the complete Rust string, including delimiters.
    pub literal_range: Range<usize>,
    /// The byte range containing string content, excluding delimiters.
    pub content_range: Range<usize>,
    /// Decoded SQL presented to SQL analysis.
    pub sql: String,
    projection: OffsetProjection,
}

impl EmbeddedQuery {
    /// Maps an absolute UTF-8 byte offset in the Rust document to decoded SQL.
    pub fn sql_offset_at_source(&self, source_offset: usize) -> Option<usize> {
        if !self.content_range.contains(&source_offset) && source_offset != self.content_range.end {
            return None;
        }
        self.projection
            .sql_offset(self.content_range.start, source_offset)
    }

    /// Maps a decoded SQL byte offset back to an absolute Rust document offset.
    pub fn source_offset_at_sql(&self, sql_offset: usize) -> Option<usize> {
        if sql_offset > self.sql.len() {
            return None;
        }
        self.projection
            .source_offset(self.content_range.start, sql_offset)
    }

    pub fn contains_source_offset(&self, source_offset: usize) -> bool {
        self.content_range.start <= source_offset && source_offset <= self.content_range.end
    }
}

#[derive(Clone, Debug, Default)]
pub struct RustDocument {
    queries: Vec<EmbeddedQuery>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RustParseError {
    #[error("failed to load the Rust Tree-sitter grammar")]
    Grammar,
    #[error("Tree-sitter did not return a syntax tree")]
    NoTree,
}

impl RustDocument {
    pub fn parse(source: &str) -> Result<Self, RustParseError> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .map_err(|_| RustParseError::Grammar)?;
        let tree = parser.parse(source, None).ok_or(RustParseError::NoTree)?;
        let mut queries = Vec::new();
        collect_queries(tree.root_node(), source, &mut queries);
        queries.sort_by_key(|query| query.literal_range.start);
        Ok(Self { queries })
    }

    pub fn queries(&self) -> &[EmbeddedQuery] {
        &self.queries
    }

    pub fn query_at_source_offset(&self, source_offset: usize) -> Option<&EmbeddedQuery> {
        let candidate = self
            .queries
            .partition_point(|query| query.content_range.start <= source_offset)
            .checked_sub(1)?;
        self.queries[candidate]
            .contains_source_offset(source_offset)
            .then(|| &self.queries[candidate])
    }
}

fn collect_queries(root: Node<'_>, source: &str, output: &mut Vec<EmbeddedQuery>) {
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.kind() == "macro_invocation"
            && let Some(macro_node) = node.child_by_field_name("macro")
            && let Some(macro_path) = source.get(macro_node.byte_range())
            && let Some(kind) = MacroKind::from_path(macro_path)
            && let Some(literal) = find_string_literal(node)
            && let Some(query) = decode_literal(kind, literal.byte_range(), source)
        {
            output.push(query);
        }

        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn find_string_literal(root: Node<'_>) -> Option<Node<'_>> {
    let mut children = root.walk();
    let token_tree = root
        .named_children(&mut children)
        .find(|child| child.kind() == "token_tree")?;
    let mut cursor = token_tree.walk();
    loop {
        let node = cursor.node();
        if matches!(node.kind(), "string_literal" | "raw_string_literal") {
            return Some(node);
        }

        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return None;
            }
        }
    }
}

fn decode_literal(
    kind: MacroKind,
    literal_range: Range<usize>,
    source: &str,
) -> Option<EmbeddedQuery> {
    let literal = source.get(literal_range.clone())?;
    if literal.starts_with('r') {
        decode_raw_literal(kind, literal_range, literal)
    } else {
        decode_ordinary_literal(kind, literal_range, literal)
    }
}

fn decode_raw_literal(
    kind: MacroKind,
    literal_range: Range<usize>,
    literal: &str,
) -> Option<EmbeddedQuery> {
    let bytes = literal.as_bytes();
    let mut quote = 1;
    while bytes.get(quote) == Some(&b'#') {
        quote += 1;
    }
    if bytes.get(quote) != Some(&b'"') {
        return None;
    }

    let hashes = quote - 1;
    let content_start_in_literal = quote + 1;
    let closing = format!("\"{}", "#".repeat(hashes));
    let content_end_in_literal = literal
        .strip_suffix(&closing)
        .map(str::len)
        .unwrap_or(literal.len());
    if content_end_in_literal < content_start_in_literal {
        return None;
    }

    let content_range = literal_range.start + content_start_in_literal
        ..literal_range.start + content_end_in_literal;
    let content = &literal[content_start_in_literal..content_end_in_literal];
    let mut projection = ProjectionBuilder::new(content_range.clone());
    for (relative_start, ch) in content.char_indices() {
        let source_start = content_range.start + relative_start;
        let source_end = source_start + ch.len_utf8();
        projection.push(source_start..source_end, ch);
    }

    Some(projection.finish(kind, literal_range, content_range))
}

fn decode_ordinary_literal(
    kind: MacroKind,
    literal_range: Range<usize>,
    literal: &str,
) -> Option<EmbeddedQuery> {
    if !literal.starts_with('"') {
        return None;
    }
    let content_start_in_literal = 1;
    let content_end_in_literal = if literal.len() > 1 && literal.ends_with('"') {
        literal.len() - 1
    } else {
        literal.len()
    };
    let content_range = literal_range.start + content_start_in_literal
        ..literal_range.start + content_end_in_literal;
    let content = &literal[content_start_in_literal..content_end_in_literal];
    let mut projection = ProjectionBuilder::new(content_range.clone());

    let mut index = 0;
    while index < content.len() {
        let source_start = content_range.start + index;
        let ch = content[index..].chars().next()?;
        if ch != '\\' {
            let source_end = source_start + ch.len_utf8();
            projection.push(source_start..source_end, ch);
            index += ch.len_utf8();
            continue;
        }

        let escape_start = index;
        index += 1;
        let Some(escaped) = content[index..].chars().next() else {
            projection.push(source_start..source_start + 1, '\\');
            break;
        };
        index += escaped.len_utf8();

        match escaped {
            '\\' => projection.push(source_start..content_range.start + index, '\\'),
            '"' => projection.push(source_start..content_range.start + index, '"'),
            'n' => projection.push(source_start..content_range.start + index, '\n'),
            'r' => projection.push(source_start..content_range.start + index, '\r'),
            't' => projection.push(source_start..content_range.start + index, '\t'),
            '0' => projection.push(source_start..content_range.start + index, '\0'),
            'x' => {
                let hex_end = (index + 2).min(content.len());
                let hex = &content[index..hex_end];
                if hex.len() == 2
                    && let Ok(value) = u8::from_str_radix(hex, 16)
                    && value.is_ascii()
                {
                    index = hex_end;
                    projection.push(source_start..content_range.start + index, value as char);
                } else {
                    projection.push(source_start..content_range.start + index, 'x');
                }
            }
            'u' if content[index..].starts_with('{') => {
                if let Some(close) = content[index + 1..].find('}') {
                    let close = index + 1 + close;
                    let digits = content[index + 1..close].replace('_', "");
                    if let Ok(value) = u32::from_str_radix(&digits, 16)
                        && let Some(decoded) = char::from_u32(value)
                    {
                        index = close + 1;
                        projection.push(source_start..content_range.start + index, decoded);
                        continue;
                    }
                }
                projection.push(source_start..content_range.start + index, 'u');
            }
            '\n' => {
                while let Some(whitespace) = content[index..].chars().next()
                    && whitespace.is_whitespace()
                {
                    index += whitespace.len_utf8();
                }
                projection.skip(source_start..content_range.start + index);
            }
            '\r' if content[index..].starts_with('\n') => {
                index += 1;
                while let Some(whitespace) = content[index..].chars().next()
                    && whitespace.is_whitespace()
                {
                    index += whitespace.len_utf8();
                }
                projection.skip(source_start..content_range.start + index);
            }
            other => projection.push(
                content_range.start + escape_start..content_range.start + index,
                other,
            ),
        }
    }

    Some(projection.finish(kind, literal_range, content_range))
}

struct ProjectionBuilder {
    sql: String,
    segments: Vec<ProjectionSegment>,
}

impl ProjectionBuilder {
    fn new(content_range: Range<usize>) -> Self {
        Self {
            sql: String::with_capacity(content_range.len()),
            segments: Vec::new(),
        }
    }

    fn push(&mut self, source: Range<usize>, decoded: char) {
        let sql_start = self.sql.len();
        self.sql.push(decoded);
        let sql_end = self.sql.len();
        // ASCII source maps one-to-one. Store only discontinuities (escapes and
        // multibyte characters), making the common raw-string projection O(1).
        if source.len() != 1 || decoded.len_utf8() != 1 {
            self.segments.push(ProjectionSegment {
                source,
                sql: sql_start..sql_end,
            });
        }
    }

    fn skip(&mut self, source: Range<usize>) {
        if !source.is_empty() {
            let sql_offset = self.sql.len();
            self.segments.push(ProjectionSegment {
                source,
                sql: sql_offset..sql_offset,
            });
        }
    }

    fn finish(
        self,
        kind: MacroKind,
        literal_range: Range<usize>,
        content_range: Range<usize>,
    ) -> EmbeddedQuery {
        EmbeddedQuery {
            kind,
            literal_range,
            content_range,
            sql: self.sql,
            projection: OffsetProjection {
                segments: self.segments.into_boxed_slice(),
            },
        }
    }
}

#[derive(Clone, Debug)]
struct OffsetProjection {
    segments: Box<[ProjectionSegment]>,
}

#[derive(Clone, Debug)]
struct ProjectionSegment {
    source: Range<usize>,
    sql: Range<usize>,
}

impl OffsetProjection {
    fn sql_offset(&self, content_start: usize, source_offset: usize) -> Option<usize> {
        let relative = source_offset.checked_sub(content_start)?;
        let Some(segment_index) = self
            .segments
            .partition_point(|segment| segment.source.start <= source_offset)
            .checked_sub(1)
        else {
            return Some(relative);
        };
        let segment = &self.segments[segment_index];

        if source_offset < segment.source.end {
            Some(segment.sql.start)
        } else {
            translate_offset(
                relative,
                segment.source.end - content_start,
                segment.sql.end,
            )
        }
    }

    fn source_offset(&self, content_start: usize, sql_offset: usize) -> Option<usize> {
        let Some(segment_index) = self
            .segments
            .partition_point(|segment| segment.sql.start <= sql_offset)
            .checked_sub(1)
        else {
            return content_start.checked_add(sql_offset);
        };
        let segment = &self.segments[segment_index];

        if sql_offset < segment.sql.end {
            Some(segment.source.start)
        } else {
            translate_offset(
                sql_offset,
                segment.sql.end,
                segment.source.end - content_start,
            )
            .and_then(|relative| content_start.checked_add(relative))
        }
    }
}

fn translate_offset(value: usize, from_anchor: usize, to_anchor: usize) -> Option<usize> {
    if to_anchor >= from_anchor {
        value.checked_add(to_anchor - from_anchor)
    } else {
        value.checked_sub(from_anchor - to_anchor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_all_supported_macro_shapes() {
        let source = r####"
fn queries() {
    let _ = sqlx::query!("SELECT 1");
    let _ = query_as!(User, r#"SELECT * FROM users"#);
    let _ = sqlx::query_scalar!(r###"SELECT count(*) FROM users"###);
    println!("not SQL");
}
"####;

        let document = RustDocument::parse(source).unwrap();
        assert_eq!(document.queries().len(), 3);
        assert_eq!(document.queries()[0].kind, MacroKind::Query);
        assert_eq!(document.queries()[1].kind, MacroKind::QueryAs);
        assert_eq!(document.queries()[2].kind, MacroKind::QueryScalar);
        assert_eq!(document.queries()[1].sql, "SELECT * FROM users");
    }

    #[test]
    fn finds_namespaced_dynamic_query_as_macro() {
        let source = r#"
let user = macros::dynamic_query_as!(
    User,
    "SELECT id, name FROM users WHERE id = $1",
    user_id,
);
"#;

        let document = RustDocument::parse(source).unwrap();
        let query = document.queries().first().unwrap();
        assert_eq!(document.queries().len(), 1);
        assert_eq!(query.kind, MacroKind::DynamicQueryAs);
        assert_eq!(query.sql, "SELECT id, name FROM users WHERE id = $1");
    }

    #[test]
    fn decodes_ordinary_strings_and_maps_both_directions() {
        let source = r#"sqlx::query!("SELECT\nU.name FROM users AS U")"#;
        let document = RustDocument::parse(source).unwrap();
        let query = &document.queries()[0];
        assert_eq!(query.sql, "SELECT\nU.name FROM users AS U");

        let rust_u = source.find("U.name").unwrap();
        let sql_u = query.sql.find("U.name").unwrap();
        assert_eq!(query.sql_offset_at_source(rust_u), Some(sql_u));
        assert_eq!(query.source_offset_at_sql(sql_u), Some(rust_u));

        let after_escape = source.find("\\n").unwrap() + 2;
        let after_newline = query.sql.find('\n').unwrap() + 1;
        assert_eq!(
            query.sql_offset_at_source(after_escape),
            Some(after_newline)
        );
        assert_eq!(
            query.source_offset_at_sql(after_newline),
            Some(after_escape)
        );
    }

    #[test]
    fn raw_strings_preserve_quotes_backslashes_and_newlines() {
        let source = r####"sqlx::query!(r##"SELECT 'a\\b'
FROM users"##)"####;
        let document = RustDocument::parse(source).unwrap();
        let query = &document.queries()[0];
        assert_eq!(query.sql, "SELECT 'a\\\\b'\nFROM users");

        let from_source = source.find("FROM").unwrap();
        let from_sql = query.sql.find("FROM").unwrap();
        assert_eq!(query.sql_offset_at_source(from_source), Some(from_sql));
        assert_eq!(query.source_offset_at_sql(from_sql), Some(from_source));
    }

    #[test]
    fn decodes_unicode_escape_with_a_non_identity_projection() {
        let source = r#"query_scalar!("SELECT '\u{1f980}'")"#;
        let document = RustDocument::parse(source).unwrap();
        let query = &document.queries()[0];
        assert_eq!(query.sql, "SELECT '🦀'");

        let escape_end = source.find("}'").unwrap() + 1;
        let crab_end = query.sql.find('🦀').unwrap() + '🦀'.len_utf8();
        assert_eq!(query.sql_offset_at_source(escape_end), Some(crab_end));
        assert_eq!(query.source_offset_at_sql(crab_end), Some(escape_end));
    }

    #[test]
    fn sparse_projection_round_trips_decoded_boundaries() {
        let source = r#"query!("a\nbé\
            c\u{1f980}d")"#;
        let document = RustDocument::parse(source).unwrap();
        let query = &document.queries()[0];
        assert_eq!(query.sql, "a\nbéc🦀d");

        for sql_offset in (0..=query.sql.len()).filter(|offset| query.sql.is_char_boundary(*offset))
        {
            let source_offset = query.source_offset_at_sql(sql_offset).unwrap();
            assert_eq!(query.sql_offset_at_source(source_offset), Some(sql_offset));
        }
    }

    #[test]
    fn ascii_raw_strings_need_no_projection_segments() {
        let sql = "SELECT id, name FROM users WHERE active = true; ".repeat(2_000);
        let source = format!(r##"query!(r#"{sql}"#)"##);
        let document = RustDocument::parse(&source).unwrap();
        let query = &document.queries()[0];

        assert!(query.projection.segments.is_empty());
        assert_eq!(
            query.sql_offset_at_source(query.content_range.end),
            Some(sql.len())
        );
        assert_eq!(
            query.source_offset_at_sql(sql.len()),
            Some(query.content_range.end)
        );
    }

    #[test]
    fn returns_query_only_for_offsets_inside_string_content() {
        let source = r#"let row = query!("SELECT 1");"#;
        let document = RustDocument::parse(source).unwrap();
        assert!(
            document
                .query_at_source_offset(source.find("SELECT").unwrap())
                .is_some()
        );
        assert!(
            document
                .query_at_source_offset(source.find("query").unwrap())
                .is_none()
        );
    }

    #[test]
    fn finds_the_correct_query_with_many_macros() {
        let source = (0..100)
            .map(|index| format!("let _ = query!(\"SELECT {index}\");\n"))
            .collect::<String>();
        let document = RustDocument::parse(&source).unwrap();

        let last_query = source.rfind("SELECT 99").unwrap();
        assert_eq!(
            document
                .query_at_source_offset(last_query)
                .map(|query| query.sql.as_str()),
            Some("SELECT 99")
        );
        assert!(document.query_at_source_offset(source.len()).is_none());
    }
}
