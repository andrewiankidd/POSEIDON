//! Tauri invoke handlers.
//!
//! Each command is a thin wrapper over the shared [`Service`] - the exact same
//! object the axum API calls. That's the whole point of the architecture: the
//! desktop shell and the web instance run identical logic, so "standalone" and
//! "hosted" can never diverge in behaviour. When the frontend is repointed at a
//! remote instance it stops calling these entirely and uses `fetch` instead -
//! the decision lives in `frontend/web/lib/api.js`, not here.

use crate::state::AppState;
use tauri::{AppHandle, Emitter, State};

/// JSON value or a stringified error - mirrors the HTTP API's error shape so
/// the frontend's two code paths (invoke vs fetch) surface failures the same
/// way.
type CmdResult = Result<serde_json::Value, String>;

fn to_value<T: serde::Serialize>(v: T) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or(serde_json::Value::Null)
}

/// Empty-string team → all teams, matching the HTTP side's `scope()`.
fn scope(team: &Option<String>) -> Option<&str> {
    team.as_deref().filter(|s| !s.is_empty())
}

#[tauri::command]
pub async fn get_teams(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(to_value(
        service.team_names().await.map_err(|e| e.to_string())?,
    ))
}

/// Current auth state (PAT / az / not signed in) for the sign-in banner.
#[tauri::command]
pub async fn get_auth(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(to_value(service.auth_status().await))
}

/// Doctor health report for the status indicator + panel.
#[tauri::command]
pub async fn get_doctor(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(to_value(service.doctor_report().await))
}

/// Run the Doctor WITH auto-fixes and return the fresh report (Re-check).
#[tauri::command]
pub async fn doctor_recheck(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(to_value(service.doctor_tick().await))
}

/// Add a team at runtime + persist. `team` is a TeamConfig-shaped object.
#[tauri::command]
pub async fn add_team(state: State<'_, AppState>, team: poseidon_core::TeamConfig) -> CmdResult {
    let service = state.service()?;
    let added = service.add_team(team).await.map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "added": added }))
}

/// Edit a work item's state / tags - writes through to Azure DevOps, returns
/// the updated item.
#[tauri::command]
pub async fn update_work_item(
    app_state: State<'_, AppState>,
    team: String,
    id: i64,
    state: Option<String>,
    tags: Option<Vec<String>>,
    board_move: Option<poseidon_core::BoardMove>,
    backlog_rank: Option<f64>,
) -> CmdResult {
    let service = app_state.service()?;
    let update = poseidon_core::WorkItemUpdate {
        state,
        tags,
        board_move,
        backlog_rank,
    };
    let (item, flags) = service
        .update_work_item(&team, id, update)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "item": item, "flags": flags }))
}

/// Add (`link = true`) or remove a work-item <-> PR link - writes the ADO
/// artifact-link relation through, returns the updated item + its flags.
#[tauri::command]
pub async fn link_work_item_pr(
    state: State<'_, AppState>,
    team: String,
    work_item_id: i64,
    pr_id: i64,
    link: bool,
) -> CmdResult {
    let service = state.service()?;
    let (item, flags) = service
        .link_work_item_pr(&team, work_item_id, pr_id, link)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "item": item, "flags": flags }))
}

/// Mark a work item as a duplicate of another via the provider's native mechanism.
#[tauri::command]
pub async fn mark_work_item_duplicate(
    state: State<'_, AppState>,
    team: String,
    work_item_id: i64,
    duplicate_of: i64,
) -> CmdResult {
    let service = state.service()?;
    let (item, flags) = service
        .mark_work_item_duplicate(&team, work_item_id, duplicate_of)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "item": item, "flags": flags }))
}

/// Resolve a single PR by id (for a linked-PR chip with no stored URL/status).
#[tauri::command]
pub async fn pull_request_url(state: State<'_, AppState>, team: String, pr_id: i64) -> CmdResult {
    let service = state.service()?;
    let pr = service
        .resolve_pull_request(&team, pr_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "url": pr.url, "status": pr.status, "is_draft": pr.is_draft }))
}

