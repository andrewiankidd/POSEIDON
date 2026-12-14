// "Summarize activity": a modal that drafts a progress update for one person from their
// tracker activity (work items they touched, pull requests, commits) since their last update.
//
// Read-only. Nothing is written to the tracker; the only thing stored is the "last update"
// marker, and only when the user clicks "Mark as my last update". The draft is editable and is
// copied as rich text (links stay clickable in Teams / Outlook) with a plain-text fallback.

import { api, identity } from './api.js';
import { el, clear, esc, toast } from './dom.js';

const LS_EMAIL = 'poseidon.activity.email';
const LS_NAME = 'poseidon.activity.name';
const LS_STYLE = 'poseidon.activity.style';
const LS_HISTORY = 'poseidon.activity.claudeHistory';

const WINDOWS = [
  { id: 'last', label: 'Since my last update', hours: null },
  { id: '24h', label: 'Last 24 hours', hours: 24 },
  { id: '3d', label: 'Last 3 days', hours: 72 },
  { id: '7d', label: 'Last 7 days', hours: 168 },
];

const lsGet = (k) => { try { return localStorage.getItem(k) || ''; } catch { return ''; } };
const lsSet = (k, v) => { try { if (v) localStorage.setItem(k, v); else localStorage.removeItem(k); } catch { /* private mode */ } };

/** `sam.owner@x.com` -> `Sam Owner`; used when no display name is typed. */
export function nameFromEmail(email) {
  const local = String(email || '').trim().split('@')[0];
  return local.split(/[._-]+/).filter(Boolean)
    .map((p) => p[0].toUpperCase() + p.slice(1)).join(' ');
}

/** Plain text -> safe HTML for the rich clipboard: escape, link bare URLs, and turn `- ` bullets
 *  (indented two spaces per level) into real nested lists, so they paste as bullets in Teams and
 *  Outlook. Any other line stays a plain line. */
