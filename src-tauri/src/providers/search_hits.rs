//! Bounded collection when a provider merges independently ordered stores.
//! A scoped search must consider later matches before applying the final
//! limit (#806). A stable sort preserves source order for equal keys.
use crate::commands::session::SearchFilters;
use crate::models::ClaudeMessage;
use std::cmp::Reverse;

pub(super) fn by_timestamp(rows: &mut [ClaudeMessage]) {
    rows.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
}

pub(super) fn by_instant(rows: &mut [ClaudeMessage]) {
    rows.sort_by_cached_key(|msg| {
        let ts = crate::utils::parse_rfc3339_utc(&msg.timestamp);
        (
            Reverse(ts),
            Reverse(ts.is_none().then(|| msg.timestamp.clone())),
        )
    });
}

pub(super) struct RankedHits<'a> {
    rows: Vec<ClaudeMessage>,
    limit: usize,
    filters: &'a SearchFilters<'a>,
    sort: fn(&mut [ClaudeMessage]),
}

impl<'a> RankedHits<'a> {
    pub(super) fn new(
        limit: usize,
        filters: &'a SearchFilters<'a>,
        sort: fn(&mut [ClaudeMessage]),
    ) -> Self {
        Self {
            rows: Vec::new(),
            limit,
            filters,
            sort,
        }
    }

    /// For sources that historically cap before merging, keep that
    /// behavior on an unrestricted query. Filtered queries previously
    /// read all results and only then applied the filter and the cap.
    pub(super) fn source_full(&self) -> bool {
        self.limit == 0 || self.rows.len() >= self.limit && self.filters.is_unrestricted()
    }

    pub(super) fn push(&mut self, msg: ClaudeMessage) {
        if self.limit == 0 || !self.filters.matches(&msg) {
            return;
        }
        self.rows.push(msg);
        if self.rows.len() >= self.limit.saturating_mul(2) {
            self.trim();
        }
    }

    fn trim(&mut self) {
        (self.sort)(&mut self.rows);
        self.rows.truncate(self.limit);
    }

    /// Source candidates are merged and sorted by the caller. Preserve
    /// the original file order for stand-alone, unrestricted loaders.
    pub(super) fn into_candidates(mut self) -> Vec<ClaudeMessage> {
        if self.rows.len() > self.limit {
            self.trim();
        }
        self.rows
    }

    /// One independently ranked group, with no subsequent merge sort.
    pub(super) fn into_ranked(mut self) -> Vec<ClaudeMessage> {
        self.trim();
        self.rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(i: usize) -> ClaudeMessage {
        ClaudeMessage {
            uuid: i.to_string(),
            timestamp: format!("2026-04-01T12:{:02}:00Z", (i * 7) % 17),
            message_type: if i.is_multiple_of(3) {
                "assistant"
            } else {
                "user"
            }
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn late_filtered_hits_and_timestamp_ties_match_a_full_stable_sort() {
        let filter = json!({"messageType":"user"});
        let filters = SearchFilters::parse(&filter);
        for limit in [0, 1, 3, 20, 2000, usize::MAX] {
            let mut matches = RankedHits::new(limit, &filters, by_instant);
            let mut expected: Vec<_> = (0..800).map(row).filter(|m| filters.matches(m)).collect();
            by_timestamp(&mut expected);
            expected.truncate(limit);
            for index in 0..800 {
                matches.push(row(index));
                assert!(matches.rows.len() <= limit.saturating_mul(2));
                assert_eq!(matches.source_full(), limit == 0);
            }
            let ids =
                |rows: Vec<ClaudeMessage>| rows.into_iter().map(|m| m.uuid).collect::<Vec<_>>();
            assert_eq!(ids(matches.into_ranked()), ids(expected));
        }
    }

    #[test]
    fn an_unrestricted_source_keeps_its_original_cap() {
        let filters = SearchFilters::unrestricted();
        let mut matches = RankedHits::new(1, &filters, by_timestamp);
        assert!(!matches.source_full());
        matches.push(row(0));
        assert!(matches.source_full());
        assert_eq!(matches.into_candidates()[0].uuid, "0");
    }
}