/// Update a team (matched by `original` name) with a new definition.
#[tauri::command]
pub async fn update_team(
    state: State<'_, AppState>,
    original: String,
    team: poseidon_core::TeamConfig,
) -> CmdResult {
    let service = state.service()?;
    let updated = service
        .update_team(&original, team)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "updated": updated }))
}

/// Remove a team by name.
#[tauri::command]
pub async fn remove_team(state: State<'_, AppState>, name: String) -> CmdResult {
    let service = state.service()?;
    let removed = service
        .remove_team(&name)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "removed": removed }))
}

/// Replace the instance-wide default ruleset (`[rules]`).
#[tauri::command]
pub async fn update_rules(state: State<'_, AppState>, rules: poseidon_core::RuleSet) -> CmdResult {
    let service = state.service()?;
    service
        .update_rules(rules)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "updated": true }))
}

/// Set (`Some`) or clear (`None`) a team's `[team.rules]` override.
#[tauri::command]
pub async fn update_team_rules(
    state: State<'_, AppState>,
    team: String,
    rules: Option<poseidon_core::RuleSet>,
) -> CmdResult {
    let service = state.service()?;
    let found = service
        .update_team_rules(&team, rules)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "updated": found }))
}

/// Close the app window (File → Quit).
#[tauri::command]
pub async fn quit(window: tauri::WebviewWindow) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

/// Toggle the webview developer tools (View → Toggle Developer Tools). Only
/// wired in debug builds - the API doesn't exist in release.
#[tauri::command]
pub async fn toggle_devtools(window: tauri::WebviewWindow) {
    #[cfg(debug_assertions)]
    {
        if window.is_devtools_open() {
            window.close_devtools();
        } else {
            window.open_devtools();
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = window;
    }
}

/// Run one check's server-side fix (Doctor panel Fix button, non-interactive).
#[tauri::command]
pub async fn doctor_fix(state: State<'_, AppState>, id: String) -> CmdResult {
    let service = state.service()?;
    match service.doctor_fix(&id).await {
        Some(result) => Ok(to_value(result)),
        None => Err(format!("no check with id '{id}'")),
    }
}

/// Interactive sign-in via the native **device-code** flow (the default: no
/// `localhost` listener, so corporate networks rarely break it).
///
/// The code + URL are emitted as an `auth-device-code` Tauri event so the UI can
/// show "go to <url> and enter <code>". The command stays pending until the
/// background poll resolves (the user completes the browser step), then returns
/// the refreshed auth status. If device code fails or is blocked (e.g. by
/// Conditional Access) the service falls back to the Azure CLI's login; the UI
/// can also trigger that directly via [`sign_in_azure_cli`].
#[tauri::command]
#[tracing::instrument(skip(app, state))]
pub async fn sign_in(app: AppHandle, state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    // Native device-code sign-in (no Azure CLI): the prompt comes back at once,
    // and the grant completes on the service's background poll. Same flow the
    // hosted web instance uses.
    let prompt = match service.start_web_sign_in().await {
        Ok(p) => p,
        // Couldn't even start device code: try the Azure CLI's login instead.
        Err(e) => {
            return match service.sign_in_azure_cli().await {
                Ok(status) => Ok(to_value(status)),
                Err(az) => Err(format!("{e}; Azure CLI fallback: {az}")),
            };
        }
    };
    let _ = app.emit(
        "auth-device-code",
        serde_json::json!({ "url": prompt.url, "code": prompt.code }),
    );
    tracing::info!("device code emitted; awaiting completion");

    // Poll the sign-in state until it resolves (bounded ~15 min, the device-code
    // lifetime). `sign_in_status` reflects the background poll's outcome.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15 * 60);
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        match service.sign_in_status() {
            poseidon_server::SigninState::Done => {
                tracing::info!("device-code sign-in completed");
                return Ok(to_value(service.auth_status().await));
            }
            poseidon_server::SigninState::Failed { error } => {
                return Err(format!("sign-in did not complete: {error}"));
            }
            _ => {}
        }
        if std::time::Instant::now() > deadline {
            return Err("sign-in timed out".into());
        }
    }
}

/// Sign in by reusing the Azure CLI's login (runs `az login` in the browser if the
/// CLI isn't already signed in). The fallback when device code is blocked.
#[tauri::command]
#[tracing::instrument(skip(state))]
pub async fn sign_in_azure_cli(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    service.sign_in_azure_cli().await.map(to_value)
}

