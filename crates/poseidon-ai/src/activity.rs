//! "Summarize activity": group a person's merged activity events, build the prompt that
//! asks a model to draft a progress update from them, and check the draft afterwards.
//!
//! Everything here is pure (no IO) so it can be tested against concrete inputs. The
//! server gathers events from the provider and from Claude Code history; this module turns
//! them into a prompt and guards the output. See `docs/design/activity-summary.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use poseidon_core::{ActivityEvent, ActivityKind, ActivityWindow};

/// Most work items listed in one prompt. More than this and the draft stops being a
/// summary; the overflow is counted so the model can say so.
pub const MAX_ACTIVITY_ITEMS: usize = 60;

/// Most PRs listed under one work item. A story can carry a dozen-plus automated PRs
/// (the nightly cache nudges), which should read as "story X, 15 PRs", not 15 lines.
pub const MAX_PRS_PER_ITEM: usize = 8;

/// Most per-session digests included.
pub const MAX_ACTIVITY_DIGESTS: usize = 40;

/// Cap on one digest's text, so a rambling session cannot dominate the prompt.
pub const MAX_DIGEST_CHARS: usize = 2_000;

/// A pull request shown beneath the work item it is linked to.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityPr {
    pub id: i64,
    pub title: String,
    pub repository: Option<String>,
    pub url: String,
    /// What the person did to it (authored, merged, reviewed), sorted, deduplicated.
    pub kinds: Vec<ActivityKind>,
}

/// One work item with everything the person did to it in the window.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityItem {
    pub id: i64,
    pub title: String,
    pub work_item_type: String,
    pub state: Option<String>,
    pub url: String,
    pub team: String,
    pub kinds: Vec<ActivityKind>,
    /// Latest event time for this item.
    pub at: DateTime<Utc>,
    /// PRs linked to this item, newest first, capped at [`MAX_PRS_PER_ITEM`].
    pub prs: Vec<ActivityPr>,
    /// PRs beyond the cap, so the prompt can say "and N more".
    pub extra_prs: usize,
}

/// Events organised for the prompt: work items with their PRs attached, plus the counts of
/// what was deliberately left out.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupedActivity {
    /// Newest activity first, capped at [`MAX_ACTIVITY_ITEMS`].
    pub items: Vec<ActivityItem>,
    /// Work items beyond the cap.
    pub dropped_items: usize,
    /// PRs whose linked work items are not part of the activity, so they are not listed. A
    /// PR is only shown under an existing work item (the owner's rule); the count keeps the
    /// omission visible instead of silent.
    pub unlinked_pr_count: usize,
    /// Commit counts per repository, most active first. Commits carry no ticket, so they are
    /// summarised rather than listed.
    pub commits_by_repo: Vec<(String, usize)>,
}

impl GroupedActivity {
    /// Ids of every work item listed.
    pub fn work_item_ids(&self) -> HashSet<i64> {
        self.items.iter().map(|i| i.id).collect()
    }

    /// Ids of every PR listed.
    pub fn pr_ids(&self) -> HashSet<i64> {
        self.items
            .iter()
            .flat_map(|i| i.prs.iter().map(|p| p.id))
            .collect()
    }
}

