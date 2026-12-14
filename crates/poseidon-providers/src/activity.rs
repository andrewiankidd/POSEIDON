//! Turn already-normalised provider data into [`ActivityEvent`]s for one person.
//!
//! These are pure functions over core shapes, so every provider shares them and they are tested
//! against concrete inputs with no network. What the *store* already holds (pull requests,
//! commits) is mapped here; what only the provider can answer (which work items a person edited)
//! is fetched by the provider and then mapped here too.
//!
//! The governing rule is **evidence of the person's own work**. An update lists what a person did,
//! not everything they are attached to, so a work item only becomes an event when the tracker's
//! per-edit history shows *that person* made a substantive edit inside the window. Being assigned
//! an item, being its recorded creator (items created through someone's token by a script or an
//! agent show them as creator), being its last editor, or being tagged on it is not evidence, and
//! neither is board grooming: rank, board-column and tag-only edits are ignored. See
//! [`classify_edits`].
//!
//! Known limits, by design:
//! - A pull request has no per-vote timestamp, so "reviewed" is not reported, and approving a pull
//!   request without commenting never counts.
//! - Work the tracker cannot see (an investigation that edited nothing) is not reported from the
//!   tracker; the person's own session notes are the only source for it.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use poseidon_core::{
    ActivityEvent, ActivityKind, ActivityPerson, ActivityWindow, CommitActivity, ItemEdits,
    PrStatus, PullRequest, WorkItem,
};

/// The Azure DevOps WIQL for work items `person` has EVER edited since `since` (by last change
/// date). This only produces *candidates*: an item is reported only if [`classify_edits`] then finds
/// a substantive edit by the person inside the window. It deliberately does NOT select on
/// `CreatedBy` or `AssignedTo`, which are not evidence of work.
///
/// Values are quoted with single quotes doubled, so a name like `O'Brien` cannot break out of the
/// literal. Needs `timePrecision=true` on the request or the time part is dropped.
pub fn build_touched_wiql(person: &ActivityPerson, since: DateTime<Utc>) -> String {
    let who = person
        .unique_name
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| person.name.trim());
    let who = who.replace('\'', "''");
    let since = since.format("%Y-%m-%dT%H:%M:%SZ");
    format!(
        "SELECT [System.Id] FROM WorkItems WHERE [System.ChangedDate] >= '{since}' \
         AND [System.ChangedBy] EVER '{who}' ORDER BY [System.ChangedDate] DESC"
    )
}

/// Whether a workflow state means the work was delivered. Azure DevOps normalisation falls back
/// to the last state-change date when an item has no close date, so `closed_at` alone is NOT proof
/// of closure (an item merely moved to "New" has one); the state has to agree. Same set the
/// capacity report treats as done; a "Removed" item was dropped, not delivered.
fn is_done_state(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "closed" | "resolved" | "done" | "completed"
    )
}

/// One edit to a work item, provider-agnostic: who made it, when, and what it touched. A provider
/// maps its own history format into these and [`classify_edits`] decides what counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawUpdate {
    pub at: DateTime<Utc>,
    pub by_name: Option<String>,
    pub by_unique: Option<String>,
    /// The first edit: the item being created.
    pub is_creation: bool,
    /// Reference names of every field the edit changed (Azure DevOps style, `System.Title`).
    pub fields_changed: Vec<String>,
    /// The state the edit moved the item into, when it changed state.
    pub state_to: Option<String>,
    /// The edit added or removed a link (parent, related, pull request, hyperlink).
    pub links_changed: bool,
}

/// The field a comment lands in.
const COMMENT_FIELD: &str = "System.History";