#[tauri::command]
pub async fn get_dashboard(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    service
        .dashboard(scope(&team))
        .await
        .map(to_value)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_tickets(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    let team = scope(&team);
    let items = service.work_items(team).await.map_err(|e| e.to_string())?;
    let flags = service.flags(team).await.map_err(|e| e.to_string())?;
    let boards = service.boards(team).await.map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "items": items, "flags": flags, "boards": boards }))
}

#[tauri::command]
pub async fn get_ai_status(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(serde_json::json!({ "enabled": service.ai_enabled().await }))
}

/// Start a tag-suggestion run in the background and return the initial status;
/// the UI polls `tag_suggestions_status` (inference is slow).
#[tauri::command]
pub async fn run_tag_suggestions(
    state: State<'_, AppState>,
    team: Option<String>,
    ids: Option<Vec<i64>>,
) -> CmdResult {
    let service = state.service()?;
    service
        .start_tag_suggestions(team, ids.filter(|v| !v.is_empty()))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(service.tag_suggestions_status()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn tag_suggestions_status(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    serde_json::to_value(service.tag_suggestions_status()).map_err(|e| e.to_string())
}

/// Store browser (WebGPU) computed suggestions; the service re-validates them.
#[tauri::command]
pub async fn store_tag_suggestions(
    state: State<'_, AppState>,
    team: Option<String>,
    items: Vec<poseidon_server::BrowserSuggestion>,
) -> CmdResult {
    let service = state.service()?;
    let summary = service
        .store_tag_suggestions(team.as_deref(), items)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(summary).map_err(|e| e.to_string())
}

/// Start an on-demand AI healthcheck audit in the background (server-side model);
/// the UI polls `healthcheck_audit_status`.
#[tauri::command]
pub async fn run_healthcheck_audit(
    state: State<'_, AppState>,
    team: Option<String>,
    ids: Option<Vec<i64>>,
) -> CmdResult {
    let service = state.service()?;
    service
        .start_healthcheck_audit(team, ids.filter(|v| !v.is_empty()))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(service.healthcheck_audit_status()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn healthcheck_audit_status(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    serde_json::to_value(service.healthcheck_audit_status()).map_err(|e| e.to_string())
}

/// Per-item audit prompts for the browser (WebGPU) path.
#[tauri::command]
pub async fn healthcheck_audit_prompts(
    state: State<'_, AppState>,
    team: Option<String>,
    ids: Option<Vec<i64>>,
) -> CmdResult {
    let service = state.service()?;
    let prompts = service
        .audit_prompts(team.as_deref(), ids.filter(|v| !v.is_empty()).as_deref())
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(prompts).map_err(|e| e.to_string())
}

/// Store browser (WebGPU) computed audit replies; the service re-parses them.
#[tauri::command]
pub async fn store_healthcheck_audit(
    state: State<'_, AppState>,
    team: Option<String>,
    results: Vec<poseidon_server::BrowserAuditResult>,
) -> CmdResult {
    let service = state.service()?;
    let summary = service
        .store_healthcheck_audit(team.as_deref(), results)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(summary).map_err(|e| e.to_string())
}

/// Run the deterministic near-duplicate scan over a team's items and store the flags.
#[tauri::command]
pub async fn scan_duplicates(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    let summary = service
        .run_duplicate_scan(team.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(summary).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_llm_config(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(service.llm_config_view().await)
}

#[tauri::command]
pub async fn set_llm_config(
    state: State<'_, AppState>,
    config: poseidon_server::LlmConfig,
) -> CmdResult {
    let service = state.service()?;
    service
        .set_llm_config(config)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "enabled": service.ai_enabled().await }))
}

#[tauri::command]
pub async fn reset_llm_config(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    service
        .reset_llm_config()
        .await
        .map_err(|e| e.to_string())?;
    Ok(service.llm_config_view().await)
}

#[tauri::command]
pub async fn benchmark_llms(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(service.benchmark_llms().await)
}

#[tauri::command]
pub async fn get_tag_settings(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(serde_json::json!({ "use_description": service.tag_use_description().await }))
}

#[tauri::command]
pub async fn set_tag_settings(state: State<'_, AppState>, use_description: bool) -> CmdResult {
    let service = state.service()?;
    service
        .set_tag_use_description(use_description)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "use_description": use_description }))
}

