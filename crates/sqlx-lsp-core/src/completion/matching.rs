//! Name matching and small text helpers shared by the completion items.
//!
//! Matching is DataGrip-style: a case-insensitive prefix match ranks first,
//! then word-initial abbreviations (`uid` → `user_id`), then substrings
//! (`mail` → `email`).

/// How well a candidate matched the typed prefix; lower ranks sort first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MatchQuality {
    Prefix = 0,
    WordInitials = 1,
    Substring = 2,
}

/// Matches `candidate` against what the user typed. An empty prefix matches
/// everything as a prefix match.
pub(super) fn match_name(candidate: &str, typed: &str) -> Option<MatchQuality> {
    if typed.is_empty() || starts_with_ignore_case(candidate, typed) {
        return Some(MatchQuality::Prefix);
    }
    if matches_word_initials(candidate, typed) {
        return Some(MatchQuality::WordInitials);
    }
    if contains_ignore_case(candidate, typed) {
        return Some(MatchQuality::Substring);
    }
    None
}

fn starts_with_ignore_case(candidate: &str, prefix: &str) -> bool {
    candidate
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

fn contains_ignore_case(candidate: &str, needle: &str) -> bool {
    if needle.len() > candidate.len() {
        return false;
    }
    (0..=candidate.len() - needle.len()).any(|start| {
        candidate
            .get(start..start + needle.len())
            .is_some_and(|part| part.eq_ignore_ascii_case(needle))
    })
}

/// `uid` matches `user_id`: each typed character consumes the first letter of
/// the next `_`-separated word, extra characters continue within a word
/// (`crat` → `created_at`).
fn matches_word_initials(candidate: &str, typed: &str) -> bool {
    let words: Vec<&str> = candidate
        .split('_')
        .filter(|word| !word.is_empty())
        .collect();
    if words.len() < 2 || typed.len() < 2 {
        return false;
    }
    let mut typed = typed.chars().map(|ch| ch.to_ascii_lowercase()).peekable();
    for word in &words {
        let Some(&first) = typed.peek() else {
            return true;
        };
        let mut word_chars = word.chars().map(|ch| ch.to_ascii_lowercase());
        if word_chars.next() != Some(first) {
            return false;
        }
        typed.next();
        // Let the match continue inside the word: `crat` → `cr(eated) at`.
        for word_char in word_chars {
            match typed.peek() {
                Some(&next) if next == word_char => {
                    typed.next();
                }
                _ => break,
            }
        }
    }
    typed.peek().is_none()
}

/// A short alias for a relation name: uppercased first letter of each `_`
/// word (`order_items` → `OI`).
pub(super) fn default_alias(name: &str) -> String {
    let alias: String = name
        .split('_')
        .filter_map(|word| word.chars().next())
        .map(|ch| ch.to_ascii_uppercase())
        .collect();
    if alias.is_empty() { "T".into() } else { alias }
}

/// [`default_alias`], skipping names already used in the query
/// (case-insensitively): a second join on `businesses` next to `B` gets `B2`.
pub(super) fn unique_alias(name: &str, taken: &[&str]) -> String {
    let base = default_alias(name);
    let is_taken = |candidate: &str| {
        taken
            .iter()
            .any(|used| used.eq_ignore_ascii_case(candidate))
    };
    if !is_taken(&base) {
        return base;
    }
    (2..)
        .map(|counter| format!("{base}{counter}"))
        .find(|candidate| !is_taken(candidate))
        .expect("some numbered alias is free")
}

/// Matches keyword casing to what the user typed: an all-lowercase prefix
/// yields a lowercase keyword; anything else keeps the canonical uppercase.
pub(super) fn match_keyword_case(word: &str, typed: &str) -> String {
    if !typed.is_empty() && typed.chars().all(|ch| !ch.is_ascii_uppercase()) {
        word.to_ascii_lowercase()
    } else {
        word.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_beats_initials_beats_substring() {
        assert_eq!(match_name("user_id", "use"), Some(MatchQuality::Prefix));
        assert_eq!(
            match_name("user_id", "uid"),
            Some(MatchQuality::WordInitials)
        );
        assert_eq!(match_name("email", "mail"), Some(MatchQuality::Substring));
        assert_eq!(match_name("email", "xyz"), None);
    }

    #[test]
    fn word_initials_continue_within_words() {
        assert_eq!(
            match_name("created_at", "crat"),
            Some(MatchQuality::WordInitials)
        );
        assert_eq!(
            match_name("created_at", "ca"),
            Some(MatchQuality::WordInitials)
        );
        assert_eq!(match_name("created_at", "cx"), None);
    }

    #[test]
    fn empty_prefix_matches_everything() {
        assert_eq!(match_name("anything", ""), Some(MatchQuality::Prefix));
    }

    #[test]
    fn aliases_take_word_initials() {
        assert_eq!(default_alias("users"), "U");
        assert_eq!(default_alias("order_items"), "OI");
    }

    #[test]
    fn taken_aliases_get_a_numbered_suffix() {
        assert_eq!(unique_alias("users", &[]), "U");
        assert_eq!(unique_alias("users", &["u"]), "U2");
        assert_eq!(unique_alias("users", &["U", "u2"]), "U3");
    }

    #[test]
    fn keyword_case_follows_typed_prefix() {
        assert_eq!(match_keyword_case("SELECT", "sel"), "select");
        assert_eq!(match_keyword_case("SELECT", "SEL"), "SELECT");
        assert_eq!(match_keyword_case("SELECT", "Sel"), "SELECT");
        assert_eq!(match_keyword_case("SELECT", ""), "SELECT");
    }
}
