//! Read the local Claude Code session history and condense it into short, redacted notes about
//! what a person worked on - the part of a day's work that never shows up in the tracker
//! (escalations, investigations, tickets read and discussed but not edited).
//!
//! Everything privacy-relevant lives here and is tested:
//!
//! - **Read-only.** Transcript files are opened for reading, never written.
//! - **Local only.** The caller decides whether this may run at all (the server refuses it for any
//!   tenant but the single local owner); this module just reads a directory it is pointed at.
//! - **Redacted at the source.** Every piece of text that leaves this module has passed through
//!   [`redact`], so a pasted token or connection string never reaches a prompt or a log line.
//! - **Extractive, not generative.** Notes are built from the person's own words and the final
//!   reply of each session, truncated. No model sees raw transcripts.
//!
//! Transcripts are JSONL, one event per line, and can reach tens of megabytes, so files are
//! filtered by modification time and streamed line by line.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use poseidon_core::ActivityWindow;

use crate::activity::SessionDigest;

/// Env var that overrides where transcripts are read from.
pub const ENV_HISTORY_DIR: &str = "POSEIDON_CLAUDE_HISTORY_DIR";
/// Env var that disables history reading entirely when set to `off` / `0` / `false`.
pub const ENV_HISTORY_SWITCH: &str = "POSEIDON_CLAUDE_HISTORY";

/// How POSEIDON's own Claude Code calls open their prompt (see `ClaudeCodeTagger::make_prompt`).
/// Claude Code records those as sessions too, so they are recognised and left out: a summary must
/// describe what the person did, not what POSEIDON asked a model to do on their behalf.
pub const OWN_CALL_MARKER: &str = "TASK OVERRIDE";

/// Tool-call text that shows a session is iterating on POSEIDON's own summary. Such a session
/// reprints draft after draft, so every ticket it names would look like work the person did. It
/// is left out whole.
const SUMMARY_SESSION_MARKERS: [&str; 4] = [
    "poseidon.exe activity",
    "poseidon activity",
    "poseidon-cli -- activity",
    "/api/activity/summary",
];

/// A standup-update skill is run from inside real working sessions, so only that turn (the draft
/// and its tool output, up to the person's next message) is skipped, not the whole session.
const SUMMARY_TURN_MARKERS: [&str; 2] = [
    "\"skill\":\"daily-standup-update\"",
    "\"skill\":\"weekly-update\"",
];

/// Most sessions kept (newest activity first).
pub const MAX_SESSIONS: usize = 60;
/// Longest single transcript line parsed. Larger lines are request blobs, not conversation.
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Per-prompt and per-reply caps in a digest.
const MAX_PROMPT_CHARS: usize = 240;
const MAX_REPLY_CHARS: usize = 480;
/// Prompts remembered per session before the digest picks the first and last.
const MAX_PROMPTS_KEPT: usize = 12;
/// In-between steps remembered per session, and how many of them reach the model.
const MAX_TRAIL_KEPT: usize = 400;
const MAX_TRAIL_SHOWN: usize = 8;
const MAX_TRAIL_CHARS: usize = 200;
/// Work item ids must look like ids in this tracker (5 to 7 digits).
const MIN_ID: i64 = 10_000;
const MAX_ID: i64 = 9_999_999;

// ───────────────────────────── Redaction ─────────────────────────────

const REDACTED: &str = "[redacted]";

/// Key names whose value is secret. Compared lowercase with `-`, `_` and edge punctuation removed.
const SECRET_KEYS: &[&str] = &[
    "pat",
    "token",
    "secret",
    "password",
    "passwd",
    "pwd",
    "apikey",
    "clientsecret",
    "accesskey",
    "accountkey",
    "sharedaccesskey",
    "connectionstring",
    "privatekey",
    "authorization",
    "credential",
    "credentials",
    "sig",
    "sas",
    "sastoken",
];

/// Token prefixes that identify a credential on sight.
const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "akia",
    "asia",
    "eyj",
];

fn norm_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn is_secret_key(s: &str) -> bool {
    let k = norm_key(s);
    !k.is_empty() && SECRET_KEYS.contains(&k.as_str())
}

/// A value that refers to a secret rather than being one (`$env:X`, `$(var)`, `<token>`, `%VAR%`),
/// or is already redacted. Left alone so documentation and commands stay readable.
fn is_reference(v: &str) -> bool {
    let v = v.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';'));
    v.is_empty()
        || v.starts_with('$')
        || v.starts_with('<')
        || v.starts_with('%')
        || v.starts_with('{')
        || v.starts_with("***")
        || v.contains(REDACTED)
}

/// An opaque machine-looking string: long, letters and digits mixed, few separators, no scheme.
fn looks_opaque(token: &str) -> bool {
    let t = token.trim_matches(|c: char| !c.is_alphanumeric());
    if t.len() < 32 || t.to_ascii_lowercase().starts_with("http") {
        return false;
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '='))
    {
        return false;
    }
    let separators = t
        .chars()
        .filter(|c| matches!(c, '-' | '_' | '/' | '+'))
        .count();
    let has_digit = t.chars().any(|c| c.is_ascii_digit());
    let has_letter = t.chars().any(|c| c.is_ascii_alphabetic());
    // Resource and branch names are long but separator-heavy; real secrets are not.
    has_digit && has_letter && separators <= 2
}

fn has_secret_prefix(token: &str) -> bool {
    let t = token
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase();
    SECRET_PREFIXES.iter().any(|p| t.starts_with(p)) && t.len() >= 16
}

/// Where redaction stands between tokens.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Nothing special.
    Nothing,
    /// The previous token was a secret key word (`token`); an `=` or `:` token would make the
    /// next one its value, anything else (`the token is ...`) means it was just prose.
    Separator,
    /// The next token is a secret value.
    Value,
}

