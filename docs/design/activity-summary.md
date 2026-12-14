# Design: "Summarize activity" (draft update generator)

Status: built (provider evidence, service, HTTP, CLI, UI panel, Claude Code history reader).
This document records the design and, in "Evidence rules" below, the rules that decide what may
appear in an update.

## Goal

A button on the Work Items view that, for a selected person and a time window, gathers
that person's activity from (1) the tracker provider and (2) Claude Code session
history (when available), then asks the configured AI backend to draft a progress
update in the owner's own format. Output is an editable draft with copy-to-clipboard.
It never posts anywhere.

Primary use case: the owner multitasks and handles escalations, so no single system
holds a complete record of the day. Coverage matters more than polish. Azure DevOps
plus Claude Code history together are the best available sources, and the design
treats each as covering the other's blind spots.

**Window.** The default window starts at the owner's last generated update, not a fixed
24 hours (stored per owner in the meta table, e.g. `activity_last_update_at`, set when
the user marks a draft as used). With no previous update it falls back to 24 hours.
The user can always override it.

Fits the repo principles: provider-agnostic core, one `Service` verb exposed through
three thin transports, explicit user-initiated action, no write-backs, secrets stay in
env, all writable paths through `poseidon-paths`.

## Evidence rules: an update lists what the person did

The one test every line must pass: **could this person truthfully say "I did this" about it,
inside the window?** An update is not everything a person is attached to. These rules are enforced
in code (`poseidon-providers/src/activity.rs`, `classify_edits`) and pinned by tests, and the model
prompt repeats them so it does not re-add what the evidence excluded.

Counts as evidence:

- A substantive edit **by the person** to a work item inside the window, read from the tracker's
  per-edit history (who made each edit and which fields it changed): creating it, commenting,
  changing a link, or changing any field that is not grooming noise.
- A pull request the person **authored** (verified from the author, never inferred from a title).
- Moving an item into a done state themselves (a colleague closing it is not their closure).

Does **not** count, even if the tracker's own queries return it:

- **Assignment.** Being assigned an item is not work.
- **Recorded creator.** Items created through someone's token by a script or an assistant show them
  as creator; only a creation edit by the person inside the window counts.
- **Last editor / "changed by".** A colleague editing after the person does not erase the person's
  edit, and a person who was only the last editor of a grooming change has no evidence.
- **Grooming.** Edits that touch only board rank, board column, board lane or tags (the fields a
  board review rewrites across dozens of items, including by an assistant acting for the person).
- **Tagging, mentions and watching.** None are edits.
- **Approving or voting on a pull request** without commenting, and pull requests authored by
  someone else (the one exception is below).
- **Items only mentioned in session notes.** A session that listed or read a ticket did nothing to
  it. Mentioned ids are listed only when the person also has evidence on them, or when a pull
  request they authored links to them (shown as context for that pull request, never as work on
  the item). Everything else is counted in the source notes so nothing disappears silently.

Exception: a pull request raised by a pipeline against an item the person created or closed in the
window is shown under that item as "raised on your item", not claimed as the person's authorship.
Merely commenting on an item does not make a colleague's pull request the person's work.

Grouping: related tickets and pull requests (the same recurring failure, the same change) go under
one headline with one to three links, not one bullet per ticket. Each item appears once.

Discovery is two steps. The provider first names *candidates* (for Azure DevOps a WIQL
`[System.ChangedBy] EVER <person>` query bounded by the change date), then confirms each against
its edit history (`wit/workItems/{id}/updates`) and keeps only those with evidence. The candidate
query deliberately does not use `CreatedBy` or `AssignedTo`.

## What exists today (and what it does not give us)