#[tauri::command]
pub async fn work_item_descriptions(
    state: State<'_, AppState>,
    team: Option<String>,
    ids: Vec<i64>,
) -> CmdResult {
    let service = state.service()?;
    let map = service
        .work_item_descriptions(team.as_deref(), &ids)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::to_value(map).unwrap_or_default())
}

#[tauri::command]
pub async fn get_pipelines(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    service
        .pipeline_health(scope(&team))
        .await
        .map(to_value)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_pull_requests(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    service
        .pull_requests(scope(&team))
        .await
        .map(to_value)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_reports(
    state: State<'_, AppState>,
    from: Option<String>,
    to: Option<String>,
    team: Option<String>,
) -> CmdResult {
    let service = state.service()?;
    let (from, to) = poseidon_server::normalise_range(from.as_deref(), to.as_deref());
    let team = scope(&team);
    let tickets = service
        .ticket_report(&from, &to, team)
        .await
        .map_err(|e| e.to_string())?;
    let pipelines = service
        .pipeline_report(&from, &to, team)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "range": { "from": from, "to": to },
        "tickets": tickets,
        "pipelines": pipelines,
    }))
}

#[tauri::command]
pub async fn get_config(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    service.config().await.map_err(|e| e.to_string())
}

/// Record the UI's selected team so the active-team poll fetches it. `null`
/// clears it (the "All teams" view).
#[tauri::command]
pub async fn set_active_team(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    service
        .set_active_team(scope(&team))
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "ok": true }))
}

/// Toggle whether polls fetch all teams or just the active one.
#[tauri::command]
pub async fn set_poll_all_teams(state: State<'_, AppState>, all: bool) -> CmdResult {
    let service = state.service()?;
    service
        .set_poll_all_teams(all)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "poll_all_teams": all }))
}

/// Forward an uncaught frontend error into the backend telemetry/log stream.
#[tauri::command]
pub async fn log_client_error(
    state: State<'_, AppState>,
    message: String,
    stack: Option<String>,
    url: Option<String>,
) -> CmdResult {
    let service = state.service()?;
    service.log_client_error(&message, stack.as_deref(), url.as_deref());
    Ok(serde_json::json!({ "ok": true }))
}

// ── Configurable reports ───────────────────────────────────────────────

#[tauri::command]
pub async fn get_report_specs(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    let specs = service.report_specs().await.map_err(|e| e.to_string())?;
    Ok(to_value(specs))
}

#[tauri::command]
pub async fn run_report_named(
    state: State<'_, AppState>,
    name: String,
    team: Option<String>,
) -> CmdResult {
    let service = state.service()?;
    let result = service
        .run_report_named(&name, scope(&team))
        .await
        .map_err(|e| e.to_string())?;
    Ok(to_value(result))
}

#[tauri::command]
pub async fn run_report_spec(
    state: State<'_, AppState>,
    spec: poseidon_core::ReportSpec,
    team: Option<String>,
) -> CmdResult {
    let service = state.service()?;
    let result = service
        .run_report_spec(spec, scope(&team))
        .await
        .map_err(|e| e.to_string())?;
    Ok(to_value(result))
}

#[tauri::command]
pub async fn save_report(state: State<'_, AppState>, spec: poseidon_core::ReportSpec) -> CmdResult {
    let service = state.service()?;
    service.save_report(spec).await.map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "saved": true }))
}

#[tauri::command]
pub async fn delete_report(state: State<'_, AppState>, name: String) -> CmdResult {
    let service = state.service()?;
    let removed = service
        .delete_report(&name)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "deleted": removed }))
}

/// Manual poll trigger - backs the desktop "refresh now" button. Returns the
/// same [`PollOutcome`] shape the HTTP `/api/poll` route does.
#[tauri::command]
pub async fn poll_now(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    Ok(to_value(service.poll_once().await))
}

/// Export this owner's config as a YAML string (the UI offers it as a download).
#[tauri::command]
pub async fn export_config(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    let yaml = service.export_config().await.map_err(|e| e.to_string())?;
    Ok(serde_json::Value::String(yaml))
}

