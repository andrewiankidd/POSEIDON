//! "Summarize activity" on the [`Service`]: gather what a person did from the tracker (and,
//! later, from Claude Code history), then ask the owner's AI backend to draft a progress update.
//!
//! The pure parts - window anchoring, event grouping, the prompt, the citation check - live in
//! `poseidon-core` / `poseidon-ai` / `poseidon-providers`. This module only orchestrates: it reads
//! what the poll already stored (work items, pull requests, commits), asks each team's provider
//! for the one thing the store cannot answer (work items the person touched anywhere in the
//! project), maps everything to events, and hands the result to the model. Read-only against
//! the tracker; the only thing it writes is the owner's own "last update" marker, on request.
//!
//! See `docs/design/activity-summary.md`.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use poseidon_ai::{ActivityUpdateContext, SessionDigest, UnsupportedCitation};
use poseidon_core::{
    ActivityEvent, ActivityPerson, ActivityWindow, CommitActivity, ItemEdits, PullRequest, WorkItem,
};
use poseidon_providers::activity as map;
use serde::{Deserialize, Serialize};
use tracing::warn;

use super::{rules_for_team, Service};

/// Owner meta key holding when the user last marked a generated update as used. The next summary
/// starts from here, so "since my last standup update" needs no date typed in.
const LAST_UPDATE_KEY: &str = "activity_last_update_at";

/// Most session-referenced work item ids looked up in one summary.
const MAX_HISTORY_IDS: usize = 30;

/// Whether this owner may have their Claude Code history read, and from where.
///
/// Transcripts live in the operating-system user's home directory, so they belong to whoever is
/// running POSEIDON. That is only a single person on a standalone desktop / CLI run, which has the
/// `default` owner. On a hosted multi-tenant instance every other owner is a different human, and
/// reading the server account's transcripts for them would be a data leak - so it is refused.
pub(super) fn history_access(
    owner: &str,
    disabled: bool,
    root: Option<std::path::PathBuf>,
) -> Result<std::path::PathBuf, String> {
    if owner != poseidon_core::DEFAULT_OWNER {
        return Err(
            "Claude Code history is only read for the single local owner, not for a hosted tenant"
                .into(),
        );
    }
    if disabled {
        return Err("Claude Code history is switched off (POSEIDON_CLAUDE_HISTORY)".into());
    }
    root.ok_or_else(|| "no home directory was found to look for Claude Code history".into())
}

/// What to summarise, and for whom.
#[derive(Debug, Clone, Deserialize)]
pub struct ActivitySummaryRequest {
    pub person: ActivityPerson,
    /// Limit to one team. `None` covers every configured team.
    #[serde(default)]
    pub team: Option<String>,
    /// Explicit window start. When absent the window starts at the owner's last marked update, or
    /// 24 hours ago if there is none.
    #[serde(default)]
    pub since: Option<DateTime<Utc>>,
    /// Explicit window end. Defaults to now.
    #[serde(default)]
    pub until: Option<DateTime<Utc>>,
    /// The owner's format template and standing rules for this draft. Empty uses the built-in layout.
    #[serde(default)]
    pub style: Option<String>,
    /// One-off steer for this draft.
    #[serde(default)]
    pub guidance: String,
    /// Work item ids the person's sessions mention, e.g. ids found in their Claude Code history.
    /// A mention is not work: an id is listed only when the person also edited the item in the
    /// window or one of their own pull requests links to it. The rest are counted in the notes.
    #[serde(default)]
    pub referenced_work_item_ids: Vec<i64>,
    /// Condensed session notes (already redacted) to give the model as evidence.
    #[serde(default)]
    pub session_digests: Vec<SessionDigestInput>,
    /// Also read this machine's Claude Code session history for the window: session notes the model
    /// may use for the reason and status of work the tracker shows, plus the work item ids those
    /// sessions mention (see `referenced_work_item_ids` for how mentions are treated). Local
    /// single-tenant owner only; see [`history_access`].
    #[serde(default)]
    pub include_claude_history: bool,
    /// Return the exact prompt that was (or would be) sent. For debugging and review.
    #[serde(default)]
    pub include_prompt: bool,
    /// Build the prompt but do not call the model. Implies `include_prompt`. Lets a person review
    /// exactly what would leave the machine, and costs nothing.
    #[serde(default)]
    pub prompt_only: bool,
}

/// Wire form of a [`SessionDigest`].
#[derive(Debug, Clone, Deserialize)]
pub struct SessionDigestInput {
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub referenced_work_items: Vec<i64>,
}

/// Counts of what the draft is based on, so the UI can show its footprint at a glance.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ActivityCounts {
    pub work_items: usize,
    pub pull_requests: usize,
    /// PRs left out because no listed work item links to them.
    pub unlinked_pull_requests: usize,
    pub commits: usize,
    /// Work items beyond the prompt's cap.
    pub dropped_work_items: usize,
    /// Claude Code sessions in the window that contributed notes.
    pub claude_sessions: usize,
}