| Need | Existing | Gap |
|---|---|---|
| Work items | `Provider::fetch_work_items`, stored per owner. `WorkItem` has `created_by`, `assigned_to`, `changed_at`, `closed_at`, `linked_pr_ids`, `parent_id`, `linked_repos`. | No `changed_by`, and `created_by` / `assigned_to` / last-change are not evidence of work anyway. Evidence comes from the per-edit history (`Provider::fetch_work_item_edits`), not from stored state. The stored set is the team query (area-path scoped), not "everything this person did". |
| Pull requests | `fetch_pull_requests` returns the active set **plus completed and abandoned PRs closed in the last 90 days** (the trait doc says "active only", but the Azure impl also pages closed PRs by close date). `PullRequest` has `author`, `author_unique`, `created_at`, `closed_at`, `status`. | Corrected from an earlier draft of this doc: a PR raised and merged inside the window IS in the store. Remaining limits: `linked_work_items` is runtime-only and must be filled by the caller, and there is no per-vote timestamp, so "reviewed" cannot be placed in a window and is not reported. |
| Commits | `fetch_commits(since)` -> `CommitActivity` (author, repo, time; deliberately no message). Stored, collected on a slow cadence. | No commit messages by design. Fine for a count per repo, not for prose. Keep it that way; PR titles carry the narrative. |
| Pipelines | `fetch_runs(since)` | Not attributable to a person (requested-by not modelled). Skip in v1. |
| Roster / identity | `identity_tokens`, `TeamMember`, `PersonProfile` match by name or email tokens. | Reuse for "selected user". |
| AI | `AiTagger` trait with purpose-built methods (`summarize_recap`, `summarize_capacity`...), plus `ClaudeCodeTagger` which shells `claude` and has health checking. `recap_summaries` shows the pattern: build context, `tokio::spawn` per job, collect errors. | No general "free-form prompt -> text" method. Each feature adds a typed method + prompt builder + system prompt. We add one more of the same shape. |
| Recap | Closed items grouped by area, persuasive stakeholder blurbs, title-only, no ids. | Different voice and inputs. Do not overload it; share only the grouping idea. |

## Proposed design

### 1. Core types (`poseidon-core`, new `activity.rs`)

```rust
pub struct ActivityWindow { pub since: DateTime<Utc>, pub until: DateTime<Utc> }

pub enum ActivityKind { WorkItemCreated, WorkItemChanged, WorkItemClosed,
                        PrAuthored, PrMerged, PrReviewed, Commit }

pub struct ActivityEvent {
    pub at: DateTime<Utc>,
    pub kind: ActivityKind,
    pub provider: String,
    pub team: String,
    pub ref_id: Option<i64>,        // work item or PR id
    pub title: String,
    pub work_item_type: Option<String>,
    pub repository: Option<String>,
    pub state: Option<String>,
    pub url: String,
    pub linked_work_items: Vec<i64>, // for PRs
}

pub struct ActivitySource { pub name: String, pub events: Vec<ActivityEvent>,
                            pub notes: Vec<String> } // limits hit, auth failures
```

Pure data, no IO, per the crate's rules.

### 2. Provider trait: two small methods, plus pure mappers

Most of the data is already stored by the normal poll (work items for the team's area, PRs,
commits). The provider is only asked for what the store cannot answer:

```rust
// CANDIDATE work items this person has ever edited, among those changed since `since`,
// project-wide (not limited to the polled area: escalations land anywhere). Candidates only:
// nothing is reported until the next call confirms the person's own edit in the window.
async fn fetch_work_items_touched_by(&self, person: &ActivityPerson, since: DateTime<Utc>)
    -> Result<Vec<WorkItem>, ProviderError> { Ok(Vec::new()) }

// What the person themselves did to each id inside the window, from the tracker's per-edit
// history. An entry exists only where they made a substantive edit (see "Evidence rules").
async fn fetch_work_item_edits(&self, ids: &[i64], person: &ActivityPerson,
    window: &ActivityWindow) -> Result<HashMap<i64, ItemEdits>, ProviderError> { Ok(HashMap::new()) }

// Work items by id; missing/unreadable ids are skipped. Used for work items linked to the
// person's own pull requests, so the pull request has a work item to sit under.
async fn fetch_work_items_by_ids(&self, ids: &[i64])
    -> Result<Vec<WorkItem>, ProviderError> { Ok(Vec::new()) }
```

All default to empty, so GitHub, GitLab and the stub need no change (they report no work-item
evidence rather than guessing). **Azure DevOps** implements candidates with a WIQL query
(`[System.ChangedBy] EVER <person>`, `timePrecision=true`), evidence with the per-edit `updates`
endpoint (author, time and changed fields for each edit, read in parallel), and the by-id path
with the existing batch endpoint (`errorPolicy: omit`). Candidates are cheap and over-inclusive;
the evidence step is what narrows them. In one real 24-hour check the old "created, assigned or
last changed" query returned 36 items; the evidence-based path returned 7, all of which the
person had edited.

Mapping is pure and lives in `poseidon-providers/src/activity.rs`, shared by every provider:
`classify_edits`, `work_item_events`, `referenced_work_item_events`, `pull_request_events`,
`commit_events`, and `build_touched_wiql`. The Service feeds them stored PRs/commits plus what the
provider methods fetched.

Notes:
- **Cross-project PR search is not needed.** The earlier assumption of an org-level
  `git/pullrequests` query was unnecessary: PRs come from the store, which is filled per team
  (per project) by the existing poll. Coverage of other projects is therefore "projects that are
  configured as teams", which is the same boundary the rest of POSEIDON uses.