/// Group raw events for the prompt.
///
/// - Work-item events collapse to one [`ActivityItem`] per id, keeping the latest title/state
///   and every kind of thing done to it.
/// - PR events attach under each work item they link to **that is itself present**. A PR with
///   no present linked item is counted in `unlinked_pr_count` and not listed.
/// - Commits become per-repository counts.
/// - Events outside `window` are ignored, so a provider that over-fetches cannot leak older
///   work into the update.
pub fn group_activity(events: &[ActivityEvent], window: &ActivityWindow) -> GroupedActivity {
    let mut items: BTreeMap<i64, ActivityItem> = BTreeMap::new();
    let mut commits: HashMap<String, usize> = HashMap::new();

    for e in events.iter().filter(|e| window.contains(e.at)) {
        if e.kind.is_work_item() {
            let Some(id) = e.ref_id else { continue };
            let item = items.entry(id).or_insert_with(|| ActivityItem {
                id,
                title: e.title.clone(),
                work_item_type: String::new(),
                state: None,
                url: e.url.clone(),
                team: e.team.clone(),
                kinds: Vec::new(),
                at: e.at,
                prs: Vec::new(),
                extra_prs: 0,
            });
            // The latest event wins for the descriptive fields.
            if e.at >= item.at {
                item.at = e.at;
                if !e.title.trim().is_empty() {
                    item.title = e.title.clone();
                }
                if e.state.is_some() {
                    item.state = e.state.clone();
                }
                if !e.url.is_empty() {
                    item.url = e.url.clone();
                }
            }
            if let Some(t) = e.work_item_type.as_deref().filter(|t| !t.trim().is_empty()) {
                item.work_item_type = t.to_string();
            }
            if !item.kinds.contains(&e.kind) {
                item.kinds.push(e.kind);
            }
        } else if e.kind == ActivityKind::Commit {
            let repo = e
                .repository
                .clone()
                .filter(|r| !r.trim().is_empty())
                .unwrap_or_else(|| "(unknown repo)".to_string());
            *commits.entry(repo).or_default() += 1;
        }
    }

    // PRs: one entry per PR id, merging the kinds, then attach to present items.
    let mut prs: BTreeMap<i64, (ActivityPr, Vec<i64>, DateTime<Utc>)> = BTreeMap::new();
    for e in events
        .iter()
        .filter(|e| window.contains(e.at) && e.kind.is_pull_request())
    {
        let Some(id) = e.ref_id else { continue };
        let entry = prs.entry(id).or_insert_with(|| {
            (
                ActivityPr {
                    id,
                    title: e.title.clone(),
                    repository: e.repository.clone(),
                    url: e.url.clone(),
                    kinds: Vec::new(),
                },
                Vec::new(),
                e.at,
            )
        });
        if !entry.0.kinds.contains(&e.kind) {
            entry.0.kinds.push(e.kind);
        }
        for w in &e.linked_work_items {
            if !entry.1.contains(w) {
                entry.1.push(*w);
            }
        }
        entry.2 = entry.2.max(e.at);
    }

    let mut unlinked = 0usize;
    // Newest PR first so the per-item cap keeps the most recent ones.
    let mut ordered: Vec<_> = prs.into_values().collect();
    ordered.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.id.cmp(&b.0.id)));
    for (mut pr, linked, _) in ordered {
        pr.kinds.sort();
        // A PR is listed under ONE work item, so it is never repeated across an update. When it
        // links to several present items, prefer one the person created (the story that spawned
        // it), then the one with the most recent activity, then the lowest id.
        let best = linked
            .iter()
            .filter_map(|w| items.get(w))
            .max_by(|a, b| {
                let created = |i: &ActivityItem| i.kinds.contains(&ActivityKind::WorkItemCreated);
                created(a)
                    .cmp(&created(b))
                    .then(a.at.cmp(&b.at))
                    .then(b.id.cmp(&a.id))
            })
            .map(|i| i.id);
        let placed = best.is_some();
        if let Some(id) = best {
            if let Some(item) = items.get_mut(&id) {
                if item.prs.len() < MAX_PRS_PER_ITEM {
                    item.prs.push(pr.clone());
                } else {
                    item.extra_prs += 1;
                }
            }
        }
        if !placed {
            unlinked += 1;
        }
    }

    let mut list: Vec<ActivityItem> = items.into_values().collect();
    for item in &mut list {
        item.kinds.sort();
        if item.work_item_type.is_empty() {
            item.work_item_type = "Item".into();
        }
    }
    list.sort_by(|a, b| b.at.cmp(&a.at).then(a.id.cmp(&b.id)));
    let dropped_items = list.len().saturating_sub(MAX_ACTIVITY_ITEMS);
    list.truncate(MAX_ACTIVITY_ITEMS);

    let mut commits_by_repo: Vec<(String, usize)> = commits.into_iter().collect();
    commits_by_repo.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    GroupedActivity {
        items: list,
        dropped_items,
        unlinked_pr_count: unlinked,
        commits_by_repo,
    }
}

/// A condensed account of one Claude Code session, produced upstream (already redacted).
/// It is evidence of what the person worked on, especially escalations that never surface in
/// the tracker under their name.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionDigest {
    pub title: String,
    pub summary: String,
    /// Work-item ids the session mentioned.
    pub referenced_work_items: Vec<i64>,
}

/// Everything the model needs to draft one update.
#[derive(Debug, Clone)]
pub struct ActivityUpdateContext {
    pub person: String,
    pub window: ActivityWindow,
    pub activity: GroupedActivity,
    pub digests: Vec<SessionDigest>,
    /// The owner's house style: format template and standing rules. May be empty, in which
    /// case the built-in layout is used.
    pub style: String,
    /// The team background / glossary (`RuleSet.team_background`). May be empty.
    pub background: String,
    /// Free-text steer from the user for this one draft. May be empty.
    pub guidance: String,
    /// Notes about source limits (a source unavailable, a page truncated). Echoed to the model
    /// so it can mention them when the owner's format asks for it.
    pub source_notes: Vec<String>,
}