/// The result: a draft (when a model is available), the evidence it was built from, and every
/// reason the user should not trust it blindly.
#[derive(Debug, Clone, Serialize)]
pub struct ActivitySummary {
    pub person: ActivityPerson,
    pub window: ActivityWindow,
    /// The drafted update. `None` when no model is configured or the model failed; the evidence
    /// below is still returned so the user can write it themselves.
    pub draft: Option<String>,
    pub ai_available: bool,
    /// Every event the draft is grounded in, newest first.
    pub events: Vec<ActivityEvent>,
    pub counts: ActivityCounts,
    /// Citations in the draft that the evidence does not support (an invented or unlisted id).
    pub unsupported_citations: Vec<String>,
    /// Source limits and failures: a team whose provider failed, ids that could not be found.
    pub notes: Vec<String>,
    /// The prompt, when `include_prompt` was set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

/// The window to cover: explicit bounds win; otherwise start at the last marked update.
pub(super) fn resolve_window(
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    last_update: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> ActivityWindow {
    let until = until.unwrap_or(now);
    match since {
        Some(s) => ActivityWindow::new(s, until),
        None => ActivityWindow::since_last_update(last_update, until),
    }
}

/// PR id -> the work items linking to it, inverted from the work items' own relations. A pull
/// request does not carry its linked work items when fetched, so this is how they are filled.
pub(super) fn invert_pr_links<'a>(
    items: impl IntoIterator<Item = &'a WorkItem>,
) -> HashMap<i64, Vec<i64>> {
    let mut by_pr: HashMap<i64, Vec<i64>> = HashMap::new();
    for it in items {
        for pr in &it.linked_pr_ids {
            let linked = by_pr.entry(*pr).or_default();
            if !linked.contains(&it.id) {
                linked.push(it.id);
            }
        }
    }
    by_pr
}

/// Most linked pull requests looked up by id in one summary. A story can link dozens of automated
/// PRs; this bounds the extra requests (and says so when it truncates).
const MAX_PR_LOOKUPS: usize = 40;

/// How many by-id lookups run at once.
const PR_LOOKUP_PARALLELISM: usize = 8;

/// Ids of pull requests the person's touched work items link to that the poll has NOT stored
/// (they live in a project that is not a configured team, or fell outside the stored window),
/// capped at `cap`. Returns the ids to look up and how many were skipped by the cap.
pub(super) fn missing_linked_pr_ids(
    touched: &[WorkItem],
    stored_prs: &[PullRequest],
    cap: usize,
) -> (Vec<i64>, usize) {
    let stored: HashSet<i64> = stored_prs.iter().map(|p| p.id).collect();
    let mut want: Vec<i64> = Vec::new();
    for it in touched {
        for id in &it.linked_pr_ids {
            if !stored.contains(id) && !want.contains(id) {
                want.push(*id);
            }
        }
    }
    // Pull request ids only ever grow, so the highest are the newest: when the cap bites, keep the
    // recent ones (this week's work) and drop the old links a long-lived story accumulates.
    want.sort_unstable_by(|a, b| b.cmp(a));
    let skipped = want.len().saturating_sub(cap);
    want.truncate(cap);
    (want, skipped)
}

/// The style to send: the request's own when it has text, else the owner's saved one.
fn resolve_style(requested: Option<&str>, saved: &str) -> String {
    match requested.map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => saved.to_string(),
    }
}

fn describe(c: &UnsupportedCitation) -> String {
    match c {
        UnsupportedCitation::WorkItem(id) => format!("work item {id}"),
        UnsupportedCitation::PullRequest(id) => format!("pull request {id}"),
    }
}

impl Service {
    /// The owner's saved update style (empty = none saved, the built-in default applies).
    pub async fn activity_style(&self) -> anyhow::Result<String> {
        Ok(self.config.user_config(&self.owner).await?.activity_style)
    }

    /// Save the owner's update style. Trimmed and capped; returns what was stored. An empty
    /// string clears it.
    pub async fn update_activity_style(&self, style: &str) -> anyhow::Result<String> {
        self.config.set_activity_style(&self.owner, style).await
    }

    /// When the owner last marked an update as used, if ever.
    pub async fn activity_last_update(&self) -> Option<DateTime<Utc>> {
        let raw = self
            .store
            .get_meta(&self.owner, LAST_UPDATE_KEY)
            .await
            .ok()
            .flatten()?;
        DateTime::parse_from_rfc3339(&raw)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }

    /// Record that an update was posted now, so the next summary starts here. Explicit and
    /// user-initiated: generating a draft never moves the marker.
    pub async fn mark_activity_update_used(&self) -> anyhow::Result<DateTime<Utc>> {
        let now = Utc::now();
        self.store
            .set_meta(&self.owner, LAST_UPDATE_KEY, &now.to_rfc3339())
            .await?;
        Ok(now)
    }

