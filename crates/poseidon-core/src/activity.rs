//! Wire shapes for the "Summarize activity" feature: what a person did in a time
//! window, normalised across providers. Pure data - no IO, no provider concepts.
//!
//! A provider turns its own history into [`ActivityEvent`]s; the server merges them with
//! other sources and hands the result to the AI layer. See `docs/design/activity-summary.md`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::member::identity_tokens;

/// Hard ceiling on how long a window may be, so a bad request cannot ask a provider for
/// years of history.
pub const MAX_ACTIVITY_WINDOW_DAYS: i64 = 31;

/// Fallback window when the owner has no previous update to anchor on.
pub const DEFAULT_ACTIVITY_WINDOW_HOURS: i64 = 24;

/// The half-open interval `[since, until)` an activity summary covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityWindow {
    pub since: DateTime<Utc>,
    pub until: DateTime<Utc>,
}

impl ActivityWindow {
    /// Build a window, repairing the common mistakes of an untrusted caller: swapped bounds
    /// are put the right way round, a window longer than [`MAX_ACTIVITY_WINDOW_DAYS`] is
    /// clipped to its most recent days, and an empty window is widened to the default.
    pub fn new(since: DateTime<Utc>, until: DateTime<Utc>) -> Self {
        let (mut since, until) = if since <= until {
            (since, until)
        } else {
            (until, since)
        };
        if since == until {
            since = until - chrono::Duration::hours(DEFAULT_ACTIVITY_WINDOW_HOURS);
        }
        let longest = chrono::Duration::days(MAX_ACTIVITY_WINDOW_DAYS);
        if until - since > longest {
            since = until - longest;
        }
        Self { since, until }
    }

    /// The window ending `now` that starts at `last_update` when there is one, else
    /// [`DEFAULT_ACTIVITY_WINDOW_HOURS`] earlier. "Since my last standup update."
    pub fn since_last_update(last_update: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Self {
        let since = last_update
            .filter(|t| *t < now)
            .unwrap_or(now - chrono::Duration::hours(DEFAULT_ACTIVITY_WINDOW_HOURS));
        Self::new(since, now)
    }

    /// Whether `t` falls inside the window.
    pub fn contains(&self, t: DateTime<Utc>) -> bool {
        t >= self.since && t < self.until
    }
}

/// Who an activity summary is about. Matched against work-item creators / assignees, pull-request
/// authors and commit authors by the same identity tokens team rosters use, so a display-name
/// variant (`Jon` vs `Jonathan`) still resolves when the sign-in identity agrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityPerson {
    pub name: String,
    /// Sign-in / email-style identity. Strongly preferred: it is what the tracker's queries key on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique_name: Option<String>,
}

impl ActivityPerson {
    /// The lowercase tokens that identify this person.
    pub fn tokens(&self) -> Vec<String> {
        identity_tokens(Some(&self.name), self.unique_name.as_deref())
    }

    /// Whether a name / sign-in pair from the tracker is this person.
    pub fn matches(&self, name: Option<&str>, unique_name: Option<&str>) -> bool {
        let mine = self.tokens();
        identity_tokens(name, unique_name)
            .iter()
            .any(|t| mine.contains(t))
    }
}

/// What kind of thing happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    WorkItemCreated,
    WorkItemChanged,
    WorkItemClosed,
    /// The item is shown only as context: a pull request the person authored links to it, but the
    /// person made no edit to the item themselves. It is NOT a claim that they worked on the item,
    /// and a mere mention in a session never produces one.
    WorkItemReferenced,
    PrAuthored,
    PrMerged,
    PrReviewed,
    /// A pull request someone else (often a pipeline the person owns) raised against a work item
    /// the person created. Shown under that item; not claimed as the person's own authorship.
    PrOnYourItem,
    Commit,
}

impl ActivityKind {
    /// Whether this event is about a work item (as opposed to a PR or commit).
    pub fn is_work_item(self) -> bool {
        matches!(
            self,
            Self::WorkItemCreated
                | Self::WorkItemChanged
                | Self::WorkItemClosed
                | Self::WorkItemReferenced
        )
    }

    /// Whether this event is about a pull request.
    pub fn is_pull_request(self) -> bool {
        matches!(
            self,
            Self::PrAuthored | Self::PrMerged | Self::PrReviewed | Self::PrOnYourItem
        )
    }

    /// Short human label used in prompts.
    pub fn label(self) -> &'static str {
        match self {
            Self::WorkItemCreated => "created",
            Self::WorkItemChanged => "changed",
            Self::WorkItemClosed => "closed",
            Self::WorkItemReferenced => "context for your pull request",
            Self::PrAuthored => "authored",
            Self::PrMerged => "merged",
            Self::PrReviewed => "reviewed",
            Self::PrOnYourItem => "raised on your item",
            Self::Commit => "committed",
        }
    }
}

/// The person's OWN substantive edits to one work item inside a window, as classified from the
/// tracker's per-edit history. This is the evidence that a work item belongs in an update: being
/// assigned an item, being its recorded creator, being its last editor, or having it show up on a
/// board is not.
///
/// Board rank, board column and tag-only edits are grooming, not work, and never produce one of
/// these. A person who only reordered the board has no `ItemEdits` for those items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemEdits {
    /// When the person created the item, if that happened inside the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<DateTime<Utc>>,
    /// When the person moved the item into a done state, if that happened inside the window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed: Option<DateTime<Utc>>,
    /// The person's latest qualifying edit inside the window.
    pub last_edit: DateTime<Utc>,
    /// Whether the person left a comment inside the window.
    #[serde(default)]
    pub commented: bool,
}