export function draftToHtml(text) {
  const link = (s) => esc(s).replace(/(https?:\/\/[^\s<]+[^\s<.,;:!?)"'\]])/g, '<a href="$1">$1</a>');
  const out = [];
  let depth = 0;
  const closeAll = () => { while (depth > 0) { out.push('</li></ul>'); depth -= 1; } };
  for (const raw of String(text).split('\n')) {
    const m = /^([ \t]*)[-*•]\s+(.*)$/.exec(raw);
    if (!m) {
      closeAll();
      out.push(raw.trim() ? `<div>${link(raw)}</div>` : '<br>');
      continue;
    }
    // A bullet may go at most one level deeper than the last; an over-indented one is clamped.
    const level = Math.min(Math.floor(m[1].replace(/\t/g, '  ').length / 2) + 1, depth + 1);
    while (depth > level) { out.push('</li></ul>'); depth -= 1; }
    if (depth === level) out.push('</li>');
    else { out.push('<ul>'); depth += 1; }
    out.push(`<li>${link(m[2])}`);
  }
  closeAll();
  return `<div>${out.join('')}</div>`;
}

async function copyDraft(text) {
  try {
    if (navigator.clipboard && window.ClipboardItem) {
      await navigator.clipboard.write([new ClipboardItem({
        'text/html': new Blob([draftToHtml(text)], { type: 'text/html' }),
        'text/plain': new Blob([text], { type: 'text/plain' }),
      })]);
      return true;
    }
    await navigator.clipboard.writeText(text);
    return true;
  } catch { return false; }
}

/** Build the request body for `api.activitySummary` from the form values. Pure, so it is testable. */
export function buildRequest({ email, name, windowId, guidance, style, team, promptOnly, claudeHistory }, now = new Date()) {
  const e = String(email || '').trim();
  const n = String(name || '').trim() || nameFromEmail(e);
  const w = WINDOWS.find((x) => x.id === windowId) || WINDOWS[0];
  const req = {
    person: { name: n, unique_name: e || null },
    team: team || null,
    since: w.hours ? new Date(now.getTime() - w.hours * 3600 * 1000).toISOString() : null,
    until: null,
    style: String(style || '').trim() || null,
    guidance: String(guidance || '').trim(),
    referenced_work_item_ids: [],
    session_digests: [],
    include_claude_history: !!claudeHistory,
    include_prompt: !!promptOnly,
    prompt_only: !!promptOnly,
  };
  return req;
}

const KIND_LABEL = {
  work_item_created: 'created', work_item_changed: 'changed', work_item_closed: 'closed',
  work_item_referenced: 'context for your PR', pr_authored: 'PR raised', pr_merged: 'PR merged',
  pr_reviewed: 'PR reviewed', pr_on_your_item: 'PR on your item', commit: 'commit',
};

function evidenceTable(events) {
  const rows = events.filter((e) => e.kind !== 'commit').map((e) => el('tr', {}, [
    el('td', {}, new Date(e.at).toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' })),
    el('td', {}, KIND_LABEL[e.kind] || e.kind),
    el('td', {}, e.url
      ? el('a', { href: e.url, target: '_blank', rel: 'noopener noreferrer' }, `#${e.ref_id}`)
      : (e.ref_id != null ? `#${e.ref_id}` : '')),
    el('td', {}, e.title || ''),
  ]));
  if (!rows.length) return el('div', { class: 'empty' }, 'No work items or pull requests in this window.');
  return el('table', { class: 'act-evidence' }, [
    el('thead', {}, el('tr', {}, ['When', 'What', 'Item', 'Title'].map((h) => el('th', {}, h)))),
    el('tbody', {}, rows),
  ]);
}

/** Open the modal. `team` scopes to the current team selection (empty = every team). */
export async function openActivitySummary({ team } = {}) {
  let defaultEmail = lsGet(LS_EMAIL);
  if (!defaultEmail) {
    try {
      const who = await identity();
      if (who && who.authenticated && String(who.owner).includes('@')) defaultEmail = who.owner;
    } catch { /* leave blank */ }
  }

  const overlay = el('div', { class: 'dc-overlay' });
  const close = () => { overlay.remove(); document.removeEventListener('keydown', onKey); };
  const onKey = (e) => { if (e.key === 'Escape') close(); };
  document.addEventListener('keydown', onKey);
  overlay.addEventListener('mousedown', (e) => { if (e.target === overlay) close(); });

  const email = el('input', { class: 'inp', type: 'email', placeholder: 'name@company.com', value: defaultEmail });
  const name = el('input', { class: 'inp', placeholder: 'Derived from the email', value: lsGet(LS_NAME) });
  const win = el('select', { class: 'inp' }, WINDOWS.map((w) => el('option', { value: w.id }, w.label)));
  const guidance = el('input', { class: 'inp', placeholder: 'Optional: e.g. keep it to five bullets' });
  const style = el('textarea', {
    class: 'inp act-style', rows: 5, spellcheck: 'false',
    placeholder: 'Your update format and standing rules. Leave blank for the built-in layout.',
  });
  // The saved style lives on the server (per owner, so it follows the user between browsers
  // and the desktop app). An older browser-only copy is shown until one is saved.
  let savedStyle = '';
  style.value = lsGet(LS_STYLE);
  const styleStatus = el('span', { class: 'sub' }, '');
  const saveStyle = el('button', {
    class: 'btn', type: 'button',
    title: 'Use this format for every update, on any device you sign in from',
  }, 'Save as my default');
  const refreshStyleStatus = () => {
    const now = style.value.trim();
    styleStatus.textContent = now === savedStyle
      ? (savedStyle ? 'Saved as your default.' : 'Using the built-in layout.')
      : 'Not saved yet.';
    saveStyle.disabled = now === savedStyle;
  };
  style.addEventListener('input', refreshStyleStatus);
  saveStyle.addEventListener('click', async () => {
    saveStyle.disabled = true;
    try {
      const r = await api.setActivityStyle(style.value.trim());
      savedStyle = (r && r.style) || '';
      style.value = savedStyle;
      lsSet(LS_STYLE, '');
      toast(savedStyle ? 'Saved. Every update will use this format.' : 'Cleared. Updates use the built-in layout.');
    } catch (e) { toast('Could not save the format: ' + (e?.message || e), true); }
    refreshStyleStatus();
  });
  refreshStyleStatus();
  api.activityStyle().then((r) => {
    savedStyle = (r && r.style) || '';
    // Don't overwrite something the user has already started typing.
    if (savedStyle && (!style.value.trim() || style.value.trim() === lsGet(LS_STYLE))) style.value = savedStyle;
    refreshStyleStatus();
  }).catch(() => { /* offline or older server: keep whatever is in the box */ });

  const history = el('input', { type: 'checkbox' });
  history.checked = lsGet(LS_HISTORY) !== 'off';

  const result = el('div', { class: 'act-result' });
  const generate = el('button', { class: 'btn btn-primary', type: 'button' }, 'Generate');
  const preview = el('button', {
    class: 'btn', type: 'button',
    title: 'Show the exact prompt that would be sent to the model, without calling it',
  }, 'Preview prompt');

  let busy = false;
  const run = async (promptOnly) => {
    if (busy) return;
    if (!email.value.trim() && !name.value.trim()) {
      clear(result).appendChild(el('div', { class: 'empty' }, 'Enter an email or a name to say who the update is for.'));
      return;
    }
    busy = true; generate.disabled = true; preview.disabled = true;
    lsSet(LS_EMAIL, email.value.trim()); lsSet(LS_NAME, name.value.trim());
    lsSet(LS_HISTORY, history.checked ? '' : 'off');
    clear(result).appendChild(el('div', { class: 'loading' },
      promptOnly ? 'Gathering activity…' : 'Gathering activity and drafting - this can take a minute…'));
    try {
      const s = await api.activitySummary(buildRequest({
        email: email.value, name: name.value, windowId: win.value,
        guidance: guidance.value, style: style.value, team, promptOnly,
        claudeHistory: history.checked,
      }));
      renderResult(s, promptOnly);
    } catch (e) {
      clear(result).appendChild(el('div', { class: 'act-warn' }, 'Could not summarise activity: ' + (e?.message || e)));
    } finally {
      busy = false; generate.disabled = false; preview.disabled = false;
    }
  };
  generate.addEventListener('click', () => run(false));
  preview.addEventListener('click', () => run(true));

  function renderResult(s, promptOnly) {
    clear(result);
    const c = s.counts || {};
    const from = new Date(s.window.since).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
    const to = new Date(s.window.until).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
    result.appendChild(el('div', { class: 'sub' },
      `${s.person.name} · ${from} to ${to} · ${c.work_items || 0} work items, ${c.pull_requests || 0} pull requests, ${c.commits || 0} commits${c.claude_sessions ? `, ${c.claude_sessions} Claude Code sessions` : ''}`));

    if (promptOnly) {
      result.appendChild(el('div', { class: 'sub' }, 'This is exactly what would be sent to the model. Nothing was sent.'));
      result.appendChild(el('textarea', { class: 'inp act-draft', rows: 16, readonly: true, spellcheck: 'false' }, s.prompt || ''));
      return;
    }

    if ((s.unsupported_citations || []).length) {
      result.appendChild(el('div', { class: 'act-warn' },
        `The draft cites ${s.unsupported_citations.join(', ')}, which ${s.unsupported_citations.length === 1 ? 'is' : 'are'} not in the evidence. Check before posting.`));
    }

    if (s.draft) {
      const draft = el('textarea', { class: 'inp act-draft', rows: 18, spellcheck: 'false' });
      draft.value = s.draft;
      const copy = el('button', { class: 'btn btn-primary', type: 'button' }, 'Copy');
      copy.addEventListener('click', async () => {
        const ok = await copyDraft(draft.value);
        toast(ok ? 'Copied. Links stay clickable in Teams and Outlook.' : 'Could not copy to the clipboard', !ok);
      });
      const used = el('button', {
        class: 'btn', type: 'button',
        title: 'Start the next summary from now, so it covers only what happens after this update',
      }, 'Mark as my last update');
      used.addEventListener('click', async () => {
        try { await api.activityMarkUsed(); toast('Done. The next summary starts from now.'); used.disabled = true; }
        catch (e) { toast('Could not record that: ' + (e?.message || e), true); }
      });
      // What Copy will paste into Teams: the same bullets, rendered as a list with live links.
      const rendered = el('div', { class: 'act-rendered' });
      const showRendered = () => { rendered.innerHTML = draftToHtml(draft.value); };
      showRendered();
      draft.addEventListener('input', showRendered);
      // Actions first: the draft is tall, so buttons below it fall off-screen in the modal.
      result.append(
        el('div', { class: 'row act-actions' }, [copy, used]),
        el('div', { class: 'sub' }, 'Preview, as it will paste into Teams:'),
        rendered,
        el('details', { class: 'act-details' }, [el('summary', {}, 'Edit the text'), draft]),
      );
    } else {
      result.appendChild(el('div', { class: 'act-warn' },
        s.ai_available ? 'The model did not produce a draft; the evidence is below.'
          : 'No AI model is configured, so only the evidence is shown (Settings → AI).'));
    }

    if (c.unlinked_pull_requests > 0) {
      result.appendChild(el('div', { class: 'sub' },
        `${c.unlinked_pull_requests} pull request${c.unlinked_pull_requests === 1 ? '' : 's'} not linked to a listed work item ${c.unlinked_pull_requests === 1 ? 'was' : 'were'} left out.`));
    }
    if ((s.notes || []).length) {
      result.appendChild(el('ul', { class: 'act-notes' }, s.notes.map((n) => el('li', {}, n))));
    }
    result.appendChild(el('details', { class: 'act-details' }, [
      el('summary', {}, 'Evidence this is based on'),
      evidenceTable(s.events || []),
    ]));
  }

  const field = (label, control, hint) => el('label', { class: 'act-field' }, [
    el('span', { class: 'act-label' }, label), control, hint ? el('span', { class: 'sub' }, hint) : null,
  ]);

  overlay.appendChild(el('div', { class: 'dc-modal act-modal', onclick: (e) => e.stopPropagation() }, [
    el('h3', {}, 'Summarize activity'),
    el('div', { class: 'sub' }, 'Drafts a progress update from what the tracker records, so nothing depends on memory. Read-only: nothing is written to the tracker.'),
    el('div', { class: 'act-grid' }, [
      field('Email', email, 'Used to find work items, PRs and commits'),
      field('Name', name),
      field('Window', win),
      field('Guidance', guidance),
    ]),
    el('label', { class: 'act-check' }, [
      history,
      el('span', {}, 'Include my Claude Code sessions'),
      el('span', { class: 'sub' }, 'Read on this computer, with passwords and tokens removed first. Catches work the tracker never records, like escalations.'),
    ]),
    el('details', { class: 'act-details' }, [
      el('summary', {}, 'Update format and rules'),
      style,
      el('div', { class: 'row' }, [saveStyle, styleStatus]),
      el('div', { class: 'sub' }, 'Your headings, wording and standing rules go here. Edits apply to this draft; save to keep them for next time.'),
    ]),
    el('div', { class: 'row act-actions' }, [
      generate, preview,
      el('span', { style: 'flex:1' }),
      el('button', { class: 'btn', type: 'button', onclick: close }, 'Close'),
    ]),
    result,
  ]));
  document.body.appendChild(overlay);
  setTimeout(() => (email.value ? generate : email).focus(), 0);
}
