//! Azure CLI credential fallback (standalone / desktop `default` owner only).
//!
//! Device-code sign-in is POSEIDON's default, but some tenants block that flow via
//! Conditional Access. `az login` uses a browser auth-code flow that is usually
//! still allowed, so when the native session is missing or unusable we borrow the
//! Azure CLI's own access token for Azure DevOps instead.
//!
//! This reads the machine-global `~/.azure` cache, so it must never be used for a
//! hosted (non-default) owner - see `Service::acquire_token`.

use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};

/// Azure DevOps' Entra resource id (what `az account get-access-token --resource` takes).
const AZURE_DEVOPS_RESOURCE: &str = "499b84ac-1321-427f-aa17-267ca6975798";

/// How long `az` may take to hand back a token before we give up.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long `az login` (interactive browser) may take.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Skip a token this close to expiry.
const EXPIRY_SKEW_SECS: i64 = 60;

/// Don't re-spawn `az` more often than this after a failure (polls and Doctor ticks
/// would otherwise start a process every few seconds when `az` isn't signed in).
const FAILURE_BACKOFF_SECS: i64 = 30;

struct Cache {
    tenant: Option<String>,
    token: String,
    expires_at: DateTime<Utc>,
}

struct Failure {
    tenant: Option<String>,
    error: String,
    at: DateTime<Utc>,
}

static TOKEN: Mutex<Option<Cache>> = Mutex::new(None);
static FAILURE: Mutex<Option<Failure>> = Mutex::new(None);

/// Parse `az account get-access-token -o json` output into (token, expiry).
/// Newer CLIs emit `expires_on` (epoch seconds, unambiguous); older ones only
/// `expiresOn` (local wall-clock time, no zone).
pub(crate) fn parse_token_output(json: &str) -> Result<(String, DateTime<Utc>), String> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("unreadable az output ({e})"))?;
    let token = v
        .get("accessToken")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "az output had no accessToken".to_string())?
        .to_string();

    if let Some(epoch) = v.get("expires_on").and_then(|e| e.as_i64()) {
        if let Some(dt) = DateTime::from_timestamp(epoch, 0) {
            return Ok((token, dt));
        }
    }
    if let Some(s) = v.get("expiresOn").and_then(|e| e.as_str()) {
        use chrono::{Local, NaiveDateTime, TimeZone};
        let s = s.trim();
        let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
            .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f"))
            .map_err(|e| format!("unreadable az expiry '{s}' ({e})"))?;
        let dt = Local
            .from_local_datetime(&naive)
            .earliest()
            .ok_or_else(|| format!("ambiguous az expiry '{s}'"))?
            .with_timezone(&Utc);
        return Ok((token, dt));
    }
    Err("az output had no expiry".to_string())
}