/// Fields that change as a side effect of grooming or of the tracker's bookkeeping, never because a
/// person did work on the item. An edit that touches only these is not evidence.
fn is_noise_field(field: &str) -> bool {
    field.starts_with("WEF_")
        || matches!(
            field,
            "System.Rev"
                | "System.AuthorizedDate"
                | "System.RevisedDate"
                | "System.ChangedDate"
                | "System.ChangedBy"
                | "System.Watermark"
                | "System.CommentCount"
                | "System.AuthorizedAs"
                | "System.PersonId"
                // Grooming: tags, board position and board column are how the backlog is ordered,
                // not work on the item. A board review (by a person or by an assistant acting for
                // them) rewrites these across dozens of items.
                | "System.Tags"
                | "System.BoardColumn"
                | "System.BoardColumnDone"
                | "System.BoardLane"
                | "Microsoft.VSTS.Common.StackRank"
                | "Microsoft.VSTS.Common.BacklogPriority"
                // Derived from a state change, which is reported through `State` itself.
                | "System.Reason"
                | "Microsoft.VSTS.Common.StateChangeDate"
                | "Microsoft.VSTS.Common.ActivatedDate"
                | "Microsoft.VSTS.Common.ActivatedBy"
                | "Microsoft.VSTS.Common.ResolvedDate"
                | "Microsoft.VSTS.Common.ResolvedBy"
                | "Microsoft.VSTS.Common.ResolvedReason"
                | "Microsoft.VSTS.Common.ClosedDate"
                | "Microsoft.VSTS.Common.ClosedBy"
        )
}

/// What `person` themselves did to one work item inside `window`, or `None` when they did nothing
/// that counts.
///
/// An edit counts only when the person made it, it falls inside the window, and it is substantive:
/// creating the item, commenting, changing a link, or changing any field that is not grooming
/// noise (see [`is_noise_field`]). Everyone else's edits are ignored however recent, so an item a
/// colleague is driving, or one the person merely reordered on the board, produces nothing.
pub fn classify_edits(
    updates: &[RawUpdate],
    person: &ActivityPerson,
    window: &ActivityWindow,
) -> Option<ItemEdits> {
    let mut created: Option<DateTime<Utc>> = None;
    let mut closed: Option<DateTime<Utc>> = None;
    let mut last: Option<DateTime<Utc>> = None;
    let mut commented = false;
    for u in updates {
        if !window.contains(u.at) || !person.matches(u.by_name.as_deref(), u.by_unique.as_deref()) {
            continue;
        }
        let comment = u.fields_changed.iter().any(|f| f == COMMENT_FIELD);
        let substantive = u.is_creation
            || u.links_changed
            || comment
            || u.fields_changed
                .iter()
                .any(|f| f != COMMENT_FIELD && !is_noise_field(f));
        if !substantive {
            continue;
        }
        if u.is_creation {
            created = created.max(Some(u.at));
        }
        if u.state_to.as_deref().is_some_and(is_done_state) {
            closed = closed.max(Some(u.at));
        }
        commented |= comment;
        last = last.max(Some(u.at));
    }
    last.map(|last_edit| ItemEdits {
        created,
        closed,
        last_edit,
        commented,
    })
}

/// Events for work items the person demonstrably worked on.
///
/// Only items with an entry in `edits` (see [`classify_edits`]) produce events; every other item in
/// `items` is silently skipped, which is how assigned-only, creator-only and board-grooming-only
/// items stay out of an update.
///
/// - created by the person inside the window -> `WorkItemCreated`
/// - moved into a done state by the person inside the window (and still in one) ->
///   `WorkItemClosed`
/// - otherwise edited or commented on by the person inside the window -> `WorkItemChanged`, timed at
///   their latest qualifying edit
///
/// An item that was both created and closed reports both.
pub fn work_item_events(
    items: &[WorkItem],
    edits: &HashMap<i64, ItemEdits>,
    window: &ActivityWindow,
) -> Vec<ActivityEvent> {
    let mut out = Vec::new();
    for it in items {
        let Some(e) = edits.get(&it.id) else {
            continue;
        };
        let mut emitted = false;
        if let Some(at) = e.created.filter(|c| window.contains(*c)) {
            out.push(work_item_event(it, ActivityKind::WorkItemCreated, at));
            emitted = true;
        }
        if let Some(at) = e.closed.filter(|c| window.contains(*c)) {
            if is_done_state(&it.state) {
                out.push(work_item_event(it, ActivityKind::WorkItemClosed, at));
                emitted = true;
            }
        }
        if !emitted && window.contains(e.last_edit) {
            out.push(work_item_event(
                it,
                ActivityKind::WorkItemChanged,
                e.last_edit,
            ));
        }
    }
    out
}