/// Import a YAML config document into this owner. `replace` overwrites; otherwise
/// merges. Returns an import summary.
#[tauri::command]
pub async fn import_config(state: State<'_, AppState>, yaml: String, replace: bool) -> CmdResult {
    let service = state.service()?;
    let summary = service
        .import_config(&yaml, replace)
        .await
        .map_err(|e| e.to_string())?;
    Ok(to_value(summary))
}

/// Import a service catalog from a CSV export (desktop transport for the CSV
/// `CatalogSource` - the same `Service::sync_catalog_csv` the HTTP route calls).
#[tauri::command]
pub async fn import_catalog(state: State<'_, AppState>, csv: String) -> CmdResult {
    let service = state.service()?;
    let rows = service
        .sync_catalog_csv(&csv)
        .await
        .map_err(|e| e.to_string())?;
    Ok(to_value(serde_json::json!({ "rows": rows })))
}

/// The owner's synced service catalog (rows + count), for the Settings catalog panel.
#[tauri::command]
pub async fn catalog(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    let rows = service.catalog().await.map_err(|e| e.to_string())?;
    Ok(to_value(
        serde_json::json!({ "count": rows.len(), "rows": rows }),
    ))
}

/// Whether the local runtime is set up (store + `Service` built). The onboarding
/// UI checks this on launch - `false` on a first run means show the setup flow;
/// once `initialize` has run (or a returning user booted straight in) it's `true`.
#[tauri::command]
pub fn is_initialized(state: State<'_, AppState>) -> bool {
    state.is_ready()
}

/// Whether this build runs in portable mode (all data confined beside the binary
/// under `./.portable/`). Resolved from the environment/binary, so it's valid even
/// before `initialize` - the frontend uses it to badge the window title.
#[tauri::command]
pub fn is_portable() -> bool {
    poseidon_paths::Paths::resolve().is_portable()
}

/// Complete first-run setup for a LOCAL install: optionally enable portable mode
/// (all data confined beside the app - written before anything else), then create
/// the store + `Service` + scheduler. Driven by onboarding after the user picks
/// "run locally" and a storage location. A repointed (remote) client never calls
/// this - it has no local runtime.
#[tauri::command]
pub async fn initialize(state: State<'_, AppState>, portable: bool) -> CmdResult {
    state.initialize(portable).await?;
    Ok(serde_json::json!({ "ready": true }))
}

// ── Field editor (desktop parity with the HTTP field routes) ─────────────────

#[tauri::command]
pub async fn work_item_fields(state: State<'_, AppState>, id: i64, team: String) -> CmdResult {
    let service = state.service()?;
    let fields = service
        .work_item_fields(&team, id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "fields": fields }))
}

#[tauri::command]
pub async fn update_work_item_fields(
    state: State<'_, AppState>,
    id: i64,
    team: String,
    changes: Vec<poseidon_core::FieldChange>,
) -> CmdResult {
    let service = state.service()?;
    let (item, flags) = service
        .update_work_item_fields(&team, id, changes)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "item": item, "flags": flags }))
}

#[tauri::command]
pub async fn draft_work_item_field(
    state: State<'_, AppState>,
    id: i64,
    team: String,
    reference: String,
    improve: bool,
    fields: Vec<poseidon_core::FieldChange>,
) -> CmdResult {
    let service = state.service()?;
    match service
        .draft_work_item_field(&team, id, &reference, improve, &fields)
        .await
        .map_err(|e| e.to_string())?
    {
        poseidon_server::DraftOutcome::Value(value) => Ok(serde_json::json!({ "value": value })),
        poseidon_server::DraftOutcome::Prompt { system, user } => {
            Ok(serde_json::json!({ "prompt": { "system": system, "user": user } }))
        }
    }
}

#[tauri::command]
pub async fn recap_summaries(
    state: State<'_, AppState>,
    team: Option<String>,
    period: String,
    areas: Vec<poseidon_server::RecapAreaInput>,
) -> CmdResult {
    let service = state.service()?;
    let result = service
        .recap_summaries(team.as_deref().filter(|t| !t.is_empty()), &period, areas)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(result).map_err(|e| e.to_string())
}