/// System prompt. Grounding comes first: the draft is only ever as good as what it may cite.
pub const ACTIVITY_UPDATE_SYSTEM_PROMPT: &str = "You draft a progress update on behalf of one person, from a record of what they did. Write it as that person, in the first person, and never refer to them by name. Use ONLY the work items, pull requests and session notes you are given. Never invent ticket or pull-request numbers, links, metrics, dates, names or outcomes. When you cite a work item or pull request, copy its URL exactly as supplied. Follow the FORMAT AND RULES you are given for the layout, the headings and any closing sections; do not add sections they do not ask for. List each work item and each pull request at most once in the whole update, under the area it fits best. A pull request is shown beneath the work item it is listed under; keep it there. When many items only changed state together (a release, a bulk closure), do not list them one by one: give the count and the one or two that matter. Keep the whole update short and selective: the few things that matter most, not everything that happened. Session notes are the person's private working notes. Use them for the reason and the status of work, and for escalations the tracker does not show, but never quote what anyone said. You may name a colleague only when they are the context of the work (who asked, who is waiting), never otherwise. Do not cite a ticket that only appears in a note unless it is also in the work-item list. Be terse and plain: short fragments or single sentences, no marketing language, no emojis, no markdown headings. Only report what this person themselves did. Every work item you are given carries a label: \"created\", \"changed\" and \"closed\" mean the person did that in the window and can be described as their work; \"context for your pull request\" means only that a pull request they authored links to it, so describe the pull request and mention the item as its context, never as something they worked on. Never add a ticket or pull request that is not in the list, and do not describe tickets you were not given as the person's work just because a session note mentions them. Work that appears only in the session notes is still the person's work and belongs in the update: an investigation, a support question, advice given, a review of someone's pull request or design, a discussion about an approach. Report it from the notes in its own bullet (or one grouped bullet for several small ones), with the verb the notes support (investigated, reviewed, advised, answered, decided), and with no link unless a listed work item or pull request covers it. Never leave a day's investigations and reviews out just because the tracker has no record of them. Group related items under ONE headline that names the shared cause or outcome (for example several tickets about the same recurring failure, or several pull requests for one change) instead of one bullet per ticket; list only the one to three links that matter under it. Do not repeat the same item across headlines. Describe what the person did with the verb the evidence supports. The tracker shows who created or edited an item, not who asked for the work or why: use the session notes to say when the person was answering a question, helping someone, investigating or auditing. When only a tracker event exists, use a neutral verb (worked on, updated) and use \"raised\", \"opened\" or \"closed\" only for a created or closed label. Say when work was best effort or unfinished rather than implying it is done. Output ONLY the update.";

/// The layout used when the owner has not stored a style of their own.
pub const DEFAULT_ACTIVITY_STYLE: &str = "A short bulleted standup update, in exactly this \
shape:\n\nProgress:\n\n- <Area>: <headline: what happened or why it matters>\n  - <Type> <id> \
<title> <url>\n  - Pull request <id>: <title> <url>\n\nRules:\n- No more than 6 top-level \
bullets, most important first: escalations, outages and customer support, then delivered work, \
then planning. Merge everything in the same area into ONE bullet; never repeat an area name.\n\
- Each headline is one or two short sentences (under 40 words). Name the cause or the outcome, \
not the activity, and for the lead item and anything delivered say HOW it works or what changed \
in one clause. Name the area specifically (for example PlatformDeployment/DeploymentConfigurations \
rather than Platform deployment). Say when something is blocked or waiting on someone, or was a duplicate or a \
repeat of the same root cause.\n- Group related tickets and pull requests (the same recurring \
failure, the same change) under one headline instead of a bullet each.\n- Include investigations, \
reviews, advice and support that only the session notes show, even with no tracker item: one \
bullet each if significant, otherwise grouped into one support bullet. They carry no link \
unless a listed item covers them.\n- Under each headline \
list at most two links: the main work item, and a pull request only if it is still open or \
needs action. Skip merged pull requests the headline already implies.\n- Never list everything \
touched; summarise the rest in the headline as a count.\n- Every work item and pull request you \
do name is a full URL.\n- Never mention what was left out or could not be checked.\n- End with a \
\"Next/Today:\" line, followed by bullets only for work the session notes say is still pending \
or next (at most three). If none is stated, write \"Next/Today:\" with nothing under it so the \
person can fill it in.\n- No other closing sections.";