/// Events for work items that are part of the picture only because the person's sessions or pull
/// requests relate to them. Items in `already` (ids the tracker reported the person touching) are
/// skipped so nothing is listed twice.
///
/// The event time is clamped into the window: the item may not have changed in the window at all,
/// but it belongs to the window's activity, and an event outside the window would be discarded
/// when the events are grouped.
pub fn referenced_work_item_events(
    items: &[WorkItem],
    already: &HashSet<i64>,
    window: &ActivityWindow,
) -> Vec<ActivityEvent> {
    let latest = window.until - Duration::seconds(1);
    items
        .iter()
        .filter(|it| !already.contains(&it.id))
        .map(|it| {
            let at = it.changed_at.clamp(window.since, latest);
            work_item_event(it, ActivityKind::WorkItemReferenced, at)
        })
        .collect()
}

fn work_item_event(it: &WorkItem, kind: ActivityKind, at: DateTime<Utc>) -> ActivityEvent {
    ActivityEvent {
        at,
        kind,
        provider: it.provider.clone(),
        team: it.team.clone(),
        ref_id: Some(it.id),
        title: it.title.clone(),
        work_item_type: Some(it.work_item_type.clone()),
        repository: None,
        state: Some(it.state.clone()),
        url: it.url.clone(),
        linked_work_items: Vec::new(),
    }
}

/// Events for pull requests that belong in the person's picture.
///
/// - Authored by the person: one event when raised in the window, another when completed in the
///   window (abandoned PRs report only their creation).
/// - Authored by someone else but linked to a work item in `owned_items` (items the person
///   created): one `PrOnYourItem` event when the PR was raised or completed in the window. This is
///   how pipeline-raised PRs, such as automated base-image updates, are credited to the story that
///   spawned them without claiming the person wrote them.
///
/// `linked_work_items` is copied as given; the caller must have filled it (it is inverted from
/// work-item relations at read time and is empty on a freshly fetched PR).
pub fn pull_request_events(
    prs: &[PullRequest],
    person: &ActivityPerson,
    window: &ActivityWindow,
    owned_items: &HashSet<i64>,
) -> Vec<ActivityEvent> {
    let mut out = Vec::new();
    for pr in prs {
        if person.matches(pr.author.as_deref(), pr.author_unique.as_deref()) {
            if let Some(created) = pr.created_at.filter(|c| window.contains(*c)) {
                out.push(pr_event(pr, ActivityKind::PrAuthored, created));
            }
            if pr.status == PrStatus::Completed {
                if let Some(closed) = pr.closed_at.filter(|c| window.contains(*c)) {
                    out.push(pr_event(pr, ActivityKind::PrMerged, closed));
                }
            }
        } else if pr.linked_work_items.iter().any(|w| owned_items.contains(w)) {
            let created = pr.created_at.filter(|c| window.contains(*c));
            let closed = pr
                .closed_at
                .filter(|c| pr.status == PrStatus::Completed && window.contains(*c));
            if let Some(at) = created.into_iter().chain(closed).max() {
                out.push(pr_event(pr, ActivityKind::PrOnYourItem, at));
            }
        }
    }
    out
}

fn pr_event(pr: &PullRequest, kind: ActivityKind, at: DateTime<Utc>) -> ActivityEvent {
    ActivityEvent {
        at,
        kind,
        provider: pr.provider.clone(),
        team: pr.team.clone(),
        ref_id: Some(pr.id),
        title: pr.title.clone(),
        work_item_type: None,
        repository: pr.repository.clone(),
        state: Some(pr.status.as_str().to_string()),
        url: pr.url.clone(),
        linked_work_items: pr.linked_work_items.clone(),
    }
}