/// One thing a person did, normalised across providers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub at: DateTime<Utc>,
    pub kind: ActivityKind,
    pub provider: String,
    /// The team (board) it was found under.
    #[serde(default)]
    pub team: String,
    /// Work-item or pull-request id. `None` for commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<i64>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Web URL in the provider's UI. The summary cites it verbatim.
    #[serde(default)]
    pub url: String,
    /// For a pull request: the work items it is linked to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_work_items: Vec<i64>,
}

/// What one source contributed, plus anything the user should know about its limits
/// (an auth failure, a truncated page, a source that was unavailable).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivitySource {
    pub name: String,
    pub events: Vec<ActivityEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, hour, 0, 0).unwrap()
    }

    #[test]
    fn window_keeps_a_normal_range_untouched() {
        let w = ActivityWindow::new(t(11, 10), t(12, 10));
        assert_eq!((w.since, w.until), (t(11, 10), t(12, 10)));
    }

    #[test]
    fn window_puts_swapped_bounds_the_right_way_round() {
        let w = ActivityWindow::new(t(12, 10), t(11, 10));
        assert_eq!((w.since, w.until), (t(11, 10), t(12, 10)));
    }

    #[test]
    fn window_widens_an_empty_range_to_the_default() {
        let w = ActivityWindow::new(t(12, 10), t(12, 10));
        assert_eq!(w.until, t(12, 10));
        assert_eq!(w.since, t(11, 10));
    }

    #[test]
    fn window_clips_an_overlong_range_to_the_most_recent_days() {
        let w = ActivityWindow::new(
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            t(12, 10),
        );
        assert_eq!(w.until, t(12, 10));
        assert_eq!(w.until - w.since, chrono::Duration::days(31));
    }

    #[test]
    fn since_last_update_anchors_on_the_previous_update() {
        let w = ActivityWindow::since_last_update(Some(t(11, 15)), t(12, 10));
        assert_eq!((w.since, w.until), (t(11, 15), t(12, 10)));
    }

    #[test]
    fn since_last_update_falls_back_to_24_hours_without_one() {
        let w = ActivityWindow::since_last_update(None, t(12, 10));
        assert_eq!((w.since, w.until), (t(11, 10), t(12, 10)));
    }

    #[test]
    fn since_last_update_ignores_an_update_stamped_in_the_future() {
        // A clock-skewed or hand-edited marker must not produce an inverted window.
        let w = ActivityWindow::since_last_update(Some(t(13, 10)), t(12, 10));
        assert_eq!((w.since, w.until), (t(11, 10), t(12, 10)));
    }

    #[test]
    fn contains_is_inclusive_of_since_and_exclusive_of_until() {
        let w = ActivityWindow::new(t(11, 10), t(12, 10));
        assert!(w.contains(t(11, 10)));
        assert!(w.contains(t(12, 9)));
        assert!(!w.contains(t(12, 10)));
        assert!(!w.contains(t(11, 9)));
    }

    #[test]
    fn kind_classifiers_partition_the_variants() {
        for k in [
            ActivityKind::WorkItemCreated,
            ActivityKind::WorkItemChanged,
            ActivityKind::WorkItemClosed,
            ActivityKind::WorkItemReferenced,
        ] {
            assert!(k.is_work_item() && !k.is_pull_request());
        }
        for k in [
            ActivityKind::PrAuthored,
            ActivityKind::PrMerged,
            ActivityKind::PrReviewed,
            ActivityKind::PrOnYourItem,
        ] {
            assert!(k.is_pull_request() && !k.is_work_item());
        }
        assert!(!ActivityKind::Commit.is_work_item() && !ActivityKind::Commit.is_pull_request());
    }

    #[test]
    fn event_round_trips_and_omits_empty_optionals() {
        let e = ActivityEvent {
            at: t(12, 9),
            kind: ActivityKind::PrMerged,
            provider: "azure-devops".into(),
            team: "Platform".into(),
            ref_id: Some(410001),
            title: "feat(acr): add cache rules".into(),
            work_item_type: None,
            repository: Some("Infrastructure".into()),
            state: None,
            url: "https://example.test/pr/410001".into(),
            linked_work_items: vec![310001],
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"kind\":\"pr_merged\""));
        assert!(!json.contains("work_item_type"));
        assert!(!json.contains("\"state\""));
        let back: ActivityEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn person_matches_by_name_signin_or_local_part_case_insensitively() {
        let p = ActivityPerson {
            name: "Sam Owner".into(),
            unique_name: Some("Sam.Owner@example.com".into()),
        };
        assert!(p.matches(Some("sam owner"), None));
        assert!(p.matches(None, Some("SAM.OWNER@example.com")));
        assert!(p.matches(Some("S. Owner"), Some("sam.owner@example.com")));
        assert!(!p.matches(Some("Someone Else"), Some("someone@example.com")));
        assert!(!p.matches(None, None));
    }
}