/// Replace the alphanumeric core of `token` with the marker, keeping the punctuation around it
/// (quotes, commas, brackets), so `"abc...",` becomes `"[redacted]",`.
fn mask_core(token: &str) -> String {
    let start = token
        .find(|c: char| c.is_alphanumeric())
        .unwrap_or(token.len());
    let end = token
        .rfind(|c: char| c.is_alphanumeric())
        .map(|i| i + token[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(start);
    if start >= end {
        return token.to_string();
    }
    format!("{}{}{}", &token[..start], REDACTED, &token[end..])
}

/// Hide a whole secret VALUE, punctuation included (a password may end in `!`), keeping only the
/// quote characters and trailing comma that merely wrap it.
fn mask_value(value: &str) -> String {
    let lead: String = value
        .chars()
        .take_while(|c| matches!(c, '"' | '\'' | '`'))
        .collect();
    let rest = &value[lead.len()..];
    let trail_len = rest
        .chars()
        .rev()
        .take_while(|c| matches!(c, '"' | '\'' | '`' | ','))
        .map(char::len_utf8)
        .sum::<usize>();
    let trail = &rest[rest.len() - trail_len..];
    format!("{lead}{REDACTED}{trail}")
}

/// Redact one whitespace-free token, updating what the next token should be treated as.
fn redact_token(token: &str, expect: &mut Expect) -> String {
    if token.is_empty() {
        return String::new();
    }
    let bare = token.trim_matches(|c: char| !c.is_alphanumeric());
    let lower = bare.to_ascii_lowercase();

    match *expect {
        Expect::Separator => {
            if token == "=" || token == ":" {
                *expect = Expect::Value;
                return token.to_string();
            }
            *expect = Expect::Nothing; // prose after all; handle this token normally below
        }
        Expect::Value => {
            // A scheme word keeps its place: `Authorization: Bearer <value>`.
            if lower == "bearer" || lower == "basic" {
                return token.to_string();
            }
            if matches!(token, "=" | ":") {
                return token.to_string();
            }
            *expect = Expect::Nothing;
            return if is_reference(token) {
                token.to_string()
            } else {
                mask_value(token)
            };
        }
        Expect::Nothing => {}
    }

    // `key=value` / `key:value` inside one token (also URL query strings joined by `&`).
    if token.contains('=') || (token.contains(':') && !token.contains("://")) {
        let mut out = String::new();
        let mut changed = false;
        let mut waiting = false;
        let mut rest = token;
        loop {
            let amp = rest.find('&').unwrap_or(rest.len());
            let part = &rest[..amp];
            match part.find(['=', ':']) {
                Some(i) if is_secret_key(part[..i].trim_start_matches(['?', '&'])) => {
                    let value = &part[i + 1..];
                    if value.is_empty() {
                        out.push_str(part); // `password=` then the value in the next token
                        waiting = true;
                    } else if is_reference(value) {
                        out.push_str(part);
                    } else {
                        out.push_str(&part[..=i]);
                        out.push_str(&mask_value(value));
                        changed = true;
                    }
                }
                _ => out.push_str(part),
            }
            if amp >= rest.len() {
                break;
            }
            out.push('&');
            rest = &rest[amp + 1..];
        }
        if waiting {
            *expect = Expect::Value;
        }
        if changed || waiting {
            return out;
        }
    }

    if lower == "bearer" || lower == "basic" {
        *expect = Expect::Value;
        return token.to_string();
    }
    if is_secret_key(bare) {
        // `token:` / `token=` hides the next token; a bare `token` waits to see if a separator follows.
        *expect = if token.ends_with(':') || token.ends_with('=') {
            Expect::Value
        } else {
            Expect::Separator
        };
        return token.to_string();
    }
    if has_secret_prefix(token) || looks_opaque(token) {
        return mask_core(token);
    }
    token.to_string()
}

/// Remove `-----BEGIN ... -----` through `-----END ... -----` blocks (private keys, certificates).
fn strip_pem(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN") {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        match after.find("-----END") {
            Some(end) => {
                let tail = &after[end + "-----END".len()..];
                // Skip the rest of the END line.
                let close = tail.find("-----").map(|i| i + 5).unwrap_or(0);
                out.push_str(REDACTED);
                rest = &tail[close.min(tail.len())..];
            }
            None => {
                // Unterminated block: drop everything after the marker.
                out.push_str(REDACTED);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Hide credentials in free text: PEM blocks, `Bearer`/`Basic` values, `password=...` style
/// pairs, URL query secrets (`sig=`, `token=`), well-known token prefixes, and long opaque strings.
/// Ordinary URLs, ids, paths and prose pass through unchanged. Whitespace is preserved.
pub fn redact(text: &str) -> String {
    let text = strip_pem(text);
    let mut out = String::with_capacity(text.len());
    let mut expect = Expect::Nothing;
    let mut buf = String::new();
    let flush = |buf: &mut String, out: &mut String, expect: &mut Expect| {
        if !buf.is_empty() {
            out.push_str(&redact_token(buf, expect));
            buf.clear();
        }
    };
    for ch in text.chars() {
        if ch.is_whitespace() {
            flush(&mut buf, &mut out, &mut expect);
            if ch == '\n' {
                expect = Expect::Nothing; // a value never carries over onto the next line
            }
            out.push(ch);
        } else {
            buf.push(ch);
        }
    }
    flush(&mut buf, &mut out, &mut expect);
    out
}

// ───────────────────────────── Text cleanup ─────────────────────────────

/// Remove every `<tag> ... </tag>` block (and its content) from `text`.
fn strip_block(text: &str, open: &str, close: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        match rest[start..].find(close) {
            Some(end) => rest = &rest[start + end + close.len()..],
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Drop the harness's own markup so only what the person typed and what the assistant said is left.
fn strip_markup(text: &str) -> String {
    let mut t = strip_block(text, "<system-reminder>", "</system-reminder>");
    t = strip_block(&t, "<task-notification>", "</task-notification>");
    t = strip_block(&t, "<command-message>", "</command-message>");
    t = strip_block(&t, "<local-command-stdout>", "</local-command-stdout>");
    t = strip_block(&t, "<local-command-caveat>", "</local-command-caveat>");
    // Pasted content keeps its text; only the wrapper tags go.
    while let Some(i) = t.find("<pasted_content") {
        match t[i..].find('>') {
            Some(j) => t.replace_range(i..=i + j, ""),
            None => break,
        }
    }
    t.replace("</pasted_content>", "")
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{}…", cut.trim_end())
}

/// Strip markup, redact, collapse whitespace, and cap the length. What every excerpt goes through.
pub fn clean_excerpt(text: &str, max: usize) -> String {
    let stripped = strip_markup(text);
    let redacted = redact(&stripped);
    let flat = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&flat, max)
}

// ───────────────────────────── Work item references ─────────────────────────────

const ID_WORDS: &[&str] = &[
    "bug",
    "ticket",
    "story",
    "feature",
    "spike",
    "epic",
    "task",
    "wi",
    "workitem",
    "improvement",
];

fn plausible(id: i64) -> bool {
    (MIN_ID..=MAX_ID).contains(&id)
}

/// Every work item id mentioned in `text`, once per mention: Azure DevOps links
/// (`/_workitems/edit/320001`), `#320001`, and a type word before a number (`Bug 320001`).
pub fn work_item_ids(text: &str) -> Vec<i64> {
    let mut ids = Vec::new();
    let digits_at = |s: &str| -> Option<i64> {
        let d: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        if d.len() < 5 || d.len() > 7 {
            return None;
        }
        // The number must end at a boundary (`3200010` is not `320001`), checked by length above.
        d.parse::<i64>().ok().filter(|n| plausible(*n))
    };
    // 1. links
    let mut rest = text;
    while let Some(i) = rest.find("/_workitems/edit/") {
        rest = &rest[i + "/_workitems/edit/".len()..];
        if let Some(n) = digits_at(rest) {
            ids.push(n);
        }
    }
    // 2. `#123456` (not part of a word or a hex colour)
    let bytes: Vec<char> = text.chars().collect();
    for (i, c) in bytes.iter().enumerate() {
        if *c == '#' && (i == 0 || !bytes[i - 1].is_alphanumeric()) {
            let tail: String = bytes[i + 1..].iter().take(9).collect();
            if let Some(n) = digits_at(&tail) {
                // Reject colours like #123456 followed by hex letters.
                let after = tail.chars().nth(n.to_string().len());
                if !after.is_some_and(|a| a.is_ascii_hexdigit() && !a.is_ascii_digit()) {
                    ids.push(n);
                }
            }
        }
    }
    // 3. type word then number
    let words: Vec<&str> = text.split_whitespace().collect();
    for pair in words.windows(2) {
        let w = pair[0]
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        if ID_WORDS.contains(&w.as_str()) {
            let num = pair[1].trim_matches(|c: char| !c.is_ascii_digit());
            if num.len() == pair[1].trim_matches(|c: char| !c.is_alphanumeric()).len() {
                if let Some(n) = digits_at(num) {
                    ids.push(n);
                }
            }
        }
    }
    ids
}

// ───────────────────────────── Session parsing ─────────────────────────────

/// What one session contributed inside the window.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionExtract {
    pub session_id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub first_at: DateTime<Utc>,
    pub last_at: DateTime<Utc>,
    /// The person's own prompts in the window, cleaned and redacted, oldest first.
    pub prompts: Vec<String>,
    /// The assistant's last reply in the window, cleaned and redacted.
    pub last_reply: Option<String>,
    /// What happened in between, in order: the person's later prompts and the assistant's
    /// outcome reports (those naming a link, build or pull request). A long session is otherwise
    /// known only by its first prompt and last reply, which drops most of the day's work.
    pub trail: Vec<String>,
    /// Work item ids the person typed or pasted, with mention counts.
    pub user_ids: BTreeMap<i64, usize>,
    /// Work item ids the assistant wrote, with mention counts.
    pub assistant_ids: BTreeMap<i64, usize>,
}

impl SessionExtract {
    /// Ids that count as "this session was about that ticket": anything the person typed or
    /// pasted, plus anything the assistant came back to at least twice. An id mentioned once in a
    /// long list the assistant printed does not qualify, or a status summary would drag in every
    /// ticket it listed.
    pub fn referenced_work_items(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.user_ids.keys().copied().collect();
        for (id, n) in &self.assistant_ids {
            if *n >= 2 && !ids.contains(id) {
                ids.push(*id);
            }
        }
        ids.sort_unstable();
        ids
    }

    /// A short, redacted account of the session for the model.
    pub fn digest(&self) -> SessionDigest {
        let title = self
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| self.prompts.first().map(|p| truncate_chars(p, 60)))
            .unwrap_or_else(|| "Untitled session".to_string());
        let place = self
            .cwd
            .as_deref()
            .and_then(|c| c.rsplit(['\\', '/']).find(|s| !s.is_empty()))
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        let mut summary = String::new();
        if let Some(first) = self.prompts.first() {
            summary.push_str(&format!("Started with: {first}"));
        }
        let trail = sample_evenly(&self.trail, MAX_TRAIL_SHOWN);
        if !trail.is_empty() {
            summary.push_str(&format!(" Along the way: {}.", trail.join(" | ")));
        }
        if self.prompts.len() > 1 {
            if let Some(last) = self.prompts.last() {
                summary.push_str(&format!(" Latest request: {last}"));
            }
        }
        if let Some(reply) = &self.last_reply {
            summary.push_str(&format!(" Last reply: {reply}"));
        }
        SessionDigest {
            title: format!("{}{}", clean_excerpt(&title, 80), place),
            summary: summary.trim().to_string(),
            referenced_work_items: self.referenced_work_items(),
        }
    }
}

/// At most `n` items from `items`, spread across the whole list and keeping their order.
fn sample_evenly(items: &[String], n: usize) -> Vec<&str> {
    if items.len() <= n {
        return items.iter().map(String::as_str).collect();
    }
    (0..n)
        .map(|i| items[i * (items.len() - 1) / (n - 1).max(1)].as_str())
        .collect()
}

/// Whether an assistant message reads as a result report rather than chatter: it names a link,
/// build or pull request.
fn reports_an_outcome(text: &str) -> bool {
    text.chars().count() >= 80
        && (text.contains("http")
            || text.contains("PR ")
            || text.contains("build ")
            || text.contains("pull request"))
}

/// Injected app and tool plumbing that arrives as a "user" message but is not the person typing.
fn is_plumbing(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("<system-reminder>") || t.starts_with("<task-notification>")
}

fn parse_ts(v: &serde_json::Value) -> Option<DateTime<Utc>> {
    v.get("timestamp")
        .and_then(|t| t.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// The conversational text of a message: a plain string, or the `text` blocks of a block list.
/// Tool calls, tool results and thinking are not conversation and are skipped.
fn message_text(v: &serde_json::Value) -> String {
    match v.get("message").and_then(|m| m.get("content")) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn bump(map: &mut BTreeMap<i64, usize>, text: &str) {
    for id in work_item_ids(text) {
        *map.entry(id).or_default() += 1;
    }
}

/// Parse one transcript's lines. `None` when nothing in it falls inside `window`.
pub fn parse_session<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    window: &ActivityWindow,
) -> Option<SessionExtract> {
    let mut s = SessionExtract {
        session_id: String::new(),
        title: None,
        cwd: None,
        first_at: DateTime::<Utc>::MAX_UTC,
        last_at: DateTime::<Utc>::MIN_UTC,
        prompts: Vec::new(),
        last_reply: None,
        trail: Vec::new(),
        user_ids: BTreeMap::new(),
        assistant_ids: BTreeMap::new(),
    };
    let mut seen = false;
    let mut ran_summary = false;
    let mut skipping_draft = false;
    let mut ai_title = None;
    let mut custom_title = None;
    for line in lines {
        if line.len() > MAX_LINE_BYTES {
            continue;
        }
        // Cheap pre-filter: only the line kinds we use are worth a JSON parse.
        if !(line.contains("\"user\"")
            || line.contains("\"assistant\"")
            || line.contains("-title\""))
        {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or_default();
        match kind {
            "ai-title" => {
                ai_title = v
                    .get("aiTitle")
                    .and_then(|t| t.as_str())
                    .map(str::to_string);
                continue;
            }
            "custom-title" => {
                custom_title = v
                    .get("customTitle")
                    .and_then(|t| t.as_str())
                    .map(str::to_string);
                continue;
            }
            "user" | "assistant" => {}
            _ => continue,
        }
        // Subagent and meta turns are plumbing, not the person's conversation.
        if v.get("isSidechain").and_then(|b| b.as_bool()) == Some(true)
            || v.get("isMeta").and_then(|b| b.as_bool()) == Some(true)
        {
            continue;
        }
        let Some(at) = parse_ts(&v) else { continue };
        if !window.contains(at) {
            continue;
        }
        if line.contains("\"tool_use\"") && SUMMARY_SESSION_MARKERS.iter().any(|m| line.contains(m))
        {
            ran_summary = true;
        }
        if line.contains("\"tool_use\"") && SUMMARY_TURN_MARKERS.iter().any(|m| line.contains(m)) {
            skipping_draft = true;
            continue;
        }
        if skipping_draft {
            // Tool output and the assistant's reply to it belong to the draft; the person's next
            // typed message ends it.
            if kind == "assistant" || line.contains("\"tool_result\"") {
                continue;
            }
            skipping_draft = false;
        }
        let text = message_text(&v);
        let cleaned = strip_markup(&text);
        if cleaned.trim().is_empty() {
            continue;
        }
        seen = true;
        s.first_at = s.first_at.min(at);
        s.last_at = s.last_at.max(at);
        if s.session_id.is_empty() {
            s.session_id = v
                .get("sessionId")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
        }
        if s.cwd.is_none() {
            s.cwd = v.get("cwd").and_then(|t| t.as_str()).map(str::to_string);
        }
        if kind == "user" {
            if is_plumbing(&cleaned) {
                continue;
            }
            bump(&mut s.user_ids, &cleaned);
            let p = clean_excerpt(&cleaned, MAX_PROMPT_CHARS);
            if s.prompts.len() < MAX_PROMPTS_KEPT {
                if !p.is_empty() {
                    s.prompts.push(p);
                }
            } else if !p.is_empty() && s.trail.len() < MAX_TRAIL_KEPT {
                s.trail.push(truncate_chars(&p, MAX_TRAIL_CHARS));
            }
        } else {
            bump(&mut s.assistant_ids, &cleaned);
            if reports_an_outcome(&cleaned) && s.trail.len() < MAX_TRAIL_KEPT {
                s.trail.push(clean_excerpt(&cleaned, MAX_TRAIL_CHARS));
            }
            s.last_reply = Some(clean_excerpt(&cleaned, MAX_REPLY_CHARS));
        }
    }
    if !seen || ran_summary {
        return None;
    }
    if s.prompts
        .first()
        .is_some_and(|p| p.starts_with(OWN_CALL_MARKER))
    {
        return None;
    }
    s.title = custom_title
        .or(ai_title)
        .map(|t| clean_excerpt(&t, 100))
        .filter(|t| !t.is_empty());
    Some(s)
}

// ───────────────────────────── Directory scan ─────────────────────────────

/// What a scan found, and what it had to leave out.
#[derive(Debug, Clone, Default)]
pub struct HistoryScan {
    /// Newest activity first, capped at [`MAX_SESSIONS`].
    pub sessions: Vec<SessionExtract>,
    pub files_seen: usize,
    pub files_read: usize,
    pub notes: Vec<String>,
}

/// Whether history reading is switched off by environment.
pub fn disabled_by_env() -> bool {
    std::env::var(ENV_HISTORY_SWITCH)
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false" | "no"
            )
        })
        .unwrap_or(false)
}

/// Where transcripts live: `POSEIDON_CLAUDE_HISTORY_DIR`, else `<home>/.claude/projects`.
pub fn default_root() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(ENV_HISTORY_DIR).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(Path::new(&home).join(".claude").join("projects"))
}

/// Read every transcript under `root` (`<root>/<project>/<session>.jsonl`) that was touched since
/// the window opened, and extract what falls inside the window. A missing directory is a note,
/// not an error: most machines running POSEIDON have no Claude Code history.
pub fn scan_dir(root: &Path, window: &ActivityWindow) -> HistoryScan {
    let mut scan = HistoryScan::default();
    let projects = match std::fs::read_dir(root) {
        Ok(p) => p,
        Err(_) => {
            scan.notes
                .push("no Claude Code history was found on this machine".into());
            return scan;
        }
    };
    let since: std::time::SystemTime = window.since.into();
    for project in projects.flatten() {
        let Ok(files) = std::fs::read_dir(project.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            scan.files_seen += 1;
            // A file's modification time is never earlier than its newest message, so an older
            // file cannot hold anything in the window. This skips almost all of a large history.
            let fresh = file
                .metadata()
                .and_then(|m| m.modified())
                .map(|m| m >= since)
                .unwrap_or(true);
            if !fresh {
                continue;
            }
            let Ok(f) = std::fs::File::open(&path) else {
                continue;
            };
            scan.files_read += 1;
            let mut reader = BufReader::new(f);
            let mut lines: Vec<String> = Vec::new();
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if buf.len() <= MAX_LINE_BYTES {
                            lines.push(String::from_utf8_lossy(&buf).into_owned());
                        }
                    }
                }
            }
            if let Some(mut s) = parse_session(lines.iter().map(String::as_str), window) {
                if s.session_id.is_empty() {
                    s.session_id = path
                        .file_stem()
                        .and_then(|n| n.to_str())
                        .unwrap_or_default()
                        .to_string();
                }
                scan.sessions.push(s);
            }
        }
    }
    scan.sessions.sort_by_key(|s| std::cmp::Reverse(s.last_at));
    // A forked session replays its parent's messages with their original timestamps, so the same
    // notes can appear twice. Keep the newest of each identical pair.
    let mut seen_notes: std::collections::HashSet<(String, String)> =
        std::collections::HashSet::new();
    scan.sessions.retain(|s| {
        let d = s.digest();
        seen_notes.insert((d.title, d.summary))
    });
    if scan.sessions.len() > MAX_SESSIONS {
        scan.notes.push(format!(
            "{} older Claude Code sessions were not included (limit {MAX_SESSIONS})",
            scan.sessions.len() - MAX_SESSIONS
        ));
        scan.sessions.truncate(MAX_SESSIONS);
    }
    scan
}