fn fmt_time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn fmt_kinds(kinds: &[ActivityKind]) -> String {
    kinds
        .iter()
        .map(|k| k.label())
        .collect::<Vec<_>>()
        .join(", ")
}

fn truncate_chars(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

/// Build the user prompt for one update draft. Pure and deterministic.
pub fn build_activity_prompt(ctx: &ActivityUpdateContext) -> String {
    let mut p = String::new();
    if !ctx.background.trim().is_empty() {
        p.push_str("TEAM BACKGROUND:\n");
        p.push_str(ctx.background.trim());
        p.push_str("\n\n");
    }
    p.push_str("FORMAT AND RULES:\n");
    let style = ctx.style.trim();
    p.push_str(if style.is_empty() {
        DEFAULT_ACTIVITY_STYLE
    } else {
        style
    });
    p.push_str("\n\n");
    if !ctx.guidance.trim().is_empty() {
        p.push_str("GUIDANCE FOR THIS DRAFT:\n");
        p.push_str(ctx.guidance.trim());
        p.push_str("\n\n");
    }
    p.push_str(&format!(
        "PERSON: {}\nWINDOW: {} to {}\n\n",
        ctx.person.trim(),
        fmt_time(ctx.window.since),
        fmt_time(ctx.window.until),
    ));

    let a = &ctx.activity;
    p.push_str(&format!("WORK ITEMS ({} listed):\n", a.items.len()));
    if a.items.is_empty() {
        p.push_str("(none)\n");
    }
    for it in &a.items {
        let state = it
            .state
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!(", state {s}"))
            .unwrap_or_default();
        p.push_str(&format!(
            "- {} {} \"{}\" ({}{}) {}\n",
            it.work_item_type.trim(),
            it.id,
            it.title.trim(),
            fmt_kinds(&it.kinds),
            state,
            it.url
        ));
        for pr in &it.prs {
            let repo = pr
                .repository
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .map(|r| format!(" in {r}"))
                .unwrap_or_default();
            p.push_str(&format!(
                "    - Pull request {} \"{}\"{} ({}) {}\n",
                pr.id,
                pr.title.trim(),
                repo,
                fmt_kinds(&pr.kinds),
                pr.url
            ));
        }
        if it.extra_prs > 0 {
            p.push_str(&format!(
                "    - …and {} more pull request{} on this item\n",
                it.extra_prs,
                if it.extra_prs == 1 { "" } else { "s" }
            ));
        }
    }
    if a.dropped_items > 0 {
        p.push_str(&format!(
            "- …and {} more work item{} not listed\n",
            a.dropped_items,
            if a.dropped_items == 1 { "" } else { "s" }
        ));
    }
    if a.unlinked_pr_count > 0 {
        p.push_str(&format!(
            "\n{} pull request{} not linked to a listed work item were left out; mention the \
             count only, do not describe them.\n",
            a.unlinked_pr_count,
            if a.unlinked_pr_count == 1 { "" } else { "s" }
        ));
    }
    if !a.commits_by_repo.is_empty() {
        let list = a
            .commits_by_repo
            .iter()
            .take(10)
            .map(|(r, n)| format!("{r} ({n})"))
            .collect::<Vec<_>>()
            .join(", ");
        p.push_str(&format!("\nCOMMITS BY REPOSITORY: {list}\n"));
    }

    p.push_str("\nSESSION NOTES (what the person worked on in Claude Code):\n");
    if ctx.digests.is_empty() {
        p.push_str("(none)\n");
    }
    for d in ctx.digests.iter().take(MAX_ACTIVITY_DIGESTS) {
        let refs = if d.referenced_work_items.is_empty() {
            String::new()
        } else {
            let ids: Vec<String> = d
                .referenced_work_items
                .iter()
                .map(|i| i.to_string())
                .collect();
            format!(" [mentions work items {}]", ids.join(", "))
        };
        p.push_str(&format!(
            "- {}{}: {}\n",
            d.title.trim(),
            refs,
            truncate_chars(&d.summary, MAX_DIGEST_CHARS)
        ));
    }
    if ctx.digests.len() > MAX_ACTIVITY_DIGESTS {
        p.push_str(&format!(
            "- …and {} more session{} not listed\n",
            ctx.digests.len() - MAX_ACTIVITY_DIGESTS,
            if ctx.digests.len() - MAX_ACTIVITY_DIGESTS == 1 {
                ""
            } else {
                "s"
            }
        ));
    }

    if !ctx.source_notes.is_empty() {
        p.push_str(
            "\nSOURCE LIMITS (what the record could not cover; mention them only if the FORMAT \
             AND RULES ask for a section on what could not be verified):\n",
        );
        for n in &ctx.source_notes {
            p.push_str(&format!("- {}\n", n.trim()));
        }
    }
    p.push_str("\nWrite the update.");
    p
}