- **PRs in unpolled projects.** The store only holds PRs from configured teams. PRs linked to
  the person's touched work items but missing from the store are looked up by id (org-wide,
  capped at 40 per summary, 8 in parallel). A PR authored by someone else (typically a pipeline)
  is credited to a work item the person *created or closed in the window* as `PrOnYourItem`
  ("raised on your item"); a PR on an item they merely commented on is ignored.
- **Closed needs a done state.** Azure DevOps normalisation reuses the last state-change date as
  `closed_at`, so an item merely moved to "New" has one. The mapper requires a done state
  (closed/resolved/done/completed) as well.
- **WorkItemReferenced** is a fourth work-item event kind, shown only as context: a pull request
  the person authored links to the item but they did not edit it. It is labelled "context for your
  pull request" and never claimed as the person's work. A mere mention in a session note never
  produces one. Its time is clamped into the window so it survives grouping.
- **Quote safety:** the WIQL builder doubles single quotes in the identity, with a test that an
  injected `'` cannot close the literal.

### 3. Local Claude Code history source (`poseidon-ai`, new `claude_history.rs`)

Only meaningful when Poseidon runs where `~/.claude` lives (desktop/CLI). On the hosted
instance this source reports "unavailable" and the feature degrades to provider-only.

- Location: resolve through `poseidon-paths` helpers, not a hard-coded home path.
  Read-only; never write there. Default `~/.claude/projects/*/*.jsonl`.
- Scan: for each transcript file, stat mtime first (skip files older than the window),
  then stream lines (never load whole files, they run to tens of MB).
- Extract per session, deterministically, no LLM:
  - session title/first user message, first/last timestamps, cwd;
  - every `pullrequest/<id>` and `_workitems/edit/<id>` URL and `#NNNNNN` reference
    with its surrounding text (that is where ticket ids live; tails alone miss them);
  - assistant final messages of each turn, truncated;
  - messages that look like open questions to the user.
- Condense: pass each session's extract through a cheap model call (or heuristics when
  no model) to a ~150-word digest. This is the per-session summarisation step; it
  keeps the final prompt small and runs in parallel with a concurrency cap.
- **Redaction (required, not optional).** Before any text leaves the process, strip
  likely secrets: PAT/token-shaped strings, `Authorization:` values, `-----BEGIN`
  blocks, `password`/`secret`/`key` assignments, long base64 runs, and anything
  matching the env-var names Poseidon itself uses for credentials. Add a unit test per
  pattern. Redaction happens at extraction, so unredacted text never reaches a prompt
  or a log line.
- Scope: Claude Code history is local to one human. If the selected user is not the
  local user, skip this source with a note. Never read another user's files.

### 4. Service verb (`poseidon-server`)

```rust
pub async fn activity_summary(
    &self,
    req: ActivitySummaryRequest, // team?, person, window, include_claude_history, guidance
) -> anyhow::Result<ActivitySummary>
```

Flow, mirroring `recap_summaries`:

1. Resolve credentials via `resolve_credential`/`provider_for` per team in scope
   (owner-scoped; unchanged multi-tenant behaviour).
2. Fan out `fetch_user_activity` per team's provider (`tokio::spawn`, errors collected
   into `ActivitySummary.notes` rather than failing the request, as recap does).
3. Optionally read the Claude history source and digest it.
4. Merge events: dedupe by `(kind, ref_id)`, sort, and attach each PR under its linked
   work item; drop PRs with no linked item (count only). Work items found only via
   transcripts are included even when the last editor was someone else.
5. Build the prompt from the owner's stored `team_background` (already used by
   recap) plus an "update style" setting (see below), call the AI backend, return
   `{ draft, events, notes, sources_used }`.

Also return the raw merged events, so the UI can show "what this is based on" and the
user can verify the draft against it. The model must be told it may only cite ids that
appear in the supplied events; the service post-checks that every id/URL in the draft
is in the event set and flags any that are not (same spirit as `recap_groupings`
guaranteeing returned ids belong to the input).

### 5. AI layer

Add to `AiTagger`:

```rust
async fn draft_activity_update(&self, _ctx: &ActivityUpdateContext)
    -> Result<String, AiError> { Err(AiError::Unsupported) }
```

with `ActivityUpdateContext { person, window, background, style, events, digests }`,
`build_activity_prompt(ctx)` (pure, unit-tested like `build_recap_summary_prompt`), and
a system prompt. Implement for the Claude Code backend and the online backends; the
on-device/WebGPU model is too small, so it reports unsupported and the button shows why.