    /// Gather a person's activity and draft a progress update from it. See the module docs.
    pub async fn activity_summary(
        &self,
        req: ActivitySummaryRequest,
    ) -> anyhow::Result<ActivitySummary> {
        let now = Utc::now();
        let last = self.activity_last_update().await;
        let window = resolve_window(req.since, req.until, last, now);
        let person = req.person.clone();
        let team = req.team.as_deref().filter(|t| !t.is_empty());
        let mut notes: Vec<String> = Vec::new();

        let cfg = self
            .config
            .user_config(&self.owner)
            .await
            .unwrap_or_default();
        let teams: Vec<_> = cfg
            .teams
            .iter()
            .filter(|t| team.is_none_or(|n| t.name == n))
            .cloned()
            .collect();
        if teams.is_empty() {
            notes.push(match team {
                Some(t) => format!("team \"{t}\" is not configured"),
                None => "no teams are configured".to_string(),
            });
        }

        // 1. Which work items the person demonstrably worked on, project-wide. The tracker first
        //    names CANDIDATES (items the person ever edited); each is then confirmed against the
        //    per-edit history, and only items with a substantive edit BY THE PERSON inside the
        //    window survive. Assignment, recorded creation, last-editor and board grooming are not
        //    evidence. One pair of calls per team; a team whose provider fails is noted and the
        //    rest carry on.
        let mut providers: Vec<(String, Box<dyn poseidon_providers::Provider>)> = Vec::new();
        let mut candidates: Vec<WorkItem> = Vec::new();
        let mut edits: HashMap<i64, ItemEdits> = HashMap::new();
        // The same item can be returned by more than one team's provider.
        let mut seen: HashSet<i64> = HashSet::new();
        for t in &teams {
            match self.build_team_provider(t).await {
                Ok(p) => {
                    match p.fetch_work_items_touched_by(&person, window.since).await {
                        Ok(items) => {
                            let fresh: Vec<WorkItem> =
                                items.into_iter().filter(|it| seen.insert(it.id)).collect();
                            let ids: Vec<i64> = fresh.iter().map(|it| it.id).collect();
                            match p.fetch_work_item_edits(&ids, &person, &window).await {
                                Ok(found) => edits.extend(found),
                                Err(e) => {
                                    warn!(team = %t.name, error = %e, "could not read work item history");
                                    notes.push(format!(
                                        "{}: could not read work item history, so no work items \
                                         are listed from this team ({e})",
                                        t.name
                                    ));
                                }
                            }
                            candidates.extend(fresh);
                        }
                        Err(e) => {
                            warn!(team = %t.name, error = %e, "could not list touched work items");
                            notes.push(format!(
                                "{}: could not list the work items you touched ({e})",
                                t.name
                            ));
                        }
                    }
                    providers.push((t.name.clone(), p));
                }
                Err(e) => {
                    warn!(team = %t.name, error = %e, "no provider for activity summary");
                    notes.push(format!("{}: provider unavailable ({e})", t.name));
                }
            }
        }
        // Only items with evidence of the person's own work are reported. The rest stay in
        // `candidates` purely so their pull-request links and details can be reused as context.
        let touched: Vec<WorkItem> = candidates
            .iter()
            .filter(|it| edits.contains_key(&it.id))
            .cloned()
            .collect();

        // 2. What the poll already stored.
        let stored_items = self.store.list_work_items(&self.owner, team).await?;
        let mut stored_prs: Vec<PullRequest> =
            self.store.list_pull_requests(&self.owner, team).await?;
        let stored_commits: Vec<CommitActivity> = self
            .store
            .list_commits(&self.owner, team, window.since)
            .await?;

        // Pull requests linked to the touched work items that the poll never stored (other
        // projects, or older than the stored window): look them up by id, which works org-wide.
        let (lookup_ids, skipped) = missing_linked_pr_ids(&touched, &stored_prs, MAX_PR_LOOKUPS);
        if skipped > 0 {
            notes.push(format!(
                "{skipped} linked pull request(s) were not looked up (limit {MAX_PR_LOOKUPS})"
            ));
        }
        if !lookup_ids.is_empty() && !providers.is_empty() {
            let mut failed = 0usize;
            for chunk in lookup_ids.chunks(PR_LOOKUP_PARALLELISM) {
                let results = futures::future::join_all(chunk.iter().map(|id| {
                    let providers = &providers;
                    async move {
                        for (_, p) in providers {
                            if let Ok(pr) = p.fetch_pull_request(*id).await {
                                return Some(pr);
                            }
                        }
                        None
                    }
                }))
                .await;
                for r in results {
                    match r {
                        Some(pr) => stored_prs.push(pr),
                        None => failed += 1,
                    }
                }
            }
            if failed > 0 {
                notes.push(format!("{failed} linked pull request(s) could not be read"));
            }
        }

        // PR -> work items, from the stored items and the freshly fetched ones (the latter may
        // sit outside the polled area).
        let links = invert_pr_links(stored_items.iter().chain(candidates.iter()));
        for pr in &mut stored_prs {
            pr.linked_work_items = links.get(&pr.id).cloned().unwrap_or_default();
        }

        // 3. Map to events.
        let mut events: Vec<ActivityEvent> = map::work_item_events(&touched, &edits, &window);
        // Items the person created or closed in the window: pull requests others (or a pipeline
        // they own) raise against them are credited to the item. Merely commenting on an item does
        // not make a colleague's pull request the person's work.
        let owned: HashSet<i64> = edits
            .iter()
            .filter(|(_, e)| e.created.is_some() || e.closed.is_some())
            .map(|(id, _)| *id)
            .collect();
        let pr_events = map::pull_request_events(&stored_prs, &person, &window, &owned);
        let provider_slug: HashMap<&str, &str> = providers
            .iter()
            .map(|(name, p)| (name.as_str(), p.provider_name()))
            .collect();
        let mut commit_events = Vec::new();
        for t in &teams {
            let mine: Vec<CommitActivity> = stored_commits
                .iter()
                .filter(|c| c.team == t.name)
                .cloned()
                .collect();
            let slug = provider_slug
                .get(t.name.as_str())
                .copied()
                .unwrap_or("unknown");
            commit_events.extend(map::commit_events(&mine, &person, slug, &window));
        }

        // 3b. Claude Code history: what the person worked on that the tracker does not record.
        let mut referenced_ids: Vec<i64> = req.referenced_work_item_ids.clone();
        let mut digests: Vec<SessionDigest> = req
            .session_digests
            .iter()
            .map(|d| SessionDigest {
                title: d.title.clone(),
                summary: d.summary.clone(),
                referenced_work_items: d.referenced_work_items.clone(),
            })
            .collect();
        let mut claude_sessions = 0usize;
        if req.include_claude_history {
            match history_access(
                &self.owner,
                poseidon_ai::claude_history::disabled_by_env(),
                poseidon_ai::claude_history::default_root(),
            ) {
                Err(why) => notes.push(why),
                Ok(root) => {
                    let w = window;
                    let scan = tokio::task::spawn_blocking(move || {
                        poseidon_ai::claude_history::scan_dir(&root, &w)
                    })
                    .await
                    .unwrap_or_default();
                    notes.extend(scan.notes.iter().cloned());
                    claude_sessions = scan.sessions.len();
                    for id in poseidon_ai::claude_history::referenced_work_items(
                        &scan.sessions,
                        MAX_HISTORY_IDS,
                    ) {
                        if !referenced_ids.contains(&id) {
                            referenced_ids.push(id);
                        }
                    }
                    digests.extend(scan.sessions.iter().map(|s| s.digest()));
                }
            }
        }

        // 4. Context for the pull requests the person AUTHORED: the work items those link to are
        //    listed (as "context for your pull request") so the pull request has somewhere to sit, even when the person
        //    never edited the item.
        //
        //    Ids merely MENTIONED in the person's Claude Code sessions are not work: a session that
        //    listed or read a ticket did nothing to it. They are reported only when they already
        //    have evidence above (an edit by the person) or an authored pull request links to them;
        //    otherwise they are left out and counted in the notes so nothing is hidden silently.
        let touched_ids: HashSet<i64> = touched.iter().map(|i| i.id).collect();
        let mut wanted: Vec<i64> = Vec::new();
        for id in pr_events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    poseidon_core::ActivityKind::PrAuthored | poseidon_core::ActivityKind::PrMerged
                )
            })
            .flat_map(|e| e.linked_work_items.iter().copied())
        {
            if !touched_ids.contains(&id) && !wanted.contains(&id) {
                wanted.push(id);
            }
        }
        let mention_only: Vec<i64> = referenced_ids
            .iter()
            .copied()
            .filter(|id| !touched_ids.contains(id) && !wanted.contains(id))
            .collect();
        if !mention_only.is_empty() {
            let shown: Vec<String> = mention_only
                .iter()
                .take(10)
                .map(|i| i.to_string())
                .collect();
            let more = mention_only.len().saturating_sub(10);
            notes.push(format!(
                "{} work item(s) were mentioned in your sessions but left out because you made no \
                 edit to them in this window and none of your pull requests link to them: {}{}",
                mention_only.len(),
                shown.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ));
        }
        let mut referenced: Vec<WorkItem> = Vec::new();
        let mut by_id: HashMap<i64, &WorkItem> = stored_items.iter().map(|i| (i.id, i)).collect();
        // Candidates were read fresh from the tracker moments ago, so prefer them to the stored copy.
        by_id.extend(candidates.iter().map(|i| (i.id, i)));
        let mut missing: Vec<i64> = Vec::new();
        for id in &wanted {
            match by_id.get(id) {
                Some(it) => referenced.push((*it).clone()),
                None => missing.push(*id),
            }
        }
        for (name, p) in &providers {
            if missing.is_empty() {
                break;
            }
            match p.fetch_work_items_by_ids(&missing).await {
                Ok(found) => {
                    let found_ids: HashSet<i64> = found.iter().map(|i| i.id).collect();
                    missing.retain(|id| !found_ids.contains(id));
                    referenced.extend(found);
                }
                Err(e) => {
                    warn!(team = %name, error = %e, "could not look up referenced work items");
                    notes.push(format!(
                        "{name}: could not look up referenced work items ({e})"
                    ));
                }
            }
        }
        if !missing.is_empty() {
            let ids: Vec<String> = missing.iter().map(|i| i.to_string()).collect();
            notes.push(format!(
                "work item(s) {} could not be found or read",
                ids.join(", ")
            ));
        }
        events.extend(map::referenced_work_item_events(
            &referenced,
            &touched_ids,
            &window,
        ));
        events.extend(pr_events);
        events.extend(commit_events);
        events.sort_by_key(|e| std::cmp::Reverse(e.at));

        // 5. Group and draft.
        let activity = poseidon_ai::group_activity(&events, &window);
        let counts = ActivityCounts {
            work_items: activity.items.len(),
            pull_requests: activity.pr_ids().len(),
            unlinked_pull_requests: activity.unlinked_pr_count,
            commits: activity.commits_by_repo.iter().map(|(_, n)| n).sum(),
            dropped_work_items: activity.dropped_items,
            claude_sessions,
        };
        let background = match team {
            Some(t) => rules_for_team(&cfg, t),
            None => &cfg.rules,
        }
        .team_background
        .clone()
        .unwrap_or_default();
        let ctx = ActivityUpdateContext {
            person: person.name.clone(),
            window,
            activity: activity.clone(),
            digests,
            style: resolve_style(req.style.as_deref(), &cfg.activity_style),
            background,
            guidance: req.guidance.clone(),
            source_notes: notes.clone(),
        };
        let prompt = (req.include_prompt || req.prompt_only)
            .then(|| poseidon_ai::build_activity_prompt(&ctx));

        let mut draft = None;
        let mut ai_available = false;
        match self.ai_tagger().await.filter(|_| !req.prompt_only) {
            None if req.prompt_only => {}
            None => notes.push("no AI model is configured, so only the evidence is shown".into()),
            Some(ai) => {
                ai_available = true;
                match ai.draft_activity_update(&ctx).await {
                    Ok(text) if !text.trim().is_empty() => draft = Some(text.trim().to_string()),
                    Ok(_) => notes.push("the model returned an empty draft".into()),
                    Err(e) => {
                        warn!(error = %e, "activity draft failed");
                        notes.push(format!("the model could not draft an update ({e})"));
                    }
                }
            }
        }

        let unsupported_citations = draft
            .as_deref()
            .map(|d| {
                poseidon_ai::unsupported_citations(d, &activity)
                    .iter()
                    .map(describe)
                    .collect()
            })
            .unwrap_or_default();

        Ok(ActivitySummary {
            person,
            window,
            draft,
            ai_available,
            events,
            counts,
            unsupported_citations,
            notes,
            prompt,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use poseidon_ai::{AiError, AiTagger};
    use poseidon_core::{PoseidonConfig, PrStatus};
    use poseidon_store::Store;
    use std::sync::Arc;

    fn t(day: u32, hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, hour, 0, 0).unwrap()
    }

    fn me() -> ActivityPerson {
        ActivityPerson {
            name: "Sam Owner".into(),
            unique_name: Some("sam.owner@example.com".into()),
        }
    }

    // ── window resolution ──

    #[test]
    fn an_explicit_since_wins_over_the_last_update() {
        let w = resolve_window(Some(t(10, 9)), None, Some(t(11, 15)), t(12, 10));
        assert_eq!((w.since, w.until), (t(10, 9), t(12, 10)));
    }

    #[test]
    fn without_a_since_the_window_starts_at_the_last_update() {
        let w = resolve_window(None, None, Some(t(11, 15)), t(12, 10));
        assert_eq!((w.since, w.until), (t(11, 15), t(12, 10)));
    }

    #[test]
    fn with_neither_the_window_is_the_last_24_hours() {
        let w = resolve_window(None, None, None, t(12, 10));
        assert_eq!((w.since, w.until), (t(11, 10), t(12, 10)));
    }

    #[test]
    fn an_explicit_until_ends_the_window_and_anchors_the_fallback() {
        let w = resolve_window(None, Some(t(12, 6)), None, t(12, 10));
        assert_eq!((w.since, w.until), (t(11, 6), t(12, 6)));
    }

    // ── PR link inversion ──

    fn work_item(id: i64, linked: Vec<i64>) -> WorkItem {
        WorkItem {
            id,
            provider: "stub".into(),
            team: "Alpha".into(),
            title: format!("Item {id}"),
            work_item_type: "User Story".into(),
            state: "Active".into(),
            tags: vec![],
            assigned_to: None,
            created_by: None,
            created_by_unique: None,
            created_at: t(1, 9),
            changed_at: t(1, 9),
            closed_at: None,
            iteration_path: None,
            story_points: None,
            description: None,
            url: format!("https://example.test/wi/{id}"),
            linked_pr_ids: linked,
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

    #[test]
    fn pr_links_invert_from_work_items_without_duplicates() {
        let a = work_item(1, vec![10, 11]);
        let b = work_item(2, vec![10]);
        let dup = work_item(1, vec![10]); // the same item seen twice (stored + fetched)
        let m = invert_pr_links([&a, &b, &dup]);
        assert_eq!(m[&10], vec![1, 2]);
        assert_eq!(m[&11], vec![1]);
    }

    #[test]
    fn only_linked_prs_the_poll_has_not_stored_are_looked_up() {
        let a = work_item(1, vec![10, 11, 12]);
        let b = work_item(2, vec![12, 13]); // 12 linked from two items
        let stored = [pr(10, "x", t(11, 12))];
        let (ids, skipped) = missing_linked_pr_ids(&[a, b], &stored, 10);
        assert_eq!(ids, vec![13, 12, 11], "newest first");
        assert_eq!(skipped, 0);
    }

    #[test]
    fn the_lookup_cap_truncates_and_reports_how_many_were_skipped() {
        let a = work_item(1, (100..110).collect());
        let (ids, skipped) = missing_linked_pr_ids(&[a], &[], 4);
        assert_eq!(ids, vec![109, 108, 107, 106], "the newest are kept");
        assert_eq!(skipped, 6);
    }

    #[test]
    fn nothing_is_looked_up_when_the_touched_items_link_nothing() {
        assert_eq!(
            missing_linked_pr_ids(&[work_item(1, vec![])], &[], 10),
            (vec![], 0)
        );
    }

    // ── end to end over an in-memory store ──

    /// Always drafts the same text, citing one listed item and one invented one.
    struct CitingTagger;
    #[async_trait::async_trait]
    impl AiTagger for CitingTagger {
        async fn suggest(
            &self,
            _item: &poseidon_ai::TaggerInput,
            _allowed: &[String],
            _required: &[String],
            _hints: &poseidon_ai::TagHints,
            _background: &str,
        ) -> Result<poseidon_ai::Suggestions, AiError> {
            Ok(poseidon_ai::Suggestions::default())
        }

        async fn draft_activity_update(
            &self,
            _ctx: &ActivityUpdateContext,
        ) -> Result<String, AiError> {
            Ok("Progress:\nhttps://example.test/_workitems/edit/1\n\
                https://example.test/_workitems/edit/999\n"
                .into())
        }
    }

    /// A service with NO model configured, so a test never reaches a real backend (a fresh
    /// service seeds a default one, which on a developer machine can be a live model).
    async fn service() -> Service {
        let store = Store::connect_in_memory().await.unwrap();
        let svc = Service::new(PoseidonConfig::default(), store, std::env::temp_dir());
        svc.ai.write().unwrap().insert(svc.owner.clone(), None);
        svc
    }

    fn pr(id: i64, author: &str, created: DateTime<Utc>) -> PullRequest {
        PullRequest {
            id,
            provider: "stub".into(),
            team: "Alpha".into(),
            title: format!("PR {id}"),
            status: PrStatus::Active,
            is_draft: false,
            repository: Some("Repo".into()),
            author: Some(author.into()),
            author_unique: None,
            created_at: Some(created),
            source_branch: None,
            target_branch: None,
            closed_at: None,
            reviewer_count: 0,
            reviewers: vec![],
            url: format!("https://example.test/pr/{id}"),
            flags: vec![],
            linked_work_items: vec![],
        }
    }

    fn request() -> ActivitySummaryRequest {
        ActivitySummaryRequest {
            person: me(),
            team: None,
            since: None,
            until: None,
            style: None,
            guidance: String::new(),
            referenced_work_item_ids: vec![],
            session_digests: vec![],
            include_claude_history: false,
            include_prompt: true,
            prompt_only: false,
        }
    }

    #[tokio::test]
    async fn with_no_teams_and_no_model_it_says_so_instead_of_failing() {
        let svc = service().await;
        let s = svc.activity_summary(request()).await.unwrap();
        assert!(s.draft.is_none() && !s.ai_available);
        assert!(s.events.is_empty());
        assert!(s
            .notes
            .iter()
            .any(|n| n.contains("no teams are configured")));
        assert!(s.notes.iter().any(|n| n.contains("no AI model")));
        assert!(s
            .prompt
            .as_deref()
            .is_some_and(|p| p.contains("PERSON: Sam Owner")));
    }

    #[tokio::test]
    async fn stored_prs_and_commits_become_evidence_and_a_linked_item_is_pulled_in() {
        let svc = service().await;
        let owner = svc.owner.clone();
        let recent = Utc::now() - Duration::hours(2);

        // A stored item the person's PR links to, but which they did not themselves touch.
        svc.store
            .upsert_work_items(&owner, &[work_item(1, vec![10])])
            .await
            .unwrap();
        svc.store
            .upsert_pull_requests(
                &owner,
                &[
                    pr(10, "Sam Owner", recent),
                    pr(11, "Someone Else", recent), // not mine
                    pr(12, "Sam Owner", recent),    // mine but linked to nothing
                ],
            )
            .await
            .unwrap();
        svc.store
            .upsert_commits(
                &owner,
                &[CommitActivity {
                    id: "abc".into(),
                    team: "Alpha".into(),
                    repo: "Repo".into(),
                    author: "Sam Owner".into(),
                    author_email: None,
                    authored_at: recent,
                }],
            )
            .await
            .unwrap();

        let s = svc.activity_summary(request()).await.unwrap();
        // Teams are not configured here, so commits (collected per configured team) are not
        // mapped, but the PR and its linked item are.
        let ids: Vec<Option<i64>> = s.events.iter().map(|e| e.ref_id).collect();
        assert!(ids.contains(&Some(10)), "my linked PR is evidence");
        assert!(
            ids.contains(&Some(1)),
            "its work item is pulled in as referenced"
        );
        assert!(!ids.contains(&Some(11)), "someone else's PR is not mine");
        assert_eq!(s.counts.work_items, 1);
        assert_eq!(s.counts.pull_requests, 1);
        assert_eq!(
            s.counts.unlinked_pull_requests, 1,
            "PR 12 has no linked item"
        );
        let prompt = s.prompt.unwrap();
        assert!(prompt.contains("Pull request 10"));
        assert!(!prompt.contains("pr/12"), "an unlinked PR is not listed");
    }

    #[tokio::test]
    async fn an_id_only_mentioned_in_sessions_is_left_out_and_counted_not_listed() {
        // A session that read or listed a ticket did nothing to it. With no edit by the person and
        // no pull request of theirs linking to it, it must not appear in the update, but the user is
        // told it was left out so nothing disappears silently.
        let svc = service().await;
        let owner = svc.owner.clone();
        svc.store
            .upsert_work_items(&owner, &[work_item(900001, vec![])])
            .await
            .unwrap();
        let mut req = request();
        req.referenced_work_item_ids = vec![900001];
        let s = svc.activity_summary(req).await.unwrap();
        assert!(
            !s.events.iter().any(|e| e.ref_id == Some(900001)),
            "a mention is not work: {:?}",
            s.events
        );
        assert_eq!(s.counts.work_items, 0);
        let note = s
            .notes
            .iter()
            .find(|n| n.contains("mentioned in your sessions"))
            .expect("the omission is reported");
        assert!(note.contains("900001"), "{note}");
    }

    #[tokio::test]
    async fn a_session_id_that_one_of_my_authored_prs_links_to_is_kept() {
        let svc = service().await;
        let owner = svc.owner.clone();
        let recent = Utc::now() - Duration::hours(2);
        svc.store
            .upsert_work_items(&owner, &[work_item(1, vec![10])])
            .await
            .unwrap();
        svc.store
            .upsert_pull_requests(&owner, &[pr(10, "Sam Owner", recent)])
            .await
            .unwrap();
        let mut req = request();
        req.referenced_work_item_ids = vec![1];
        let s = svc.activity_summary(req).await.unwrap();
        assert!(s.events.iter().any(|e| e.ref_id == Some(1)));
        assert!(
            !s.notes
                .iter()
                .any(|n| n.contains("mentioned in your sessions")),
            "{:?}",
            s.notes
        );
    }

    #[tokio::test]
    async fn someone_elses_pr_never_pulls_an_item_into_my_update() {
        let svc = service().await;
        let owner = svc.owner.clone();
        let recent = Utc::now() - Duration::hours(2);
        svc.store
            .upsert_work_items(&owner, &[work_item(2, vec![11])])
            .await
            .unwrap();
        svc.store
            .upsert_pull_requests(&owner, &[pr(11, "Pat Colleague", recent)])
            .await
            .unwrap();
        let s = svc.activity_summary(request()).await.unwrap();
        assert!(s.events.is_empty(), "{:?}", s.events);
    }

    #[tokio::test]
    async fn a_draft_citing_an_unlisted_item_is_flagged() {
        let svc = service().await;
        let owner = svc.owner.clone();
        let recent = Utc::now() - Duration::hours(2);
        svc.store
            .upsert_work_items(&owner, &[work_item(1, vec![10])])
            .await
            .unwrap();
        svc.store
            .upsert_pull_requests(&owner, &[pr(10, "Sam Owner", recent)])
            .await
            .unwrap();
        svc.ai.write().unwrap().insert(
            owner.clone(),
            Some(Arc::new(CitingTagger) as Arc<dyn AiTagger>),
        );

        let s = svc.activity_summary(request()).await.unwrap();
        assert!(s.ai_available);
        assert!(s
            .draft
            .as_deref()
            .is_some_and(|d| d.starts_with("Progress:")));
        assert_eq!(s.unsupported_citations, vec!["work item 999".to_string()]);
    }

    #[tokio::test]
    async fn the_last_update_marker_moves_only_when_asked_and_anchors_the_next_window() {
        let svc = service().await;
        assert!(svc.activity_last_update().await.is_none());
        // Generating a draft does not move it.
        svc.activity_summary(request()).await.unwrap();
        assert!(svc.activity_last_update().await.is_none());

        let marked = svc.mark_activity_update_used().await.unwrap();
        let stored = svc.activity_last_update().await.unwrap();
        assert_eq!(stored.timestamp(), marked.timestamp());

        let s = svc.activity_summary(request()).await.unwrap();
        assert_eq!(s.window.since.timestamp(), marked.timestamp());
    }

    #[test]
    fn a_requested_style_wins_over_the_saved_one_and_blank_falls_back() {
        assert_eq!(resolve_style(Some(" mine "), "saved"), "mine");
        assert_eq!(resolve_style(Some("   "), "saved"), "saved");
        assert_eq!(resolve_style(None, "saved"), "saved");
        assert_eq!(resolve_style(None, ""), "");
    }

    #[tokio::test]
    async fn the_style_is_saved_trimmed_cleared_and_per_owner() {
        let svc = service().await;
        assert_eq!(svc.activity_style().await.unwrap(), "");
        let stored = svc
            .update_activity_style("  Progress:\n- a  ")
            .await
            .unwrap();
        assert_eq!(stored, "Progress:\n- a");
        assert_eq!(svc.activity_style().await.unwrap(), "Progress:\n- a");

        let other = svc.with_owner("bob@example.com");
        assert_eq!(other.activity_style().await.unwrap(), "");

        svc.update_activity_style("   ").await.unwrap();
        assert_eq!(svc.activity_style().await.unwrap(), "");
    }

    #[tokio::test]
    async fn the_saved_style_reaches_the_prompt_when_the_request_has_none() {
        let svc = service().await;
        svc.update_activity_style("SAVED-STYLE-MARKER")
            .await
            .unwrap();
        let mut req = request();
        req.prompt_only = true;
        req.include_prompt = true;
        let s = svc.activity_summary(req).await.unwrap();
        assert!(s
            .prompt
            .as_deref()
            .is_some_and(|p| p.contains("SAVED-STYLE-MARKER")));

        let mut req = request();
        req.prompt_only = true;
        req.include_prompt = true;
        req.style = Some("REQUEST-STYLE".into());
        let s = svc.activity_summary(req).await.unwrap();
        let p = s.prompt.unwrap();
        assert!(p.contains("REQUEST-STYLE") && !p.contains("SAVED-STYLE-MARKER"));
    }

    #[tokio::test]
    async fn the_marker_is_per_owner() {
        let svc = service().await;
        let a = svc.with_owner("alice@example.com");
        let b = svc.with_owner("bob@example.com");
        a.mark_activity_update_used().await.unwrap();
        assert!(a.activity_last_update().await.is_some());
        assert!(b.activity_last_update().await.is_none());
    }

    #[tokio::test]
    async fn prompt_only_returns_the_prompt_and_never_calls_the_model() {
        let svc = service().await;
        // A tagger whose draft would be visible if it were called.
        svc.ai.write().unwrap().insert(
            svc.owner.clone(),
            Some(Arc::new(CitingTagger) as Arc<dyn AiTagger>),
        );
        let mut req = request();
        req.include_prompt = false;
        req.prompt_only = true;
        let s = svc.activity_summary(req).await.unwrap();
        assert!(s.draft.is_none(), "the model must not be called");
        assert!(s.prompt.is_some());
        assert!(
            !s.notes.iter().any(|n| n.contains("no AI model")),
            "prompt-only is not a missing-model situation"
        );
    }

    // ── Claude Code history access ──

    #[test]
    fn history_is_read_only_for_the_single_local_owner() {
        let root = Some(std::path::PathBuf::from("/home/x/.claude/projects"));
        assert!(history_access("default", false, root.clone()).is_ok());
        let refused = history_access("alice@example.com", false, root.clone()).unwrap_err();
        assert!(refused.contains("single local owner"), "{refused}");
    }

    #[test]
    fn history_can_be_switched_off_and_needs_somewhere_to_look() {
        let root = Some(std::path::PathBuf::from("/x"));
        assert!(history_access("default", true, root.clone())
            .unwrap_err()
            .contains("switched off"));
        assert!(history_access("default", false, None)
            .unwrap_err()
            .contains("no home directory"));
    }

    #[tokio::test]
    async fn a_hosted_tenant_asking_for_claude_history_gets_a_note_and_no_sessions() {
        let svc = service().await;
        let tenant = svc.with_owner("alice@example.com");
        tenant
            .ai
            .write()
            .unwrap()
            .insert(tenant.owner.clone(), None);
        let mut req = request();
        req.include_claude_history = true;
        let s = tenant.activity_summary(req).await.unwrap();
        assert_eq!(s.counts.claude_sessions, 0);
        assert!(
            s.notes.iter().any(|n| n.contains("single local owner")),
            "{:?}",
            s.notes
        );
    }

    #[tokio::test]
    async fn claude_history_stays_off_unless_asked_for() {
        let svc = service().await;
        let s = svc.activity_summary(request()).await.unwrap();
        assert_eq!(s.counts.claude_sessions, 0);
        assert!(!s.notes.iter().any(|n| n.contains("Claude Code history")));
    }
}