/// Draft a progress update for one person from their tracker activity in a window.
#[tauri::command]
pub async fn activity_summary(
    state: State<'_, AppState>,
    request: poseidon_server::ActivitySummaryRequest,
) -> CmdResult {
    let service = state.service()?;
    let result = service
        .activity_summary(request)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(result).map_err(|e| e.to_string())
}

/// Record that an update was posted now, so the next summary starts from here.
#[tauri::command]
pub async fn activity_mark_used(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    let at = service
        .mark_activity_update_used()
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "at": at }))
}

/// The owner's saved progress-update style.
#[tauri::command]
pub async fn activity_style_get(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    let style = service.activity_style().await.map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "style": style }))
}

/// Save (or, when empty, clear) the owner's progress-update style.
#[tauri::command]
pub async fn activity_style_set(state: State<'_, AppState>, style: String) -> CmdResult {
    let service = state.service()?;
    let stored = service
        .update_activity_style(&style)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "style": stored }))
}

#[tauri::command]
pub async fn recap_groupings(
    state: State<'_, AppState>,
    team: Option<String>,
    period: String,
    area: poseidon_server::RecapAreaInput,
    guidance: Option<String>,
) -> CmdResult {
    let service = state.service()?;
    let result = service
        .recap_groupings(
            team.as_deref().filter(|t| !t.is_empty()),
            &period,
            area,
            guidance.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(result).map_err(|e| e.to_string())
}

/// A safe file name for a user-initiated export: letters, digits, `.`, `-` and `_` only
/// (spaces become `-`), no leading dots, never empty, never a path.
fn sanitize_export_name(raw: &str) -> String {
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = leaf
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') => c,
            ' ' => '-',
            _ => '_',
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        "poseidon-export".to_string()
    } else {
        cleaned
    }
}