System prompt rules (taken from the owner's house style):
- Lead each area with the outcome, then evidence (type, id, title, **full URL**), then
  open asks/blockers. Areas come from `area:*` tags / team names where present.
- Only use supplied events; no invented metrics or ids.
- Plain text, no emojis, terse.
- Items the user must act on go in a separate "Awaiting you" list.
- End with a "Could not verify" list.

This differs from `RECAP_SUMMARY_SYSTEM_PROMPT` on purpose (that one forbids ids and
wants an upbeat tone). Keep them separate prompts.

### 6. Style setting

Per-owner `activity_style: Option<String>` stored in `user_config` next to
`team_background`, editable in the UI and via `poseidon config import`. It holds the
free-text format template and standing rules. Per CLAUDE.md principle 2, house style is
data, not code. Ship a sensible default; the owner's current update becomes their
example.

### 7. Transports

- HTTP: `POST /api/activity/summary` (body above), owner via `Scoped`, like
  `/api/recap/summaries`.
- Tauri: matching invoke handler.
- CLI: `poseidon activity summary --person <email> --since 24h [--no-claude-history]`
  printing the draft, useful for scripting and for testing without the UI.

All three call `Service::activity_summary`; no logic in handlers.

### 8. UI (frontend/web)

On the Work Items view: a "Summarize activity" button opening a panel with person
picker (from roster / `PersonProfile`), window presets (24h, 7d, custom), a "Include
Claude Code history" toggle (disabled with a reason when unavailable), optional
guidance text, Generate, then an editable draft, an "Evidence" tab listing the events,
a "Could not verify" section, and Copy. Reuse the AI activity bar for progress, since
the job can take tens of seconds.

## Privacy and safety

- Read-only against both sources. No provider write calls, no file writes outside
  `Paths`.
- Redact before extraction output leaves the history reader. Log counts, never content.
- Hosted instance: the Claude history source is off. For provider data of another
  person, only data the viewing credential can already read is fetched.
- Transcripts and the resulting draft are not persisted by default. If we cache, it
  goes in the SQLite DB owner-scoped, with a "clear" action and a short retention,
  following the existing `ai_activity` records.
- Sending data to an online model is already a configured choice (`AiConfig`); show
  which backend will receive the data before generating.

## Decisions and open questions

Decided:

1. **Cross-project PR search.** Not needed; see section 2. PRs come from the store.
2. **Per-edit history decides what counts.** The first version trusted the tracker's "created,
   assigned or last changed" fields and a session mention, which listed items the person only
   happened to be attached to. It now reads each candidate's edit history and keeps only items
   with a substantive edit by the person in the window ("Evidence rules"). An id that only a
   session mentions is left out and counted in the source notes, because reading or listing a
   ticket is not work on it.
3. **PRs appear only under an existing work item.** A PR is shown as evidence beneath
   the item it links to (`linked_work_items`). PRs with no linked item are not listed.
   The draft may say how many were omitted ("N unlinked PRs not shown") so nothing is
   silently hidden, but lists none of them. Consequence for pipeline-raised PRs such as
   automated dependency updates: they group under the story that spawned them, which reads
   well as "story X, 15 PRs raised".

Still open:

4. **Identity resolution.** Confirm the `az` identity email equals the ADO
   `uniqueName` for the user.
5. **Where history lives on Windows desktop builds.** Confirm the transcript path is
   stable across the CLI and desktop app; make it overridable via an env var.
6. **Model limits.** Confirm the Claude Code backend handles the largest realistic
   prompt, or cap events and digests (as `MAX_RECAP_ITEMS` does) and state when
   truncation happened.

## Suggested build order

1. Core types + `build_activity_prompt` + tests (pure, test-first).
2. Azure `fetch_work_items_touched_by` + `fetch_work_item_edits` + `fetch_work_items_by_ids`
   (done; WIQL candidates on `ChangedBy EVER`, confirmed from the edit history, plus
   authored/merged PRs). This alone gives a useful provider-only summary.
3. `Service::activity_summary`, HTTP route, CLI command. Usable end to end from the
   CLI before any UI exists.
4. UI panel.
5. Claude history reader with redaction and its tests.
6. (Done, and no longer optional.) Edit-history-based evidence replaced the assignment and
   creator based "touched" detection.
7. GitHub/GitLab implementations.

Steps 1-4 deliver most of the value; step 5 is the part that needs the most care.

## Out of scope

Posting the draft anywhere (Teams, ADO comments), auto-scheduling, writing to work
items, and reading anyone else's local history.
