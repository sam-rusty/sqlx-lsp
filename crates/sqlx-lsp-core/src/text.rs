/// An LSP-style UTF-16 position without a dependency on protocol-specific types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

/// Converts between UTF-8 byte offsets used by parsers and UTF-16 positions used by LSP.
#[derive(Clone, Debug)]
pub struct LineIndex {
    line_starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(
            text.bytes()
                .enumerate()
                .filter_map(|(index, byte)| (byte == b'\n').then_some(index + 1)),
        );
        Self { line_starts }
    }

    pub fn offset(&self, text: &str, position: Position) -> Option<usize> {
        let line_start = *self.line_starts.get(position.line as usize)?;
        let next_line_start = self
            .line_starts
            .get(position.line as usize + 1)
            .copied()
            .unwrap_or(text.len());
        let line_end = line_content_end(text, line_start, next_line_start);
        let line = text.get(line_start..line_end)?;

        let mut utf16_units = 0_u32;
        for (byte_offset, ch) in line.char_indices() {
            if utf16_units == position.character {
                return Some(line_start + byte_offset);
            }
            utf16_units += ch.len_utf16() as u32;
            if utf16_units > position.character {
                // The requested position bisects a UTF-16 surrogate pair.
                return None;
            }
        }

        (utf16_units == position.character).then_some(line_end)
    }

    pub fn position(&self, text: &str, offset: usize) -> Option<Position> {
        if offset > text.len() || !text.is_char_boundary(offset) {
            return None;
        }
        let line = self.line_starts.partition_point(|start| *start <= offset) - 1;
        let line_start = self.line_starts[line];
        let next_line_start = self
            .line_starts
            .get(line + 1)
            .copied()
            .unwrap_or(text.len());
        let line_end = line_content_end(text, line_start, next_line_start);
        if offset > line_end {
            // There is no LSP position between the bytes of a CRLF delimiter.
            return None;
        }
        let character = text.get(line_start..offset)?.encode_utf16().count() as u32;
        Some(Position {
            line: line as u32,
            character,
        })
    }
}

fn line_content_end(text: &str, line_start: usize, next_line_start: usize) -> usize {
    let line = &text.as_bytes()[line_start..next_line_start];
    if line.ends_with(b"\r\n") {
        next_line_start - 2
    } else if line.ends_with(b"\n") {
        next_line_start - 1
    } else {
        next_line_start
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_utf16_positions() {
        let text = "🦀 rust\nSELECT café";
        let index = LineIndex::new(text);
        let offset = text.find("rust").unwrap();

        let position = index.position(text, offset).unwrap();
        assert_eq!(
            position,
            Position {
                line: 0,
                character: 3
            }
        );
        assert_eq!(index.offset(text, position), Some(offset));

        let cafe_end = text.find("café").unwrap() + "café".len();
        let position = index.position(text, cafe_end).unwrap();
        assert_eq!(
            position,
            Position {
                line: 1,
                character: 11
            }
        );
        assert_eq!(index.offset(text, position), Some(cafe_end));
    }

    #[test]
    fn rejects_a_position_inside_a_surrogate_pair() {
        let text = "🦀";
        let index = LineIndex::new(text);
        assert_eq!(
            index.offset(
                text,
                Position {
                    line: 0,
                    character: 1,
                },
            ),
            None
        );
    }

    #[test]
    fn rejects_positions_past_the_end_of_a_line() {
        let text = "one\ntwo";
        let index = LineIndex::new(text);

        assert_eq!(
            index.offset(
                text,
                Position {
                    line: 0,
                    character: 3,
                },
            ),
            Some(3)
        );
        assert_eq!(
            index.offset(
                text,
                Position {
                    line: 0,
                    character: 4,
                },
            ),
            None
        );
    }

    #[test]
    fn excludes_crlf_delimiters_from_lsp_positions() {
        let text = "one\r\ntwo";
        let index = LineIndex::new(text);

        assert_eq!(
            index.offset(
                text,
                Position {
                    line: 0,
                    character: 3,
                },
            ),
            Some(3)
        );
        assert_eq!(
            index.offset(
                text,
                Position {
                    line: 0,
                    character: 4,
                },
            ),
            None
        );
        assert_eq!(index.position(text, 4), None);
        assert_eq!(
            index.position(text, 5),
            Some(Position {
                line: 1,
                character: 0,
            })
        );
    }
}