/// Write `bytes` into `dir` as `name`, never overwriting: a name that is taken becomes
/// `name (2).ext`, `name (3).ext`, ... (the way a browser download behaves).
fn save_export(
    dir: &std::path::Path,
    name: &str,
    bytes: &[u8],
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let name = sanitize_export_name(name);
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    for n in 1..1000 {
        let candidate = if n == 1 {
            name.clone()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let path = dir.join(&candidate);
        // create_new refuses to clobber, and makes the existence check atomic.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(bytes)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("too many files with that name"))
}

/// Save a file the user asked to export (the Recap deck, a CSV, a chart PNG) and report
/// where it went, so the UI can confirm it and offer to open the folder. The webview's own
/// `<a download>` saves silently - the app never learns the path - so exports come here.
/// The body is the raw file bytes; the name travels in the `x-filename` header.
/// Returns `{ path, dir }`. Lands in the OS Downloads folder (portable mode: `.portable/exports`).
#[tauri::command]
pub async fn save_download(request: tauri::ipc::Request<'_>) -> CmdResult {
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err("expected the file's bytes".into());
    };
    let name = request
        .headers()
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let dir = poseidon_paths::Paths::resolve().exports_dir();
    let path =
        save_export(&dir, name, bytes).map_err(|e| format!("could not save the file: {e}"))?;
    Ok(serde_json::json!({ "path": path, "dir": dir }))
}

/// Show an exported file in the system file manager, selected. Only files POSEIDON itself
/// saved (directly inside its exports folder) are accepted - this is not a general "open path".
#[tauri::command]
pub async fn reveal_in_folder(path: String) -> Result<(), String> {
    let dir = poseidon_paths::Paths::resolve().exports_dir();
    let file = std::path::Path::new(&path);
    let same_dir = file
        .canonicalize()
        .ok()
        .and_then(|f| f.parent().map(|p| p.to_path_buf()))
        .zip(dir.canonicalize().ok())
        .is_some_and(|(parent, dir)| parent == dir);
    if !same_dir || !file.is_file() {
        return Err("that is not a file POSEIDON exported".into());
    }
    reveal(file).map_err(|e| format!("could not open the folder: {e}"))
}

#[cfg(target_os = "windows")]
fn reveal(file: &std::path::Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    // explorer parses `/select,"<path>"` itself; raw_arg stops Rust re-quoting it. (It exits
    // non-zero even on success, so the status is deliberately not checked.)
    std::process::Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", file.display()))
        .spawn()
        .map(|_| ())
}

#[cfg(target_os = "macos")]
fn reveal(file: &std::path::Path) -> std::io::Result<()> {
    std::process::Command::new("open")
        .arg("-R")
        .arg(file)
        .spawn()
        .map(|_| ())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn reveal(file: &std::path::Path) -> std::io::Result<()> {
    // No portable "select this file" on Linux: open the folder that holds it.
    let dir = file.parent().unwrap_or(file);
    std::process::Command::new("xdg-open")
        .arg(dir)
        .spawn()
        .map(|_| ())
}

/// The Interruptions report for the current scope.
#[tauri::command]
pub async fn get_signals(
    state: State<'_, AppState>,
    team: Option<String>,
    weeks: Option<u32>,
    tz_offset_minutes: Option<i32>,
) -> CmdResult {
    let service = state.service()?;
    let r = service
        .signals(
            scope(&team),
            weeks.unwrap_or(13),
            tz_offset_minutes.unwrap_or(0),
        )
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(r).map_err(|e| e.to_string())
}

/// Read the watched Teams channels now.
#[tauri::command]
pub async fn refresh_signals(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    let r = service
        .refresh_teams(scope(&team))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(r).map_err(|e| e.to_string())
}

/// Where the Teams connector stands.
#[tauri::command]
pub async fn get_teams_status(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    serde_json::to_value(service.teams_status().await).map_err(|e| e.to_string())
}

/// Save the Teams app registration (client + tenant id).
#[tauri::command]
pub async fn set_teams_connector(
    state: State<'_, AppState>,
    connector: poseidon_core::TeamsConnector,
) -> CmdResult {
    let service = state.service()?;
    let stored = service
        .set_teams_connector(connector)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(stored).map_err(|e| e.to_string())
}

/// Begin the Teams device-code sign-in.
#[tauri::command]
pub async fn start_teams_sign_in(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    let prompt = service
        .start_teams_sign_in()
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(prompt).map_err(|e| e.to_string())
}

/// The Teams sign-in's progress.
#[tauri::command]
pub async fn get_teams_sign_in_status(state: State<'_, AppState>) -> CmdResult {
    let service = state.service()?;
    serde_json::to_value(service.teams_sign_in_status()).map_err(|e| e.to_string())
}

/// Save people's timezones and leave.
#[tauri::command]
pub async fn update_people(
    state: State<'_, AppState>,
    people: Vec<poseidon_core::PersonProfile>,
) -> CmdResult {
    let service = state.service()?;
    let stored = service
        .update_people(people)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(stored).map_err(|e| e.to_string())
}

/// The Capacity report for the current scope.
#[tauri::command]
pub async fn get_capacity(
    state: State<'_, AppState>,
    team: Option<String>,
    weeks: Option<u32>,
    tz_offset_minutes: Option<i32>,
) -> CmdResult {
    let service = state.service()?;
    let report = service
        .capacity(
            scope(&team),
            weeks.unwrap_or(13),
            tz_offset_minutes.unwrap_or(0),
        )
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(report).map_err(|e| e.to_string())
}

/// Ask the AI to classify untagged demand.
#[tauri::command]
pub async fn classify_demand(
    state: State<'_, AppState>,
    team: Option<String>,
    weeks: Option<u32>,
) -> CmdResult {
    let service = state.service()?;
    let r = service
        .classify_demand(scope(&team), weeks.unwrap_or(13))
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(r).map_err(|e| e.to_string())
}

/// An AI-written capacity summary.
#[tauri::command]
pub async fn capacity_summary(
    state: State<'_, AppState>,
    team: Option<String>,
    weeks: Option<u32>,
    tz_offset_minutes: Option<i32>,
) -> CmdResult {
    let service = state.service()?;
    let r = service
        .capacity_summary(
            scope(&team),
            weeks.unwrap_or(13),
            tz_offset_minutes.unwrap_or(0),
        )
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(r).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_recap_settings(
    state: State<'_, AppState>,
    settings: poseidon_core::RecapSettings,
) -> CmdResult {
    let service = state.service()?;
    let stored = service
        .update_recap_settings(settings)
        .await
        .map_err(|e| e.to_string())?;
    serde_json::to_value(stored).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn refine_work_item_fields(
    state: State<'_, AppState>,
    id: i64,
    team: String,
    fields: Vec<poseidon_core::FieldChange>,
) -> CmdResult {
    let service = state.service()?;
    match service
        .refine_work_item_fields(&team, id, &fields)
        .await
        .map_err(|e| e.to_string())?
    {
        poseidon_server::RefineOutcome::Value(fields) => {
            Ok(serde_json::json!({ "fields": fields }))
        }
        poseidon_server::RefineOutcome::Prompt { system, user } => {
            Ok(serde_json::json!({ "prompt": { "system": system, "user": user } }))
        }
    }
}

#[tauri::command]
pub async fn parse_refine_reply(
    state: State<'_, AppState>,
    id: i64,
    team: String,
    fields: Vec<poseidon_core::FieldChange>,
    text: String,
) -> CmdResult {
    let service = state.service()?;
    let out = service
        .parse_refine_reply(&team, id, &fields, &text)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "fields": out }))
}

// ── Durable AI state: improve-all drafts + activity log ──────────────────────

#[tauri::command]
pub async fn set_field_drafts(
    state: State<'_, AppState>,
    id: i64,
    team: String,
    drafts: Vec<poseidon_core::AiFieldDraft>,
) -> CmdResult {
    let service = state.service()?;
    service
        .set_ai_field_drafts(&team, id, &drafts)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn clear_field_drafts(state: State<'_, AppState>, id: i64) -> CmdResult {
    let service = state.service()?;
    service
        .clear_ai_field_drafts(id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "ok": true }))
}