/// Find every work-item id and pull-request id the draft cites by URL, in order of
/// appearance. Recognises Azure DevOps style `.../_workitems/edit/<id>` and
/// `.../pullrequest/<id>` links, which is the form the house rules require.
fn cited_ids(draft: &str) -> (Vec<i64>, Vec<i64>) {
    fn scan(draft: &str, marker: &str) -> Vec<i64> {
        let mut out = Vec::new();
        let mut rest = draft;
        while let Some(pos) = rest.find(marker) {
            rest = &rest[pos + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(n) = digits.parse::<i64>() {
                out.push(n);
            }
        }
        out
    }
    (
        scan(draft, "/_workitems/edit/"),
        scan(draft, "/pullrequest/"),
    )
}

/// A citation in the draft that the supplied record does not support.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum UnsupportedCitation {
    WorkItem(i64),
    PullRequest(i64),
}

/// Check the draft against the record: every cited work item must be a listed work item, and
/// every cited pull request a listed pull request. Returns the unsupported ones, deduplicated
/// and sorted, so the caller can warn the user instead of trusting the model.
///
/// A work item that appears only in a session note is deliberately NOT supported: the model
/// was told not to cite it, and an unlisted ticket in a draft is exactly the hallucination
/// this guard exists to catch.
pub fn unsupported_citations(draft: &str, activity: &GroupedActivity) -> Vec<UnsupportedCitation> {
    let work_items = activity.work_item_ids();
    let prs = activity.pr_ids();
    let (cited_wi, cited_pr) = cited_ids(draft);
    let mut bad: BTreeSet<UnsupportedCitation> = BTreeSet::new();
    for id in cited_wi {
        if !work_items.contains(&id) {
            bad.insert(UnsupportedCitation::WorkItem(id));
        }
    }
    for id in cited_pr {
        if !prs.contains(&id) {
            bad.insert(UnsupportedCitation::PullRequest(id));
        }
    }
    bad.into_iter().collect()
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

    fn wi(id: i64, kind: ActivityKind, at: DateTime<Utc>, title: &str) -> ActivityEvent {
        ActivityEvent {
            at,
            kind,
            provider: "azure-devops".into(),
            team: "Alpha Team".into(),
            ref_id: Some(id),
            title: title.into(),
            work_item_type: Some("User Story".into()),
            repository: None,
            state: Some("Active".into()),
            url: format!("https://dev.azure.com/o/p/_workitems/edit/{id}"),
            linked_work_items: vec![],
        }
    }

    fn pr(id: i64, kind: ActivityKind, at: DateTime<Utc>, linked: Vec<i64>) -> ActivityEvent {
        ActivityEvent {
            at,
            kind,
            provider: "azure-devops".into(),
            team: "Alpha Team".into(),
            ref_id: Some(id),
            title: format!("PR {id}"),
            work_item_type: None,
            repository: Some("Infrastructure".into()),
            state: None,
            url: format!("https://dev.azure.com/o/p/_git/r/pullrequest/{id}"),
            linked_work_items: linked,
        }
    }

    fn commit(repo: &str, at: DateTime<Utc>) -> ActivityEvent {
        ActivityEvent {
            at,
            kind: ActivityKind::Commit,
            provider: "azure-devops".into(),
            team: "Alpha Team".into(),
            ref_id: None,
            title: String::new(),
            work_item_type: None,
            repository: Some(repo.into()),
            state: None,
            url: String::new(),
            linked_work_items: vec![],
        }
    }

    // ── grouping ──

    #[test]
    fn one_item_collapses_its_events_and_keeps_every_kind() {
        let g = group_activity(
            &[
                wi(1, ActivityKind::WorkItemCreated, t(11, 12), "Old title"),
                wi(1, ActivityKind::WorkItemChanged, t(12, 8), "New title"),
            ],
            &window(),
        );
        assert_eq!(g.items.len(), 1);
        let it = &g.items[0];
        assert_eq!(it.title, "New title", "the latest event wins");
        assert_eq!(
            it.kinds,
            vec![ActivityKind::WorkItemCreated, ActivityKind::WorkItemChanged]
        );
        assert_eq!(it.at, t(12, 8));
    }

    #[test]
    fn events_outside_the_window_are_ignored() {
        let g = group_activity(
            &[
                wi(1, ActivityKind::WorkItemChanged, t(10, 9), "before"),
                wi(2, ActivityKind::WorkItemChanged, t(12, 10), "at until"),
                wi(3, ActivityKind::WorkItemChanged, t(11, 11), "inside"),
            ],
            &window(),
        );
        let ids: Vec<i64> = g.items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![3]);
    }

    #[test]
    fn a_pr_is_attached_under_its_linked_item() {
        let g = group_activity(
            &[
                wi(
                    310001,
                    ActivityKind::WorkItemCreated,
                    t(11, 12),
                    "Nightly pipeline",
                ),
                pr(410001, ActivityKind::PrAuthored, t(11, 13), vec![310001]),
            ],
            &window(),
        );
        assert_eq!(g.items[0].prs.len(), 1);
        assert_eq!(g.items[0].prs[0].id, 410001);
        assert_eq!(g.unlinked_pr_count, 0);
    }

    #[test]
    fn a_pr_with_no_present_linked_item_is_counted_not_listed() {
        let g = group_activity(
            &[
                wi(1, ActivityKind::WorkItemChanged, t(11, 12), "Item"),
                pr(10, ActivityKind::PrAuthored, t(11, 13), vec![]),
                pr(11, ActivityKind::PrAuthored, t(11, 13), vec![999]),
            ],
            &window(),
        );
        assert!(g.items[0].prs.is_empty());
        assert_eq!(g.unlinked_pr_count, 2);
        assert!(g.pr_ids().is_empty());
    }

    #[test]
    fn a_pr_linked_to_two_present_items_is_listed_once_under_the_one_i_created() {
        let g = group_activity(
            &[
                wi(
                    1,
                    ActivityKind::WorkItemChanged,
                    t(11, 14),
                    "A, newer but not mine",
                ),
                wi(
                    2,
                    ActivityKind::WorkItemCreated,
                    t(11, 12),
                    "B, created by me",
                ),
                pr(10, ActivityKind::PrMerged, t(11, 13), vec![1, 2]),
            ],
            &window(),
        );
        let holders: Vec<i64> = g
            .items
            .iter()
            .filter(|i| !i.prs.is_empty())
            .map(|i| i.id)
            .collect();
        assert_eq!(holders, vec![2], "listed once, under the item I created");
        assert_eq!(g.unlinked_pr_count, 0);
        assert_eq!(g.pr_ids().len(), 1);
    }

    #[test]
    fn with_no_created_item_a_shared_pr_goes_to_the_most_recently_active_one() {
        let g = group_activity(
            &[
                wi(1, ActivityKind::WorkItemChanged, t(11, 12), "older"),
                wi(2, ActivityKind::WorkItemChanged, t(11, 15), "newer"),
                pr(10, ActivityKind::PrMerged, t(11, 13), vec![1, 2]),
            ],
            &window(),
        );
        let holders: Vec<i64> = g
            .items
            .iter()
            .filter(|i| !i.prs.is_empty())
            .map(|i| i.id)
            .collect();
        assert_eq!(holders, vec![2]);
    }

    #[test]
    fn the_same_pr_seen_as_authored_and_merged_merges_into_one_entry() {
        let g = group_activity(
            &[
                wi(1, ActivityKind::WorkItemChanged, t(11, 12), "A"),
                pr(10, ActivityKind::PrAuthored, t(11, 13), vec![1]),
                pr(10, ActivityKind::PrMerged, t(12, 1), vec![1]),
            ],
            &window(),
        );
        assert_eq!(g.items[0].prs.len(), 1);
        assert_eq!(
            g.items[0].prs[0].kinds,
            vec![ActivityKind::PrAuthored, ActivityKind::PrMerged]
        );
    }

    #[test]
    fn many_prs_on_one_item_are_capped_with_the_newest_kept_and_the_rest_counted() {
        let mut ev = vec![wi(1, ActivityKind::WorkItemCreated, t(11, 11), "Story")];
        for n in 0..15 {
            // PR n is raised n minutes... use hours within the window so later = newer.
            ev.push(pr(
                100 + n,
                ActivityKind::PrAuthored,
                t(11, 11) + chrono::Duration::minutes(n * 10),
                vec![1],
            ));
        }
        let g = group_activity(&ev, &window());
        let it = &g.items[0];
        assert_eq!(it.prs.len(), MAX_PRS_PER_ITEM);
        assert_eq!(it.extra_prs, 15 - MAX_PRS_PER_ITEM);
        assert_eq!(it.prs[0].id, 114, "newest PR first");
        assert_eq!(g.unlinked_pr_count, 0, "capped PRs are not unlinked");
    }

    #[test]
    fn commits_are_counted_per_repo_most_active_first() {
        let g = group_activity(
            &[
                commit("A", t(11, 12)),
                commit("B", t(11, 12)),
                commit("B", t(11, 13)),
                commit("B", t(11, 14)),
                commit("A", t(11, 15)),
                commit("C", t(11, 15)),
            ],
            &window(),
        );
        assert_eq!(
            g.commits_by_repo,
            vec![("B".into(), 3), ("A".into(), 2), ("C".into(), 1)]
        );
        assert!(g.items.is_empty());
    }

    #[test]
    fn items_are_newest_first_and_capped_with_the_overflow_counted() {
        let ev: Vec<ActivityEvent> = (0..(MAX_ACTIVITY_ITEMS as i64 + 5))
            .map(|i| {
                wi(
                    i + 1,
                    ActivityKind::WorkItemChanged,
                    t(11, 11) + chrono::Duration::minutes(i),
                    "x",
                )
            })
            .collect();
        let g = group_activity(&ev, &window());
        assert_eq!(g.items.len(), MAX_ACTIVITY_ITEMS);
        assert_eq!(g.dropped_items, 5);
        assert!(g.items[0].at >= g.items[1].at);
    }

    #[test]
    fn blank_type_falls_back_to_item() {
        let mut e = wi(1, ActivityKind::WorkItemChanged, t(11, 12), "x");
        e.work_item_type = None;
        let g = group_activity(&[e], &window());
        assert_eq!(g.items[0].work_item_type, "Item");
    }

    // ── prompt ──

    fn ctx(activity: GroupedActivity) -> ActivityUpdateContext {
        ActivityUpdateContext {
            person: "Sam Owner".into(),
            window: window(),
            activity,
            digests: vec![],
            style: String::new(),
            background: String::new(),
            guidance: String::new(),
            source_notes: vec![],
        }
    }

    fn sample_activity() -> GroupedActivity {
        group_activity(
            &[
                wi(
                    310001,
                    ActivityKind::WorkItemCreated,
                    t(11, 12),
                    "Nightly cache pipeline",
                ),
                pr(410001, ActivityKind::PrAuthored, t(11, 13), vec![310001]),
                pr(999, ActivityKind::PrAuthored, t(11, 13), vec![]),
                commit("Infrastructure", t(11, 14)),
            ],
            &window(),
        )
    }

    #[test]
    fn prompt_lists_items_with_urls_state_and_nested_prs() {
        let p = build_activity_prompt(&ctx(sample_activity()));
        assert!(p.contains("PERSON: Sam Owner"));
        assert!(p.contains("WINDOW: 2026-11-11 10:00 UTC to 2026-11-12 10:00 UTC"));
        assert!(p.contains(
            "- User Story 310001 \"Nightly cache pipeline\" (created, state Active) \
             https://dev.azure.com/o/p/_workitems/edit/310001"
        ));
        assert!(p.contains(
            "    - Pull request 410001 \"PR 410001\" in Infrastructure (authored) \
             https://dev.azure.com/o/p/_git/r/pullrequest/410001"
        ));
    }

    #[test]
    fn prompt_mentions_only_the_count_of_unlinked_prs() {
        let p = build_activity_prompt(&ctx(sample_activity()));
        assert!(p.contains("1 pull request not linked to a listed work item were left out"));
        assert!(
            !p.contains("pullrequest/999"),
            "unlinked PR must not be listed"
        );
    }

    #[test]
    fn prompt_summarises_commits_per_repo() {
        let p = build_activity_prompt(&ctx(sample_activity()));
        assert!(p.contains("COMMITS BY REPOSITORY: Infrastructure (1)"));
    }

    #[test]
    fn prompt_uses_the_default_style_when_the_owner_has_none_and_theirs_when_set() {
        let mut c = ctx(sample_activity());
        assert!(build_activity_prompt(&c).contains("Progress:"));
        c.style = "MY FORMAT".into();
        let p = build_activity_prompt(&c);
        assert!(p.contains("MY FORMAT"));
        assert!(!p.contains("Progress:\n\n<Area>"));
    }

    #[test]
    fn prompt_includes_background_guidance_and_source_notes_only_when_present() {
        let bare = build_activity_prompt(&ctx(sample_activity()));
        assert!(!bare.contains("TEAM BACKGROUND"));
        assert!(!bare.contains("GUIDANCE FOR THIS DRAFT"));
        assert!(!bare.contains("SOURCE LIMITS"));

        let mut c = ctx(sample_activity());
        c.background = "FE = Frontend Engineering".into();
        c.guidance = "keep it short".into();
        c.source_notes = vec!["Claude Code history unavailable".into()];
        let p = build_activity_prompt(&c);
        assert!(p.contains("TEAM BACKGROUND:\nFE = Frontend Engineering"));
        assert!(p.contains("GUIDANCE FOR THIS DRAFT:\nkeep it short"));
        assert!(p.contains("- Claude Code history unavailable"));
    }

    #[test]
    fn prompt_renders_session_notes_with_mentioned_ids_and_truncates_long_ones() {
        let mut c = ctx(sample_activity());
        c.digests = vec![SessionDigest {
            title: "SQL failover cleanup".into(),
            summary: "x".repeat(MAX_DIGEST_CHARS + 200),
            referenced_work_items: vec![330002, 330003],
        }];
        let p = build_activity_prompt(&c);
        assert!(p.contains("- SQL failover cleanup [mentions work items 330002, 330003]: "));
        assert!(p.contains('…'));
        assert!(!p.contains(&"x".repeat(MAX_DIGEST_CHARS + 1)));
    }

    #[test]
    fn prompt_says_when_there_is_nothing_to_list() {
        let p = build_activity_prompt(&ctx(GroupedActivity::default()));
        assert!(p.contains("WORK ITEMS (0 listed):\n(none)"));
        assert!(p.contains("SESSION NOTES (what the person worked on in Claude Code):\n(none)"));
    }

    #[test]
    fn prompt_reports_overflow_of_items_prs_and_sessions() {
        let mut a = sample_activity();
        a.dropped_items = 3;
        a.items[0].extra_prs = 7;
        let mut c = ctx(a);
        c.digests = (0..(MAX_ACTIVITY_DIGESTS + 2))
            .map(|i| SessionDigest {
                title: format!("S{i}"),
                summary: "s".into(),
                referenced_work_items: vec![],
            })
            .collect();
        let p = build_activity_prompt(&c);
        assert!(p.contains("…and 7 more pull requests on this item"));
        assert!(p.contains("…and 3 more work items not listed"));
        assert!(p.contains("…and 2 more sessions not listed"));
    }

    #[test]
    fn system_prompt_carries_the_grounding_rules() {
        for needle in [
            "ONLY the work items",
            "Never invent",
            "copy its URL exactly",
            "first person",
            "at most once",
            "only when they are the context",
            "verb the evidence supports",
            "appears only in the session notes",
            "FORMAT AND RULES",
            "themselves did",
            "context for your pull request",
            "ONE headline",
        ] {
            assert!(
                ACTIVITY_UPDATE_SYSTEM_PROMPT.contains(needle),
                "missing: {needle}"
            );
        }
    }

    // ── citation guard ──

    #[test]
    fn a_draft_citing_only_listed_items_and_prs_is_clean() {
        let a = sample_activity();
        let draft =
            "Cost: cache\nUser Story 310001 https://dev.azure.com/o/p/_workitems/edit/310001\n\
                     Pull request 410001: https://dev.azure.com/o/p/_git/r/pullrequest/410001";
        assert!(unsupported_citations(draft, &a).is_empty());
    }

    #[test]
    fn invented_ids_are_reported_once_and_sorted() {
        let a = sample_activity();
        let draft = "https://x/_workitems/edit/555 and again https://x/_workitems/edit/555 \
                     https://x/_workitems/edit/111 https://x/_git/r/pullrequest/777";
        assert_eq!(
            unsupported_citations(draft, &a),
            vec![
                UnsupportedCitation::WorkItem(111),
                UnsupportedCitation::WorkItem(555),
                UnsupportedCitation::PullRequest(777),
            ]
        );
    }

    #[test]
    fn an_unlinked_pr_that_was_left_out_is_not_a_supported_citation() {
        let a = sample_activity();
        let draft = "https://dev.azure.com/o/p/_git/r/pullrequest/999";
        assert_eq!(
            unsupported_citations(draft, &a),
            vec![UnsupportedCitation::PullRequest(999)]
        );
    }

    #[test]
    fn a_ticket_only_mentioned_in_a_session_note_is_not_a_supported_citation() {
        let a = sample_activity(); // lists 310001 only
        let draft = "https://dev.azure.com/o/p/_workitems/edit/320001";
        assert_eq!(
            unsupported_citations(draft, &a),
            vec![UnsupportedCitation::WorkItem(320001)]
        );
    }

    #[test]
    fn a_draft_with_no_links_has_nothing_to_flag() {
        assert!(unsupported_citations("Progress: nothing cited", &sample_activity()).is_empty());
    }
}