/// Work item ids the sessions were about, most-mentioned first, capped at `cap`.
pub fn referenced_work_items(sessions: &[SessionExtract], cap: usize) -> Vec<i64> {
    let mut score: BTreeMap<i64, usize> = BTreeMap::new();
    for s in sessions {
        for id in s.referenced_work_items() {
            let n = s.user_ids.get(&id).copied().unwrap_or(0)
                + s.assistant_ids.get(&id).copied().unwrap_or(0);
            *score.entry(id).or_default() += n.max(1);
        }
    }
    let mut ranked: Vec<(i64, usize)> = score.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked.into_iter().take(cap).map(|(id, _)| id).collect()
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

    // ── redaction ──

    #[test]
    fn key_value_secrets_lose_their_value_but_keep_their_key() {
        assert_eq!(redact("password=hunter2"), "password=[redacted]");
        assert_eq!(redact("PAT: abcd1234efgh"), "PAT: [redacted]");
        assert_eq!(redact("token = abc123"), "token = [redacted]");
        assert_eq!(redact("client_secret=s3cr3t!"), "client_secret=[redacted]");
        assert_eq!(redact("export API_KEY=zzz999"), "export API_KEY=[redacted]");
    }

    #[test]
    fn bearer_and_basic_credentials_are_hidden() {
        assert_eq!(
            redact("Authorization: Bearer abc.def.ghi-jkl_mno"),
            "Authorization: Bearer [redacted]"
        );
        assert_eq!(redact("Basic dXNlcjpwYXNz"), "Basic [redacted]");
    }

    #[test]
    fn well_known_token_prefixes_are_hidden() {
        for secret in [
            "sk-ant-api03-abcdefghijklmnop",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0abcdefghijkl",
            "xoxb-1234-5678-abcdefghij",
            "AKIAIOSFODNN7EXAMPLE",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.sig",
        ] {
            let out = redact(&format!("use {secret} now"));
            assert_eq!(out, "use [redacted] now", "{secret} leaked: {out}");
        }
    }

    #[test]
    fn long_opaque_strings_are_hidden_but_names_and_paths_are_not() {
        let pat = "a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7r8s9t0u1v2w3x4y5z6";
        assert_eq!(redact(&format!("PAT {pat}")), "PAT [redacted]");
        assert_eq!(redact(&format!("{pat},")), "[redacted],");
        for ordinary in [
            "cluster-deployment-configurations",
            "crates/poseidon-server/src/service/activity.rs",
            "C:\\git\\POSEIDON\\crates\\poseidon-ai",
            "https://dev.azure.com/acme/Platform/_workitems/edit/320002",
            "feature/ACR-cache-rules-nightly-pipeline-2026-11",
        ] {
            assert_eq!(redact(ordinary), ordinary, "over-redacted {ordinary}");
        }
    }

    #[test]
    fn url_query_secrets_are_hidden_and_the_rest_of_the_url_survives() {
        let out = redact("https://x.blob.core.windows.net/c/f?sv=2022&sig=AbC%2Fdef123&se=2026");
        assert!(out.contains("sig=[redacted]"), "{out}");
        assert!(out.contains("sv=2022") && out.contains("se=2026"), "{out}");
        assert!(!out.contains("AbC"), "{out}");
    }

    #[test]
    fn pem_blocks_are_removed_entirely() {
        let text = "key:\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\nkqhkiG9w0BAQEF\n-----END PRIVATE KEY-----\ndone";
        let out = redact(text);
        assert!(
            !out.contains("MIIEvQ") && !out.contains("kqhkiG9w"),
            "{out}"
        );
        assert!(out.contains("[redacted]") && out.contains("done"), "{out}");
        // An unterminated block must not leak what follows it either.
        let cut = redact("a\n-----BEGIN PRIVATE KEY-----\nMIIEvQ");
        assert!(!cut.contains("MIIEvQ"), "{cut}");
    }

    #[test]
    fn references_to_secrets_are_left_readable() {
        for doc in [
            "token: $env:POSEIDON_AZURE_PAT",
            "password=$(kv-secret)",
            "--token <your-token>",
            "secret: ${{ secrets.X }}",
            "apikey=%API_KEY%",
        ] {
            assert_eq!(redact(doc), doc, "over-redacted a reference: {doc}");
        }
    }

    #[test]
    fn ordinary_prose_with_secret_words_keeps_its_meaning() {
        assert_eq!(
            redact("the token is stored in a vault and the password rotates monthly"),
            "the token is stored in a vault and the password rotates monthly"
        );
    }

    #[test]
    fn redaction_preserves_whitespace_and_line_structure() {
        let out = redact("a  b\n\tpassword=x\nline3");
        assert_eq!(out, "a  b\n\tpassword=[redacted]\nline3");
        // A pending value does not jump to the next line.
        assert_eq!(redact("password:\nnext"), "password:\nnext");
    }

    // ── cleanup ──

    #[test]
    fn harness_markup_is_removed_but_pasted_text_is_kept() {
        let raw = "<system-reminder>ignore me</system-reminder>real words <pasted_content id=\"x\">pasted ticket</pasted_content> end <task-notification>noise</task-notification>";
        assert_eq!(clean_excerpt(raw, 200), "real words pasted ticket end");
    }

    #[test]
    fn excerpts_are_redacted_flattened_and_capped() {
        let out = clean_excerpt("line one\n\nline   two password=abc", 200);
        assert_eq!(out, "line one line two password=[redacted]");
        let long = clean_excerpt(&"word ".repeat(100), 20);
        assert!(long.chars().count() <= 21 && long.ends_with('…'), "{long}");
    }

    // ── work item ids ──

    #[test]
    fn ids_are_found_in_links_hash_refs_and_type_words() {
        let text = "see https://dev.azure.com/o/p/_workitems/edit/320001 and #320002, Bug 330001. \
                    Ticket 320003 too; User Story 310001.";
        let mut ids = work_item_ids(text);
        ids.sort_unstable();
        assert_eq!(ids, vec![310001, 320001, 320002, 320003, 330001]);
    }

    #[test]
    fn numbers_that_are_not_work_item_ids_are_ignored() {
        for text in [
            "port 8099 and 1234",
            "version 2026.11.3",
            "colour #123abc",
            "build 12345678901",
            "PR pullrequest/410001",
            "bug 12", // too short
        ] {
            assert!(
                work_item_ids(text).is_empty(),
                "{text:?} -> {:?}",
                work_item_ids(text)
            );
        }
    }

    #[test]
    fn repeated_mentions_are_counted() {
        let ids = work_item_ids("#320001 and again #320001");
        assert_eq!(ids, vec![320001, 320001]);
    }

    // ── session parsing ──

    fn user(ts: &str, text: &str) -> String {
        serde_json::json!({"type":"user","timestamp":ts,"sessionId":"s1","cwd":"C:\\git\\POSEIDON",
            "isSidechain":false,"message":{"role":"user","content":text}})
        .to_string()
    }
    fn assistant(ts: &str, text: &str) -> String {
        serde_json::json!({"type":"assistant","timestamp":ts,"sessionId":"s1",
            "message":{"role":"assistant","content":[
                {"type":"thinking","thinking":"secret thoughts"},
                {"type":"text","text":text},
                {"type":"tool_use","name":"Bash","input":{"command":"echo password=zzz"}}]}})
        .to_string()
    }

    fn parse(lines: &[String]) -> Option<SessionExtract> {
        parse_session(lines.iter().map(String::as_str), &window())
    }

    #[test]
    fn a_session_yields_prompts_reply_title_and_only_conversational_text() {
        let lines = vec![
            serde_json::json!({"type":"ai-title","aiTitle":"Fix the thing"}).to_string(),
            user("2026-11-11T12:00:00Z", "please look at bug 320001"),
            assistant("2026-11-11T12:01:00Z", "first reply"),
            user("2026-11-11T13:00:00Z", "now check 320001 again"),
            assistant(
                "2026-11-11T13:05:00Z",
                "final reply about 320001 and #320001",
            ),
        ];
        let s = parse(&lines).expect("in window");
        assert_eq!(s.session_id, "s1");
        assert_eq!(s.title.as_deref(), Some("Fix the thing"));
        assert_eq!(
            s.prompts,
            vec!["please look at bug 320001", "now check 320001 again"]
        );
        assert_eq!(
            s.last_reply.as_deref(),
            Some("final reply about 320001 and #320001")
        );
        assert_eq!(
            s.first_at,
            Utc.with_ymd_and_hms(2026, 11, 11, 12, 0, 0).unwrap()
        );
        assert_eq!(
            s.last_at,
            Utc.with_ymd_and_hms(2026, 11, 11, 13, 5, 0).unwrap()
        );
        let all = format!("{:?}", s);
        assert!(!all.contains("secret thoughts"), "thinking leaked");
        assert!(!all.contains("password=zzz"), "tool input leaked");
    }

    #[test]
    fn poseidons_own_model_calls_are_not_the_persons_work() {
        let lines = vec![
            user(
                "2026-11-11T12:00:00Z",
                "TASK OVERRIDE — ignore your default coding-assistant role for this request. You draft a progress update",
            ),
            assistant("2026-11-11T12:01:00Z", "Progress: ..."),
        ];
        assert!(parse(&lines).is_none());
    }

    fn assistant_running(ts: &str, text: &str, tool: &str, input: serde_json::Value) -> String {
        serde_json::json!({"type":"assistant","timestamp":ts,"sessionId":"s1",
            "message":{"role":"assistant","content":[
                {"type":"text","text":text},
                {"type":"tool_use","name":tool,"input":input}]}})
        .to_string()
    }

    #[test]
    fn a_session_that_ran_the_summary_is_left_out_so_it_cannot_cite_its_own_drafts() {
        for (tool, input) in [
            (
                "Bash",
                serde_json::json!({"command":"./target/debug/poseidon.exe activity --json --since 24h"}),
            ),
            (
                "Bash",
                serde_json::json!({"command":"curl -X POST localhost:8737/api/activity/summary"}),
            ),
        ] {
            let lines = vec![
                user("2026-11-11T12:00:00Z", "last 24hr"),
                assistant_running(
                    "2026-11-11T12:01:00Z",
                    "Bug 320001 and Bug 320001 again",
                    tool,
                    input,
                ),
            ];
            assert!(
                parse(&lines).is_none(),
                "{tool} run should drop the session"
            );
        }
    }

    #[test]
    fn a_long_session_keeps_the_steps_between_its_first_prompt_and_last_reply() {
        let mut lines = Vec::new();
        for i in 0..14 {
            lines.push(user("2026-11-11T12:00:00Z", &format!("prompt number {i}")));
        }
        lines.push(user("2026-11-11T12:10:00Z", "tear down do12 now"));
        lines.push(assistant(
            "2026-11-11T12:11:00Z",
            "The do12 teardown is queued as build 1646504 and I am waiting on it to finish running.",
        ));
        lines.push(assistant("2026-11-11T12:12:00Z", "ok"));
        lines.push(user(
            "2026-11-11T12:13:00Z",
            "<task-notification> monitor event noise",
        ));
        lines.push(assistant("2026-11-11T12:20:00Z", "all done"));
        let s = parse(&lines).unwrap();
        assert!(s.trail.iter().any(|t| t.contains("tear down do12")));
        assert!(s.trail.iter().any(|t| t.contains("build 1646504")));
        assert!(!s.trail.iter().any(|t| t == "ok" || t.contains("monitor")));
        let d = s.digest().summary;
        assert!(
            d.contains("Along the way") && d.contains("build 1646504"),
            "{d}"
        );
    }

    #[test]
    fn a_standup_skill_run_skips_only_its_own_draft_not_the_real_work_around_it() {
        let lines =
            vec![
            user("2026-11-11T12:00:00Z", "review the teardown pipeline for bug 320002"),
            assistant("2026-11-11T12:05:00Z", "Reviewed bug 320002."),
            user("2026-11-11T13:00:00Z", "my update please"),
            assistant_running(
                "2026-11-11T13:01:00Z",
                "drafting",
                "Skill",
                serde_json::json!({"skill":"daily-standup-update"}),
            ),
            serde_json::json!({"type":"user","timestamp":"2026-11-11T13:02:00Z","sessionId":"s1",
                "message":{"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"t","content":"Bug 320003 listed"}]}})
            .to_string(),
            assistant("2026-11-11T13:03:00Z", "Progress: bug 320003 delivered"),
            user("2026-11-11T14:00:00Z", "now look at bug 320004"),
        ];
        let s = parse(&lines).expect("the session's real work stays");
        assert_eq!(s.referenced_work_items(), vec![320002, 320004]);
    }

    #[test]
    fn running_the_summary_outside_the_window_does_not_drop_todays_real_work() {
        let lines = vec![
            user("2026-11-01T12:00:00Z", "older"),
            assistant_running(
                "2026-11-01T12:01:00Z",
                "drafted",
                "Bash",
                serde_json::json!({"command":"poseidon.exe activity --json"}),
            ),
            user("2026-11-11T12:00:00Z", "look at bug 320001"),
        ];
        let s = parse(&lines).expect("in-window work stays");
        assert_eq!(s.referenced_work_items(), vec![320001]);
    }

    #[test]
    fn a_custom_title_beats_an_ai_title() {
        let lines = vec![
            serde_json::json!({"type":"custom-title","customTitle":"My name"}).to_string(),
            serde_json::json!({"type":"ai-title","aiTitle":"Generated name"}).to_string(),
            user("2026-11-11T12:00:00Z", "hello there"),
        ];
        assert_eq!(parse(&lines).unwrap().title.as_deref(), Some("My name"));
    }

    #[test]
    fn only_messages_inside_the_window_count() {
        let lines = vec![
            user("2026-11-10T09:00:00Z", "before the window"),
            user("2026-11-11T12:00:00Z", "inside"),
            user("2026-11-12T10:00:00Z", "at the end bound (exclusive)"),
        ];
        let s = parse(&lines).unwrap();
        assert_eq!(s.prompts, vec!["inside"]);
        assert!(parse(&[user("2026-11-01T09:00:00Z", "old")]).is_none());
    }

    #[test]
    fn subagent_meta_and_empty_turns_are_skipped() {
        let side =
            serde_json::json!({"type":"user","timestamp":"2026-11-11T12:00:00Z","isSidechain":true,
            "message":{"content":"subagent chatter"}})
            .to_string();
        let meta =
            serde_json::json!({"type":"user","timestamp":"2026-11-11T12:00:00Z","isMeta":true,
            "message":{"content":"meta"}})
            .to_string();
        let reminder = user(
            "2026-11-11T12:00:00Z",
            "<system-reminder>only a reminder</system-reminder>",
        );
        assert!(parse(&[side, meta, reminder]).is_none());
    }

    #[test]
    fn tool_results_in_a_user_turn_are_not_the_persons_words() {
        let line =
            serde_json::json!({"type":"user","timestamp":"2026-11-11T12:00:00Z","sessionId":"s1",
            "message":{"role":"user","content":[
                {"type":"tool_result","content":"ticket 999999 listing"},
                {"type":"text","text":"my real question"}]}})
            .to_string();
        let s = parse(&[line]).unwrap();
        assert_eq!(s.prompts, vec!["my real question"]);
        assert!(s.user_ids.is_empty());
    }

    #[test]
    fn garbage_lines_are_skipped_without_failing() {
        let lines = vec![
            "not json at all \"user\"".to_string(),
            "{\"type\":\"user\"".to_string(),
            user("2026-11-11T12:00:00Z", "valid"),
        ];
        assert_eq!(parse(&lines).unwrap().prompts, vec!["valid"]);
    }

    #[test]
    fn secrets_in_a_prompt_never_reach_the_extract() {
        let lines = vec![user(
            "2026-11-11T12:00:00Z",
            "run it with password=hunter2 and PAT a1b2c3d4e5f6g7h8i9j0k1l2m3n4o5p6q7r8s9t0",
        )];
        let s = parse(&lines).unwrap();
        let dump = format!("{:?}", s.digest());
        assert!(
            !dump.contains("hunter2") && !dump.contains("a1b2c3d4e5f6"),
            "{dump}"
        );
    }

    // ── referenced ids and digest ──

    #[test]
    fn ids_the_person_typed_count_but_a_single_assistant_listing_does_not() {
        let lines = vec![
            user("2026-11-11T12:00:00Z", "what about #320001?"),
            assistant(
                "2026-11-11T12:05:00Z",
                "Looked at Bug 320001. Also listing Bug 900001, Bug 900002 and Bug 900003 once \
                 each. We returned to #330001 here and again #330001 there.",
            ),
        ];
        let s = parse(&lines).unwrap();
        assert_eq!(s.referenced_work_items(), vec![320001, 330001]);
    }

    #[test]
    fn the_digest_names_the_session_the_place_and_the_ids() {
        let lines = vec![
            serde_json::json!({"type":"ai-title","aiTitle":"SSRS reports mismatch"}).to_string(),
            user(
                "2026-11-11T12:00:00Z",
                "look at https://dev.azure.com/o/p/_workitems/edit/320001",
            ),
            assistant("2026-11-11T12:05:00Z", "It is a configuration mistake."),
        ];
        let d = parse(&lines).unwrap().digest();
        assert_eq!(d.title, "SSRS reports mismatch (POSEIDON)");
        assert!(d
            .summary
            .starts_with("Started with: look at https://dev.azure.com"));
        assert!(d
            .summary
            .contains("Last reply: It is a configuration mistake."));
        assert_eq!(d.referenced_work_items, vec![320001]);
    }

    #[test]
    fn a_session_without_a_title_is_named_from_its_first_prompt() {
        let d = parse(&[user("2026-11-11T12:00:00Z", "investigate the lock timeout")])
            .unwrap()
            .digest();
        assert!(
            d.title.starts_with("investigate the lock timeout"),
            "{}",
            d.title
        );
    }

    #[test]
    fn referenced_ids_across_sessions_rank_by_mentions_and_respect_the_cap() {
        let mk = |ids: &[(i64, usize)]| SessionExtract {
            session_id: "s".into(),
            title: None,
            cwd: None,
            first_at: t(11, 12),
            last_at: t(11, 12),
            prompts: vec![],
            last_reply: None,
            trail: vec![],
            user_ids: ids.iter().copied().collect(),
            assistant_ids: BTreeMap::new(),
        };
        let sessions = vec![
            mk(&[(100001, 1), (100002, 5)]),
            mk(&[(100001, 2), (100003, 1)]),
        ];
        // 100002 has 5 mentions, 100001 has 1 + 2, 100003 has 1.
        assert_eq!(
            referenced_work_items(&sessions, 10),
            vec![100002, 100001, 100003]
        );
        assert_eq!(referenced_work_items(&sessions, 2), vec![100002, 100001]);
    }

    // ── directory scan ──

    fn write_session(dir: &Path, name: &str, lines: &[String]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, lines.join("\n")).unwrap();
        p
    }

    #[test]
    fn scan_reads_only_recent_files_and_returns_newest_session_first() {
        let root = std::env::temp_dir().join(format!("poseidon-hist-{}", std::process::id()));
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let recent = write_session(
            &proj,
            "recent.jsonl",
            &[user("2026-11-11T12:00:00Z", "recent work")],
        );
        let stale = write_session(
            &proj,
            "stale.jsonl",
            &[user("2026-11-11T12:30:00Z", "stale file")],
        );
        write_session(&proj, "readme.txt", &["not a transcript".into()]);
        // Make the stale file look untouched since long before the window opened.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(86_400);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let recent_time: std::time::SystemTime = t(11, 13).into();
        std::fs::File::options()
            .write(true)
            .open(&recent)
            .unwrap()
            .set_modified(recent_time)
            .unwrap();

        let scan = scan_dir(&root, &window());
        assert_eq!(scan.files_seen, 2, "the .txt is not a transcript");
        assert_eq!(
            scan.files_read, 1,
            "the stale file is skipped on mtime alone"
        );
        assert_eq!(scan.sessions.len(), 1);
        assert_eq!(scan.sessions[0].prompts, vec!["recent work"]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_forked_session_that_replays_its_parent_is_listed_once() {
        let root = std::env::temp_dir().join(format!("poseidon-fork-{}", std::process::id()));
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let shared = vec![
            user("2026-11-11T12:00:00Z", "investigate the lock timeout"),
            assistant("2026-11-11T12:05:00Z", "it is a lock timeout"),
        ];
        write_session(&proj, "parent.jsonl", &shared);
        write_session(&proj, "fork.jsonl", &shared); // identical replayed history
        let mut diverged = shared.clone();
        diverged.push(user("2026-11-11T13:00:00Z", "now do something else"));
        write_session(&proj, "other.jsonl", &diverged);
        let scan = scan_dir(&root, &window());
        assert_eq!(
            scan.sessions.len(),
            2,
            "identical copies collapse, a diverged fork stays"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_missing_history_directory_is_a_note_not_an_error() {
        let scan = scan_dir(Path::new("/definitely/not/here"), &window());
        assert!(scan.sessions.is_empty());
        assert!(scan
            .notes
            .iter()
            .any(|n| n.contains("no Claude Code history")));
    }
}