#[tauri::command]
pub async fn list_field_drafts(state: State<'_, AppState>, team: Option<String>) -> CmdResult {
    let service = state.service()?;
    let map = service
        .ai_field_drafts(team.as_deref().filter(|s| !s.is_empty()))
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "drafts": map }))
}

#[tauri::command]
pub async fn ai_activity_list(state: State<'_, AppState>, limit: Option<i64>) -> CmdResult {
    let service = state.service()?;
    let list = service
        .ai_activity(limit)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "activity": list }))
}

#[tauri::command]
pub async fn record_ai_activity(
    state: State<'_, AppState>,
    record: poseidon_core::AiActivityRecord,
) -> CmdResult {
    let service = state.service()?;
    service
        .record_ai_activity(&record)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_names_are_sanitised_to_a_plain_leaf_file_name() {
        assert_eq!(
            sanitize_export_name("poseidon-recap-2026-10-08.html"),
            "poseidon-recap-2026-10-08.html"
        );
        assert_eq!(
            sanitize_export_name("my report (final).csv"),
            "my-report-_final_.csv"
        );
        // a path is reduced to its last segment; traversal and leading dots cannot survive
        assert_eq!(sanitize_export_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_export_name("C:\\Windows\\evil.exe"), "evil.exe");
        assert_eq!(sanitize_export_name(".hidden"), "hidden");
        assert_eq!(sanitize_export_name(""), "poseidon-export");
        assert_eq!(sanitize_export_name("..."), "poseidon-export");
    }

    #[test]
    fn saving_never_overwrites_and_numbers_a_taken_name_like_a_browser() {
        let dir = std::env::temp_dir().join(format!("poseidon-export-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = save_export(&dir, "deck.html", b"one").unwrap();
        let second = save_export(&dir, "deck.html", b"two").unwrap();
        let third = save_export(&dir, "deck.html", b"three").unwrap();
        assert_eq!(first.file_name().unwrap(), "deck.html");
        assert_eq!(second.file_name().unwrap(), "deck (2).html");
        assert_eq!(third.file_name().unwrap(), "deck (3).html");
        assert_eq!(
            std::fs::read(&first).unwrap(),
            b"one",
            "the original is untouched"
        );
        assert_eq!(std::fs::read(&second).unwrap(), b"two");
        // a name with no extension is numbered too
        save_export(&dir, "notes", b"x").unwrap();
        assert_eq!(
            save_export(&dir, "notes", b"y")
                .unwrap()
                .file_name()
                .unwrap(),
            "notes (2)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