/// One event per commit the person authored in the window. Commits carry no title or url by
/// design (only author, repository and time are collected).
pub fn commit_events(
    commits: &[CommitActivity],
    person: &ActivityPerson,
    provider: &str,
    window: &ActivityWindow,
) -> Vec<ActivityEvent> {
    commits
        .iter()
        .filter(|c| window.contains(c.authored_at))
        .filter(|c| person.matches(Some(&c.author), c.author_email.as_deref()))
        .map(|c| ActivityEvent {
            at: c.authored_at,
            kind: ActivityKind::Commit,
            provider: provider.to_string(),
            team: c.team.clone(),
            ref_id: None,
            title: String::new(),
            work_item_type: None,
            repository: Some(c.repo.clone()),
            state: None,
            url: String::new(),
            linked_work_items: Vec::new(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, hour, 0, 0).unwrap()
    }

    fn window() -> ActivityWindow {
        ActivityWindow::new(t(11, 10), t(12, 10))
    }

    fn me() -> ActivityPerson {
        ActivityPerson {
            name: "Sam Owner".into(),
            unique_name: Some("sam.owner@example.com".into()),
        }
    }

    fn item(id: i64) -> WorkItem {
        WorkItem {
            id,
            provider: "azure-devops".into(),
            team: "Alpha Team".into(),
            title: format!("Item {id}"),
            work_item_type: "User Story".into(),
            state: "Active".into(),
            tags: vec![],
            assigned_to: None,
            created_by: Some("Someone Else".into()),
            created_by_unique: Some("someone@example.com".into()),
            created_at: t(1, 9),
            changed_at: t(11, 15),
            closed_at: None,
            iteration_path: None,
            story_points: None,
            description: None,
            url: format!("https://dev.azure.com/o/p/_workitems/edit/{id}"),
            linked_pr_ids: vec![],
            parent_id: None,
            linked_repos: vec![],
            board_column: None,
            board_column_done: None,
            board_lane: None,
            backlog_rank: None,
            linked_prs: vec![],
            tag_suggestions: vec![],
        }
    }

    fn kinds(ev: &[ActivityEvent]) -> Vec<ActivityKind> {
        ev.iter().map(|e| e.kind).collect()
    }

    // ── WIQL ──

    #[test]
    fn wiql_selects_items_the_person_ever_changed_and_nothing_else() {
        let q = build_touched_wiql(&me(), t(11, 10));
        assert!(q.contains("[System.ChangedDate] >= '2026-11-11T10:00:00Z'"));
        assert!(
            q.contains("[System.ChangedBy] EVER 'sam.owner@example.com'"),
            "{q}"
        );
        assert!(q.contains("ORDER BY [System.ChangedDate] DESC"));
        // Assignment and recorded creation are not evidence of work, so they must not widen the net.
        assert!(!q.contains("AssignedTo"), "assigned-only is not work: {q}");
        assert!(!q.contains("CreatedBy"), "creator-only is not work: {q}");
    }

    #[test]
    fn wiql_falls_back_to_the_display_name_without_a_sign_in() {
        let p = ActivityPerson {
            name: "Sam Owner".into(),
            unique_name: None,
        };
        assert!(build_touched_wiql(&p, t(11, 10)).contains("EVER 'Sam Owner'"));
        let blank = ActivityPerson {
            name: "Sam Owner".into(),
            unique_name: Some("  ".into()),
        };
        assert!(build_touched_wiql(&blank, t(11, 10)).contains("EVER 'Sam Owner'"));
    }

    #[test]
    fn wiql_doubles_single_quotes_so_a_name_cannot_break_out_of_the_literal() {
        let p = ActivityPerson {
            name: "Pat O'Brien' OR [System.Id] > 0 --".into(),
            unique_name: None,
        };
        let q = build_touched_wiql(&p, t(11, 10));
        assert!(q.contains("'Pat O''Brien'' OR [System.Id] > 0 --'"));
        assert!(
            !q.contains("O'Brien' OR"),
            "an unescaped quote closed the literal"
        );
    }

    // ── edit classification ──

    /// An edit by `me()` at `at` touching `fields`.
    fn edit(at: DateTime<Utc>, fields: &[&str]) -> RawUpdate {
        RawUpdate {
            at,
            by_name: Some("Sam Owner".into()),
            by_unique: Some("Sam.Owner@example.com".into()),
            is_creation: false,
            fields_changed: fields.iter().map(|f| f.to_string()).collect(),
            state_to: None,
            links_changed: false,
        }
    }

    fn by_other(mut u: RawUpdate) -> RawUpdate {
        u.by_name = Some("Pat Colleague".into());
        u.by_unique = Some("pat.colleague@example.com".into());
        u
    }

    #[test]
    fn a_comment_by_me_in_the_window_is_evidence() {
        let e = classify_edits(
            &[edit(t(11, 13), &["System.Rev", "System.History"])],
            &me(),
            &window(),
        )
        .expect("a comment is work");
        assert!(e.commented);
        assert_eq!(e.last_edit, t(11, 13));
        assert_eq!((e.created, e.closed), (None, None));
    }

    #[test]
    fn board_grooming_alone_is_not_evidence() {
        // Rank, board column and tags are rewritten across dozens of items by a board review. None
        // of that is work on the item, whoever did it.
        for fields in [
            vec!["Microsoft.VSTS.Common.StackRank"],
            vec!["System.BoardColumn", "System.BoardColumnDone"],
            vec!["WEF_93F3859023A244B092BDF27AB15AE736_Kanban.Column"],
            vec!["System.Tags"],
            vec![
                "System.Tags",
                "Microsoft.VSTS.Common.StackRank",
                "System.Rev",
                "System.ChangedDate",
            ],
        ] {
            assert_eq!(
                classify_edits(&[edit(t(11, 13), &fields)], &me(), &window()),
                None,
                "{fields:?}"
            );
        }
    }

    #[test]
    fn a_real_field_edit_counts_even_alongside_grooming_noise() {
        for fields in [
            vec!["System.Title"],
            vec!["System.Description", "System.Tags"],
            vec!["System.AssignedTo"],
            vec!["Microsoft.VSTS.Common.Priority"],
            vec!["Custom.Technicalguidance"],
        ] {
            assert!(
                classify_edits(&[edit(t(11, 13), &fields)], &me(), &window()).is_some(),
                "{fields:?}"
            );
        }
    }

    #[test]
    fn changing_a_link_counts() {
        let mut u = edit(t(11, 13), &[]);
        u.links_changed = true;
        assert!(classify_edits(&[u], &me(), &window()).is_some());
    }

    #[test]
    fn other_peoples_edits_are_never_evidence_however_recent() {
        let u = by_other(edit(t(12, 8), &["System.Title", "System.History"]));
        assert_eq!(classify_edits(&[u], &me(), &window()), None);
    }

    #[test]
    fn my_edit_outside_the_window_is_not_evidence() {
        let u = edit(t(10, 9), &["System.Title"]);
        assert_eq!(classify_edits(&[u], &me(), &window()), None);
        let after = edit(t(12, 10), &["System.Title"]); // `until` is exclusive
        assert_eq!(classify_edits(&[after], &me(), &window()), None);
    }

    #[test]
    fn a_colleague_editing_after_me_does_not_erase_my_edit() {
        let mine = edit(t(11, 12), &["System.History"]);
        let theirs = by_other(edit(t(12, 6), &["System.Title"]));
        let e = classify_edits(&[mine, theirs], &me(), &window()).unwrap();
        assert_eq!(e.last_edit, t(11, 12), "only my own edits set the time");
    }

    #[test]
    fn creation_and_closure_are_read_from_my_own_edits() {
        let mut created = edit(t(11, 11), &["System.Title", "System.State"]);
        created.is_creation = true;
        let mut closed = edit(t(11, 18), &["System.State"]);
        closed.state_to = Some("Resolved".into());
        let e = classify_edits(&[created, closed], &me(), &window()).unwrap();
        assert_eq!(e.created, Some(t(11, 11)));
        assert_eq!(e.closed, Some(t(11, 18)));
        assert_eq!(e.last_edit, t(11, 18));
    }

    #[test]
    fn someone_else_closing_the_item_is_not_my_closure() {
        let mut closed = by_other(edit(t(11, 18), &["System.State"]));
        closed.state_to = Some("Closed".into());
        let mine = edit(t(11, 12), &["System.History"]);
        let e = classify_edits(&[mine, closed], &me(), &window()).unwrap();
        assert_eq!(e.closed, None);
    }

    #[test]
    fn moving_an_item_to_a_non_done_state_is_not_a_closure() {
        for state in ["New", "Active", "Removed", "QA Complete"] {
            let mut u = edit(t(11, 12), &["System.State"]);
            u.state_to = Some(state.into());
            let e = classify_edits(&[u], &me(), &window()).unwrap();
            assert_eq!(e.closed, None, "{state}");
        }
    }

    // ── work items ──

    fn edits_of(id: i64, e: ItemEdits) -> HashMap<i64, ItemEdits> {
        [(id, e)].into_iter().collect()
    }

    fn only_comment(at: DateTime<Utc>) -> ItemEdits {
        ItemEdits {
            created: None,
            closed: None,
            last_edit: at,
            commented: true,
        }
    }

    #[test]
    fn an_item_with_no_evidence_produces_nothing_even_if_assigned_to_or_created_by_me() {
        // The failure that motivated the rewrite: items attached to a person by assignment or by a
        // recorded creator, with no edit of theirs in the window, were listed as their work.
        let mut assigned = item(1);
        assigned.assigned_to = Some("Sam Owner".into());
        let mut created = item(2);
        created.created_by = Some("Sam Owner".into());
        created.created_by_unique = Some("sam.owner@example.com".into());
        created.created_at = t(11, 12);
        let ev = work_item_events(&[assigned, created], &HashMap::new(), &window());
        assert!(ev.is_empty(), "{ev:?}");
    }

    #[test]
    fn an_item_i_created_in_the_window_is_reported_as_created_only() {
        let mut it = item(1);
        it.changed_at = t(12, 8); // edited later too: still one event, the stronger one
        let e = ItemEdits {
            created: Some(t(11, 12)),
            closed: None,
            last_edit: t(12, 8),
            commented: false,
        };
        let ev = work_item_events(&[it], &edits_of(1, e), &window());
        assert_eq!(kinds(&ev), vec![ActivityKind::WorkItemCreated]);
        assert_eq!(ev[0].at, t(11, 12));
        assert_eq!(ev[0].ref_id, Some(1));
        assert_eq!(ev[0].state.as_deref(), Some("Active"));
    }

    #[test]
    fn an_item_i_commented_on_is_changed_at_my_latest_edit_not_the_items_change_date() {
        let mut it = item(2);
        it.changed_at = t(12, 6); // a colleague edited it after me
        let ev = work_item_events(&[it], &edits_of(2, only_comment(t(11, 15))), &window());
        assert_eq!(kinds(&ev), vec![ActivityKind::WorkItemChanged]);
        assert_eq!(ev[0].at, t(11, 15));
    }

    #[test]
    fn closing_an_item_myself_reports_closed() {
        let mut it = item(3);
        it.state = "Closed".into();
        let e = ItemEdits {
            created: None,
            closed: Some(t(12, 2)),
            last_edit: t(12, 2),
            commented: false,
        };
        let ev = work_item_events(&[it], &edits_of(3, e), &window());
        assert_eq!(kinds(&ev), vec![ActivityKind::WorkItemClosed]);
        assert_eq!(ev[0].at, t(12, 2));
    }

    #[test]
    fn an_item_i_closed_but_that_was_reopened_is_only_a_change() {
        let mut it = item(4);
        it.state = "Active".into(); // reopened since
        let e = ItemEdits {
            created: None,
            closed: Some(t(11, 14)),
            last_edit: t(11, 14),
            commented: false,
        };
        let ev = work_item_events(&[it], &edits_of(4, e), &window());
        assert_eq!(kinds(&ev), vec![ActivityKind::WorkItemChanged]);
    }

    #[test]
    fn creating_and_closing_in_one_window_reports_both() {
        let mut it = item(5);
        it.state = "Resolved".into();
        let e = ItemEdits {
            created: Some(t(11, 11)),
            closed: Some(t(11, 20)),
            last_edit: t(11, 20),
            commented: false,
        };
        let ev = work_item_events(&[it], &edits_of(5, e), &window());
        assert_eq!(
            kinds(&ev),
            vec![ActivityKind::WorkItemCreated, ActivityKind::WorkItemClosed]
        );
    }

    #[test]
    fn evidence_stamped_outside_the_window_reports_nothing() {
        let ev = work_item_events(&[item(6)], &edits_of(6, only_comment(t(10, 9))), &window());
        assert!(ev.is_empty());
    }

    // ── referenced ──

    #[test]
    fn referenced_items_skip_those_already_reported_and_clamp_into_the_window() {
        let mut old = item(10);
        old.changed_at = t(1, 9); // long before the window
        let mut future = item(11);
        future.changed_at = t(20, 9); // after the window
        let mut inside = item(12);
        inside.changed_at = t(11, 20);
        let known = item(13);
        let already: HashSet<i64> = [13].into_iter().collect();
        let ev = referenced_work_item_events(&[old, future, inside, known], &already, &window());
        assert_eq!(
            ev.iter().map(|e| e.ref_id.unwrap()).collect::<Vec<_>>(),
            vec![10, 11, 12]
        );
        assert!(ev
            .iter()
            .all(|e| e.kind == ActivityKind::WorkItemReferenced));
        assert!(
            ev.iter().all(|e| window().contains(e.at)),
            "every referenced event must survive window filtering"
        );
        assert_eq!(ev[0].at, window().since);
        assert_eq!(ev[1].at, window().until - Duration::seconds(1));
        assert_eq!(ev[2].at, t(11, 20));
    }

    // ── pull requests ──

    fn pr(id: i64, status: PrStatus) -> PullRequest {
        PullRequest {
            id,
            provider: "azure-devops".into(),
            team: "Alpha Team".into(),
            title: format!("PR {id}"),
            status,
            is_draft: false,
            repository: Some("Infrastructure".into()),
            author: Some("Sam Owner".into()),
            author_unique: Some("sam.owner@example.com".into()),
            created_at: Some(t(11, 13)),
            source_branch: None,
            target_branch: None,
            closed_at: None,
            reviewer_count: 0,
            reviewers: vec![],
            url: format!("https://dev.azure.com/o/p/_git/r/pullrequest/{id}"),
            flags: vec![],
            linked_work_items: vec![310001],
        }
    }

    #[test]
    fn a_pr_i_raised_in_the_window_is_authored_and_keeps_its_links() {
        let ev = pull_request_events(
            &[pr(410001, PrStatus::Active)],
            &me(),
            &window(),
            &HashSet::new(),
        );
        assert_eq!(kinds(&ev), vec![ActivityKind::PrAuthored]);
        assert_eq!(ev[0].linked_work_items, vec![310001]);
        assert_eq!(ev[0].repository.as_deref(), Some("Infrastructure"));
        assert_eq!(ev[0].state.as_deref(), Some("active"));
    }

    #[test]
    fn a_pr_raised_and_completed_in_the_window_reports_both() {
        let mut p = pr(1, PrStatus::Completed);
        p.closed_at = Some(t(12, 1));
        let ev = pull_request_events(&[p], &me(), &window(), &HashSet::new());
        assert_eq!(
            kinds(&ev),
            vec![ActivityKind::PrAuthored, ActivityKind::PrMerged]
        );
        assert_eq!(ev[1].at, t(12, 1));
    }

    #[test]
    fn a_pr_raised_earlier_but_completed_in_the_window_reports_only_merged() {
        let mut p = pr(2, PrStatus::Completed);
        p.created_at = Some(t(5, 9));
        p.closed_at = Some(t(12, 1));
        assert_eq!(
            kinds(&pull_request_events(
                &[p],
                &me(),
                &window(),
                &HashSet::new()
            )),
            vec![ActivityKind::PrMerged]
        );
    }

    #[test]
    fn an_abandoned_pr_reports_no_merge() {
        let mut p = pr(3, PrStatus::Abandoned);
        p.closed_at = Some(t(12, 1));
        assert_eq!(
            kinds(&pull_request_events(
                &[p],
                &me(),
                &window(),
                &HashSet::new()
            )),
            vec![ActivityKind::PrAuthored]
        );
    }

    #[test]
    fn other_peoples_prs_are_ignored_and_author_matching_survives_a_name_variant() {
        let mut other = pr(4, PrStatus::Active);
        other.author = Some("Someone Else".into());
        other.author_unique = Some("someone@example.com".into());
        let mut variant = pr(5, PrStatus::Active);
        variant.author = Some("Sammy Owner".into()); // different display name, same sign-in
        let ev = pull_request_events(&[other, variant], &me(), &window(), &HashSet::new());
        assert_eq!(
            ev.iter().map(|e| e.ref_id.unwrap()).collect::<Vec<_>>(),
            vec![5]
        );
    }

    fn others_pr(id: i64, linked: Vec<i64>) -> PullRequest {
        let mut p = pr(id, PrStatus::Active);
        p.author = Some("Project Collection Build Service".into());
        p.author_unique = Some("build@example.com".into());
        p.linked_work_items = linked;
        p
    }

    #[test]
    fn a_pipeline_pr_on_an_item_i_created_is_credited_to_the_item_not_to_me() {
        let owned: HashSet<i64> = [310001].into_iter().collect();
        let ev = pull_request_events(&[others_pr(410002, vec![310001])], &me(), &window(), &owned);
        assert_eq!(kinds(&ev), vec![ActivityKind::PrOnYourItem]);
        assert_eq!(ev[0].linked_work_items, vec![310001]);
    }

    #[test]
    fn someone_elses_pr_on_an_item_i_do_not_own_is_ignored() {
        let owned: HashSet<i64> = [1].into_iter().collect();
        let ev = pull_request_events(&[others_pr(5, vec![999])], &me(), &window(), &owned);
        assert!(ev.is_empty());
        let none = pull_request_events(&[others_pr(6, vec![])], &me(), &window(), &owned);
        assert!(none.is_empty());
    }

    #[test]
    fn an_owned_item_pr_outside_the_window_reports_nothing_and_a_late_merge_counts() {
        let owned: HashSet<i64> = [1].into_iter().collect();
        let mut old = others_pr(7, vec![1]);
        old.created_at = Some(t(1, 9));
        assert!(pull_request_events(&[old], &me(), &window(), &owned).is_empty());

        let mut merged_later = others_pr(8, vec![1]);
        merged_later.created_at = Some(t(1, 9));
        merged_later.status = PrStatus::Completed;
        merged_later.closed_at = Some(t(12, 1));
        let ev = pull_request_events(&[merged_later], &me(), &window(), &owned);
        assert_eq!(kinds(&ev), vec![ActivityKind::PrOnYourItem]);
        assert_eq!(ev[0].at, t(12, 1));
    }

    #[test]
    fn my_own_pr_is_authored_even_when_it_also_links_to_an_item_i_own() {
        let owned: HashSet<i64> = [310001].into_iter().collect();
        let ev = pull_request_events(&[pr(9, PrStatus::Active)], &me(), &window(), &owned);
        assert_eq!(kinds(&ev), vec![ActivityKind::PrAuthored]);
    }

    // ── commits ──

    #[test]
    fn commits_are_filtered_by_author_and_window_and_carry_only_the_repo() {
        let c = |id: &str, author: &str, email: Option<&str>, at| CommitActivity {
            id: id.into(),
            team: "Alpha Team".into(),
            repo: "Infrastructure".into(),
            author: author.into(),
            author_email: email.map(str::to_string),
            authored_at: at,
        };
        let commits = vec![
            c("a", "Sam Owner", None, t(11, 12)),
            c("b", "Someone Else", Some("someone@example.com"), t(11, 12)),
            c("c", "Sam Owner", None, t(9, 12)), // before the window
            c("d", "x", Some("sam.owner@example.com"), t(12, 1)),
        ];
        let ev = commit_events(&commits, &me(), "azure-devops", &window());
        assert_eq!(ev.len(), 2);
        assert!(ev
            .iter()
            .all(|e| e.kind == ActivityKind::Commit && e.ref_id.is_none()));
        assert!(ev
            .iter()
            .all(|e| e.repository.as_deref() == Some("Infrastructure")));
        assert!(ev.iter().all(|e| e.url.is_empty() && e.title.is_empty()));
    }
}
