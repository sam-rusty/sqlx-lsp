//! Ordering and deduplication of completion items.
//!
//! Sort keys, in order: kind priority, how well the label matched what was
//! typed (prefix > word initials > substring), any explicit `sort_order`
//! (table ordinal, pinned suggestions), then name.

use std::cmp::Ordering;

use super::matching::{MatchQuality, match_name};
use super::{Completion, CompletionKind};

pub(super) fn deduplicate_and_sort(
    mut completions: Vec<Completion>,
    typed: &str,
) -> Vec<Completion> {
    completions.sort_unstable_by(|left, right| {
        completion_priority(left.kind)
            .cmp(&completion_priority(right.kind))
            .then_with(|| match_rank(left, typed).cmp(&match_rank(right, typed)))
            .then_with(|| sort_order_rank(left).cmp(&sort_order_rank(right)))
            .then_with(|| cmp_name(&left.label, &right.label))
            .then_with(|| left.detail.cmp(&right.detail))
            .then_with(|| left.label.cmp(&right.label))
    });
    completions.dedup_by(|right, left| {
        left.kind == right.kind
            && left.label.eq_ignore_ascii_case(&right.label)
            && left.detail == right.detail
    });
    if !typed.is_empty()
        && let Some(first) = completions.first_mut()
    {
        first.preselect = true;
    }
    completions
}

fn match_rank(completion: &Completion, typed: &str) -> u8 {
    // Enum labels carry their quotes (`'active'`); match the bare value.
    let label = completion.label.trim_matches('\'');
    match match_name(label, typed) {
        Some(MatchQuality::Prefix) => 0,
        Some(MatchQuality::WordInitials) => 1,
        Some(MatchQuality::Substring) => 2,
        // Items that matched on other grounds (e.g. join conditions matched
        // by table name) stay after direct matches.
        None => 3,
    }
}

fn sort_order_rank(completion: &Completion) -> u32 {
    completion.sort_order.unwrap_or(u32::MAX)
}

fn cmp_name(left: &str, right: &str) -> Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}

fn completion_priority(kind: CompletionKind) -> u8 {
    match kind {
        CompletionKind::EnumMember => 0,
        CompletionKind::JoinCondition => 1,
        CompletionKind::ColumnList => 2,
        CompletionKind::Column => 3,
        CompletionKind::Alias => 4,
        CompletionKind::Table | CompletionKind::View => 5,
        CompletionKind::Scaffold => 6,
        CompletionKind::Type => 7,
        CompletionKind::Schema => 8,
        CompletionKind::Function => 9,
        CompletionKind::Keyword => 10,
    }
}