fn az_command() -> tokio::process::Command {
    // On Windows the CLI is `az.cmd`; CreateProcess won't resolve a bare `az`.
    let exe = if cfg!(windows) { "az.cmd" } else { "az" };
    let mut cmd = tokio::process::Command::new(exe);
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .env("AZURE_CORE_NO_COLOR", "true")
        .env("AZURE_CORE_COLLECT_TELEMETRY", "false");
    #[cfg(windows)]
    {
        // Don't flash a console window from the GUI app.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

async fn run_az(args: &[&str], timeout: Duration) -> Result<std::process::Output, String> {
    let mut cmd = az_command();
    cmd.args(args);
    match tokio::time::timeout(timeout, cmd.output()).await {
        Err(_) => Err("the Azure CLI timed out".to_string()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Err("the Azure CLI (az) isn't installed or isn't on PATH".to_string())
        }
        Ok(Err(e)) => Err(format!("couldn't run the Azure CLI ({e})")),
        Ok(Ok(out)) => Ok(out),
    }
}

/// First useful line of `az`'s stderr, for a one-line error message.
fn stderr_summary(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("WARNING"))
        .unwrap_or("az exited with an error")
        .to_string()
}

/// An Azure DevOps access token from the Azure CLI's logged-in session.
/// Cached in memory until near expiry; failures are briefly remembered so a
/// missing/signed-out CLI doesn't cost a process spawn on every poll.
pub(crate) async fn token(tenant: Option<&str>) -> Result<String, String> {
    let tenant_key = tenant.map(str::to_string);
    let now = Utc::now();
    if let Some(c) = TOKEN.lock().unwrap().as_ref() {
        if c.tenant == tenant_key
            && c.expires_at > now + chrono::Duration::seconds(EXPIRY_SKEW_SECS)
        {
            return Ok(c.token.clone());
        }
    }
    if let Some(f) = FAILURE.lock().unwrap().as_ref() {
        if f.tenant == tenant_key && now < f.at + chrono::Duration::seconds(FAILURE_BACKOFF_SECS) {
            return Err(f.error.clone());
        }
    }

    let result = fetch(tenant).await;
    match &result {
        Ok((tok, exp)) => {
            *TOKEN.lock().unwrap() = Some(Cache {
                tenant: tenant_key,
                token: tok.clone(),
                expires_at: *exp,
            });
            *FAILURE.lock().unwrap() = None;
        }
        Err(e) => {
            *FAILURE.lock().unwrap() = Some(Failure {
                tenant: tenant_key,
                error: e.clone(),
                at: now,
            });
        }
    }
    result.map(|(t, _)| t)
}

async fn fetch(tenant: Option<&str>) -> Result<(String, DateTime<Utc>), String> {
    let mut args = vec![
        "account",
        "get-access-token",
        "--resource",
        AZURE_DEVOPS_RESOURCE,
        "-o",
        "json",
    ];
    if let Some(t) = tenant.filter(|t| !t.is_empty()) {
        args.extend(["--tenant", t]);
    }
    let out = run_az(&args, TOKEN_TIMEOUT).await?;
    if !out.status.success() {
        return Err(format!(
            "Azure CLI is not signed in ({})",
            stderr_summary(&out)
        ));
    }
    parse_token_output(&String::from_utf8_lossy(&out.stdout))
}

/// Run an interactive `az login` (opens the browser), then confirm a token can be
/// minted. Forgets any remembered failure first so the result is fresh.
pub(crate) async fn login(tenant: Option<&str>) -> Result<(), String> {
    *FAILURE.lock().unwrap() = None;
    let mut args = vec!["login", "--allow-no-subscriptions", "-o", "none"];
    if let Some(t) = tenant.filter(|t| !t.is_empty()) {
        args.extend(["--tenant", t]);
    }
    let out = run_az(&args, LOGIN_TIMEOUT).await?;
    if !out.status.success() {
        return Err(format!(
            "az login did not complete ({})",
            stderr_summary(&out)
        ));
    }
    token(tenant).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_epoch_expiry() {
        let (tok, exp) = parse_token_output(
            r#"{"accessToken":"abc","expiresOn":"2026-01-01 00:00:00.000000","expires_on":1767225600,"tokenType":"Bearer"}"#,
        )
        .unwrap();
        assert_eq!(tok, "abc");
        assert_eq!(exp.timestamp(), 1767225600);
    }

    #[test]
    fn falls_back_to_local_wall_clock_expiry() {
        let (tok, exp) =
            parse_token_output(r#"{"accessToken":"abc","expiresOn":"2030-06-01 12:30:00.000000"}"#)
                .unwrap();
        assert_eq!(tok, "abc");
        // Local-to-UTC shifts by at most a day either way.
        let naive = chrono::NaiveDate::from_ymd_opt(2030, 6, 1)
            .unwrap()
            .and_hms_opt(12, 30, 0)
            .unwrap()
            .and_utc();
        assert!((exp - naive).num_hours().abs() <= 14);
    }

    #[test]
    fn rejects_missing_token_or_expiry() {
        assert!(parse_token_output(r#"{"expires_on":1}"#).is_err());
        assert!(parse_token_output(r#"{"accessToken":"x"}"#).is_err());
        assert!(parse_token_output("not json").is_err());
        assert!(parse_token_output(r#"{"accessToken":"","expires_on":1}"#).is_err());
    }
}
