//! Live provider account-usage fetch (Phase 1).
//!
//! Runs OFF the app loop on a background OS thread; the result is delivered as
//! `AppEvent::UsageRefreshed` and read from a per-account TTL cache by the
//! synchronous `accounts.list` handler, which always falls back to the local
//! read while a fetch is in flight. Nothing here is ever called on the app loop.
//!
//! SECURITY (non-negotiable): the account access token is passed to `curl`
//! ONLY through a mode-0600 config file (`curl -K <file>`), never in argv (argv
//! is visible in `ps`). That file — and the response body file — are removed as
//! soon as the call returns (a `Drop` guard removes them even on early return).
//! Only parsed usage NUMBERS ever leave this module; a token is never logged or
//! returned. A Codex token refresh writes the rotated tokens back to THIS
//! account's own `auth.json` and nowhere else.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::api::schema::{AccountUsage, UsageWindow};

/// Codex quota moves fast (5h window); refresh the cache often.
const USAGE_CODEX_TTL: Duration = Duration::from_secs(60);
/// A Claude reading costs a real (one-token) request on the account, so ask at most
/// this often per account; a failed read waits as long before it is tried again.
pub(crate) const USAGE_CLAUDE_TTL: Duration = Duration::from_secs(20 * 60);
/// `agy -p /usage` starts the whole CLI (about 2 s), so ask it at most this often.
const USAGE_AGY_TTL: Duration = Duration::from_secs(600);
/// Bound on one `agy -p /usage` run, so a hung CLI never strands the fetch thread.
const AGY_MAX_TIME: Duration = Duration::from_secs(30);
/// Hard per-request bound so a hung network never strands the fetch thread.
const CURL_MAX_TIME_SECS: u64 = 4;

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
/// Codex CLI OAuth client id (mirrors `codex-usage-api`'s reference flow).
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// Claude live usage comes from the `anthropic-ratelimit-unified-*` RESPONSE
/// HEADERS on a normal messages call — NOT the `/api/oauth/usage` endpoint, which
/// rate-limits usage checks so aggressively it 429s. A minimal `max_tokens:1`
/// probe returns those headers (verified live), matching how omp warms usage.
const CLAUDE_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
/// The probe asks Fable: only a Fable request reports the Fable week
/// (`7d_oi`, "seven_day_overage_included") beside the overall week. Only its
/// response headers are used; the one-token reply is discarded.
const CLAUDE_PROBE_MODEL: &str = "claude-fable-5-2";
/// Asked when the Fable request reports no usage at all (an account without
/// Fable); a Haiku request still reports the overall windows.
const CLAUDE_FALLBACK_PROBE_MODEL: &str = "claude-haiku-4-5-20251001";
/// An OAuth (subscription) token is served for models other than Haiku only on a
/// request that identifies as Claude Code; without it the Fable probe gets a bare
/// 429 with no usage headers (verified 2026-12-07).
const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
/// Anthropic OAuth token endpoint + the Claude Code OAuth client id, used to
/// refresh an expired `accessToken` from the `refreshToken` (both live in the
/// account's `.credentials.json`). Matches the flow the Claude CLI / omp use.
const CLAUDE_TOKEN_URL: &str = "https://api.anthropic.com/v1/oauth/token";
const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const USAGE_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0";

/// A cached live-usage result for one account, held on `App`.
pub(crate) struct CachedUsage {
    pub(crate) fetched_at: Instant,
    pub(crate) usage: AccountUsage,
    pub(crate) active: bool,
}

/// Per-kind cache-staleness bound (Codex 60s, Claude 300s).
pub(crate) fn usage_ttl(kind: &str) -> Duration {
    match kind {
        "claude" => USAGE_CLAUDE_TTL,
        "agy" => USAGE_AGY_TTL,
        _ => USAGE_CODEX_TTL,
    }
}

/// Whether a kind has a live-usage provider fetch at all (Codex / Claude / agy).
pub(crate) fn kind_supports_live_usage(kind: &str) -> bool {
    matches!(kind, "codex" | "claude" | "agy")
}

/// Synchronous entry, called ONLY from a background thread (it blocks on
/// `curl`). Returns `(usage_with_source_live, active)` or `None` on any
/// failure/timeout so the caller can fall back to the local read.
pub(crate) fn fetch_live_usage(kind: &str, config_dir: &str) -> Option<(AccountUsage, bool)> {
    let (mut usage, active) = match kind {
        "codex" => fetch_codex_live(config_dir),
        "claude" => fetch_claude_live(config_dir),
        "agy" => fetch_agy_live(config_dir),
        // Kimi and any unknown kind: no live provider endpoint.
        _ => None,
    }?;
    // A cached reading is served until the next one lands; its time tells a
    // client how old the numbers are.
    usage.fetched_at = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .ok();
    Some((usage, active))
}

// --- agy (Antigravity CLI) ---------------------------------------------------

/// agy's own `/usage`, in print mode: it prints one `group\twindow\tN%\treset` line per
/// quota bucket for the login under its `HOME`. Each account's run gets the `HOME` its
/// `config_dir` names (see [`agy_home_from_config_dir`]), so several Google accounts can
/// be listed side by side. Nothing is copied or refreshed here; agy handles its own token.
/// A failed run waits one TTL per account in the caller (`App::usage_failed_at`), so one
/// broken login never holds back another account.
fn fetch_agy_live(config_dir: &str) -> Option<(AccountUsage, bool)> {
    let mut command = crate::noninteractive_process::command("agy");
    command
        .args(["-p", "/usage"])
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // Only the child's environment: the server's own `HOME` is never changed. An empty
    // `config_dir` keeps the inherited one; a path that names no home fails the read
    // rather than report the server user's login, which may be another account's.
    if !config_dir.trim().is_empty() {
        command.env("HOME", agy_home_from_config_dir(config_dir)?);
    }
    let mut child = command.spawn().ok()?;
    let started = Instant::now();
    while child.try_wait().ok()?.is_none() {
        if started.elapsed() > AGY_MAX_TIME {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_agy_usage(&String::from_utf8_lossy(&output.stdout))
}

/// The home whose `.gemini/antigravity-cli` holds an account's agy login, and the `HOME`
/// its `agy -p /usage` runs with. See [`resolve_agy_home`].
fn agy_home_from_config_dir(config_dir: &str) -> Option<PathBuf> {
    let user_home = crate::worktree::expand_tilde_path("~");
    let cwd = std::env::current_dir().ok();
    resolve_agy_home(
        config_dir,
        Some(user_home.as_path()).filter(|home| home.is_absolute()),
        cwd.as_deref(),
    )
}

/// Pure. `config_dir` may name agy's own directory, `<home>/.gemini/antigravity-cli`
/// (the home is two levels up), or the home itself; an empty one is `user_home`. A
/// leading `~` is `user_home`, and a relative path is taken from `cwd`, the server's
/// working directory, as every other kind's `config_dir` is (the child itself runs in
/// the temp directory). `None` when the path cannot be made absolute, e.g. `~` with no
/// known home: guessing would read another account's login.
fn resolve_agy_home(
    config_dir: &str,
    user_home: Option<&Path>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let config_dir = config_dir.trim();
    let path = match config_dir.strip_prefix('~') {
        _ if config_dir.is_empty() => user_home?.to_path_buf(),
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            user_home?.join(rest.trim_start_matches(['/', '\\']))
        }
        _ if Path::new(config_dir).is_absolute() => PathBuf::from(config_dir),
        _ => cwd?.join(config_dir),
    };
    // Rebuilt from its components, the path loses any trailing separator.
    let path: PathBuf = path.components().collect();
    if !path.is_absolute() {
        return None;
    }
    let named = |dir: Option<&Path>, name: &str| {
        dir.and_then(Path::file_name)
            .is_some_and(|file_name| file_name == name)
    };
    let home = if named(Some(&path), "antigravity-cli") && named(path.parent(), ".gemini") {
        path.parent()?.parent()?.to_path_buf()
    } else {
        path
    };
    Some(home)
}

/// The file an account's agy login lives in, resolved exactly as its `agy -p /usage` run
/// resolves its home, so a new login ends a failed read's wait.
pub(crate) fn agy_login_file(config_dir: &str) -> Option<PathBuf> {
    Some(
        agy_home_from_config_dir(config_dir)?
            .join(".gemini")
            .join("antigravity-cli")
            .join("antigravity-oauth-token-unified"),
    )
}

/// Parse `agy -p /usage`. Pure. `Gemini Models\tFive Hour Limit Remaining\t93%\t<ISO>`
/// becomes window "gemini 5h" at 7% used; agy's `1970-01-01` reset means none.
fn parse_agy_usage(text: &str) -> Option<(AccountUsage, bool)> {
    let windows: Vec<UsageWindow> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t').map(str::trim);
            let (group, window, left, reset) = (
                fields.next()?,
                fields.next()?,
                fields.next()?,
                fields.next()?,
            );
            let left: f32 = left.strip_suffix('%')?.trim().parse().ok()?;
            let used = (100.0 - left).clamp(0.0, 100.0);
            let group = group
                .split_whitespace()
                .filter(|word| !matches!(word.to_lowercase().as_str(), "and" | "models"))
                .collect::<Vec<_>>()
                .join("/")
                .to_lowercase();
            let window = if window.contains("Five Hour") {
                "5h".to_string()
            } else if window.contains("Weekly") {
                "weekly".to_string()
            } else {
                window.trim_end_matches(" Limit Remaining").to_lowercase()
            };
            Some(UsageWindow {
                label: format!("{group} {window}"),
                used_percent: Some(used),
                resets_at: (!reset.starts_with("1970")).then(|| reset.to_string()),
                status: Some(window_status(Some(used), false)),
            })
        })
        .collect();
    if windows.is_empty() {
        return None;
    }
    // Model groups ("gemini", "claude/gpt") are alternatives: the account stays usable
    // while any group has every window under 100%.
    let group = |w: &UsageWindow| w.label.rsplit_once(' ').map_or("", |(g, _)| g).to_string();
    let active = windows.iter().any(|w| {
        windows
            .iter()
            .filter(|other| group(other) == group(w))
            .all(|other| other.used_percent < Some(100.0))
    });
    let mut usage = AccountUsage {
        windows,
        source: Some("live".to_string()),
        ..Default::default()
    };
    usage.backfill_flat_fields();
    Some((usage, active))
}

// --- Codex --------------------------------------------------------------------

fn fetch_codex_live(config_dir: &str) -> Option<(AccountUsage, bool)> {
    let auth_path = Path::new(config_dir).join("auth.json");
    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&auth_path).ok()?).ok()?;
    let tokens = auth.get("tokens")?;
    let access_token = tokens
        .get("access_token")
        .and_then(|v| v.as_str())?
        .to_string();
    let account_id = tokens
        .get("account_id")
        .and_then(|v| v.as_str())?
        .to_string();

    // Attempt with the on-disk access token first.
    let (code, body) = codex_usage_request(&access_token, &account_id)?;
    if is_success(code) {
        return body.as_ref().and_then(parse_codex_usage);
    }

    // An expired/invalid token (401/403): refresh once, persist, retry.
    if !matches!(code, 401 | 403) {
        return None;
    }
    let refresh_token = tokens.get("refresh_token").and_then(|v| v.as_str())?;
    let refreshed = codex_refresh_token(refresh_token)?;
    let new_access = refreshed
        .get("access_token")
        .and_then(|v| v.as_str())?
        .to_string();
    persist_codex_tokens(&auth_path, &auth, &refreshed);

    let (code, body) = codex_usage_request(&new_access, &account_id)?;
    if is_success(code) {
        return body.as_ref().and_then(parse_codex_usage);
    }
    None
}

fn codex_usage_request(
    access_token: &str,
    account_id: &str,
) -> Option<(u16, Option<serde_json::Value>)> {
    if !config_safe(access_token) || !config_safe(account_id) {
        return None;
    }
    let config_lines = [
        format!("header = \"Authorization: Bearer {access_token}\""),
        format!("header = \"chatgpt-account-id: {account_id}\""),
        "header = \"Accept: application/json\"".to_string(),
    ];
    curl_request(CODEX_USAGE_URL, &config_lines, None)
}

/// Exchange a refresh token for a fresh access token (mirrors the
/// `codex-usage-api` reference: form POST to the OAuth token endpoint). The
/// refresh token goes in the `-K` config body (not argv); it is form-encoded so
/// it can never break out of the config line.
fn codex_refresh_token(refresh_token: &str) -> Option<serde_json::Value> {
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={CODEX_CLIENT_ID}",
        form_encode(refresh_token)
    );
    let config_lines = [
        "header = \"Content-Type: application/x-www-form-urlencoded\"".to_string(),
        format!("data = \"{body}\""),
    ];
    let (code, response) = curl_request(CODEX_TOKEN_URL, &config_lines, None)?;
    if !is_success(code) {
        return None;
    }
    let response = response?;
    response
        .get("access_token")
        .and_then(|v| v.as_str())
        .is_some()
        .then_some(response)
}

/// Persist a Codex token refresh back to THIS account's own `auth.json` and
/// nowhere else (security invariant). Best-effort: a write failure only logs and
/// never fails the usage fetch. Rewrites only the token fields the refresh
/// returned, leaving every other field intact, via a private temp file renamed
/// into place (same directory, so the rename is atomic on one filesystem).
fn persist_codex_tokens(
    auth_path: &Path,
    original: &serde_json::Value,
    refreshed: &serde_json::Value,
) {
    let mut updated = original.clone();
    let Some(tokens) = updated.get_mut("tokens").and_then(|t| t.as_object_mut()) else {
        return;
    };
    let mut changed = false;
    for key in ["access_token", "refresh_token", "id_token"] {
        if let Some(value) = refreshed.get(key).and_then(|v| v.as_str()) {
            tokens.insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            );
            changed = true;
        }
    }
    if !changed {
        return;
    }
    let Ok(serialized) = serde_json::to_string_pretty(&updated) else {
        return;
    };
    let Some(dir) = auth_path.parent() else {
        return;
    };
    let tmp_path = dir.join(format!(".auth.json.herdr-usage-{}.tmp", unique_suffix()));
    let tmp = ScopedPath(tmp_path);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = create_private_file(&tmp.0)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()
    })();
    if write_result.is_err() {
        tracing::warn!("usage fetch: failed to write refreshed codex tokens");
        return;
    }
    if let Err(err) = std::fs::rename(&tmp.0, auth_path) {
        tracing::warn!(error = %err, "usage fetch: failed to replace codex auth.json");
        return;
    }
    // Renamed away: nothing for the guard to remove.
    std::mem::forget(tmp);
}

/// Parse a Codex `wham/usage` body into `(usage, active)`. Pure. `None` for a
/// body without a `rate_limit` object (an error / rate-limited / garbage body).
fn parse_codex_usage(body: &serde_json::Value) -> Option<(AccountUsage, bool)> {
    let rate_limit = body.get("rate_limit")?;
    let primary = rate_limit.get("primary_window");
    let secondary = rate_limit.get("secondary_window");
    let primary_used = window_used_percent(primary, "used_percent");
    let secondary_used = window_used_percent(secondary, "used_percent");
    let plan = body
        .get("plan_type")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let limit_reached = rate_limit
        .get("limit_reached")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || body
            .get("rate_limit_reached_type")
            .is_some_and(|value| !value.is_null());
    let exhausted = limit_reached
        || primary_used.is_some_and(|used| used >= 100.0)
        || secondary_used.is_some_and(|used| used >= 100.0);

    let mut windows = Vec::new();
    if is_object(primary) {
        windows.push(UsageWindow {
            // Codex windows are NOT fixed 5h/weekly slots — a pro plan's primary
            // window is the 7-day one. Derive the label from the window duration
            // (`limit_window_seconds`) rather than its position.
            label: codex_window_label(primary, "5h"),
            used_percent: primary_used,
            resets_at: window_resets_at(primary, &["reset_at", "resets_at"]),
            status: Some(window_status(primary_used, limit_reached)),
        });
    }
    if is_object(secondary) {
        windows.push(UsageWindow {
            label: codex_window_label(secondary, "weekly"),
            used_percent: secondary_used,
            resets_at: window_resets_at(secondary, &["reset_at", "resets_at"]),
            status: Some(window_status(secondary_used, false)),
        });
    }
    // A rate_limit object carrying neither a window nor a plan is not usage.
    if windows.is_empty() && plan.is_none() {
        return None;
    }

    let mut usage = AccountUsage {
        windows,
        source: Some("live".to_string()),
        plan,
        ..Default::default()
    };
    usage.backfill_flat_fields();
    Some((usage, !exhausted))
}

// --- Claude -------------------------------------------------------------------

fn fetch_claude_live(config_dir: &str) -> Option<(AccountUsage, bool)> {
    // A home that runs on a setup token (`claude setup-token`, kept in its
    // settings.json env) is served on that token, which outranks its stored login;
    // the stored login may be stale or another account's. Read usage through the
    // token the home really runs on. It is long-lived: nothing to refresh or write.
    let Some(token) = claude_settings_token(config_dir) else {
        return claude_usage_from_stored_login(config_dir);
    };
    let (mut usage, active) = claude_usage_from_probe(&token)?;
    // Plan/tier from the login record of the organization that answered, so a
    // live reading never regresses the locally-shown plan; none when no stored
    // login is that account.
    if let Some((plan, tier)) = usage
        .organization_id
        .as_deref()
        .and_then(|org| super::accounts::read_claude_login_plan(config_dir, org))
    {
        usage.plan = plan;
        usage.tier = tier;
    }
    Some((usage, active))
}

/// Usage through the stored login (`.credentials.json`). On an expired/invalid
/// token (401/403) refresh ONCE from the refresh token, persist, and retry, so
/// usage self-heals instead of blanking whenever the CLI lets the on-disk token
/// go stale. Any other failure backs off to the local read.
fn claude_usage_from_stored_login(config_dir: &str) -> Option<(AccountUsage, bool)> {
    let creds_path = Path::new(config_dir).join(".credentials.json");
    let creds: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&creds_path).ok()?).ok()?;
    let oauth = creds.get("claudeAiOauth")?;
    let access_token = oauth.get("accessToken").and_then(|v| v.as_str())?;
    // Plan/tier from the same file the token came from, so they always belong to
    // the account that answered. Only the two label strings are read.
    let with_plan = |(mut usage, active): (AccountUsage, bool)| {
        let label = |key: &str| oauth.get(key).and_then(|v| v.as_str()).map(str::to_string);
        usage.plan = label("subscriptionType");
        usage.tier = label("rateLimitTier");
        (usage, active)
    };
    let (code, headers) = claude_probe(access_token, CLAUDE_PROBE_MODEL)?;
    if carries_usage(code, &headers) {
        return parse_claude_usage_headers(&headers).map(with_plan);
    }
    if !matches!(code, 401 | 403) {
        return claude_usage_from_probe_fallback(access_token).map(with_plan);
    }
    let refresh_token = oauth.get("refreshToken").and_then(|v| v.as_str())?;
    let refreshed = claude_refresh_token(refresh_token)?;
    let new_access = refreshed.get("access_token").and_then(|v| v.as_str())?;
    persist_claude_tokens(&creds_path, &creds, &refreshed);
    claude_usage_from_probe(new_access).map(with_plan)
}

/// The setup token a Claude home runs on: `env.CLAUDE_CODE_OAUTH_TOKEN` in its
/// `settings.json`, which Claude Code applies before its stored login. Read only
/// to make the usage request; never returned, logged or stored anywhere.
fn claude_settings_token(config_dir: &str) -> Option<String> {
    let text = std::fs::read_to_string(Path::new(config_dir).join("settings.json")).ok()?;
    let settings: serde_json::Value = serde_json::from_str(&text).ok()?;
    let token = settings
        .get("env")?
        .get("CLAUDE_CODE_OAUTH_TOKEN")?
        .as_str()?
        .trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Usage through `token`: the Fable probe, or the Haiku one when the Fable
/// request reports no usage (an account without Fable).
fn claude_usage_from_probe(token: &str) -> Option<(AccountUsage, bool)> {
    let (code, headers) = claude_probe(token, CLAUDE_PROBE_MODEL)?;
    if carries_usage(code, &headers) {
        return parse_claude_usage_headers(&headers);
    }
    claude_usage_from_probe_fallback(token)
}

fn claude_usage_from_probe_fallback(token: &str) -> Option<(AccountUsage, bool)> {
    let (code, headers) = claude_probe(token, CLAUDE_FALLBACK_PROBE_MODEL)?;
    carries_usage(code, &headers)
        .then(|| parse_claude_usage_headers(&headers))
        .flatten()
}

/// A probe reply that reports usage: a success, or a 429 from a window at its
/// limit (it still carries every window's headers).
fn carries_usage(code: u16, headers: &std::collections::HashMap<String, String>) -> bool {
    (is_success(code) || code == 429)
        && headers
            .keys()
            .any(|k| k.starts_with("anthropic-ratelimit-unified-") && k.ends_with("-utilization"))
}

/// The header-warming probe: a minimal `max_tokens:1` messages call whose
/// `anthropic-ratelimit-unified-*` RESPONSE headers carry the live usage. The
/// JSON body has double-quotes, so it rides `--data @<file>` (NOT a `data = "..."`
/// config line, which curl truncates at the first inner quote). The token stays
/// in the `-K` config header, never argv.
fn claude_probe(
    access_token: &str,
    model: &str,
) -> Option<(u16, std::collections::HashMap<String, String>)> {
    if !config_safe(access_token) {
        return None;
    }
    let request_body = serde_json::json!({
        "model": model,
        "max_tokens": 1,
        "system": [{"type": "text", "text": CLAUDE_CODE_SYSTEM}],
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string();
    let config_lines = [
        format!("header = \"Authorization: Bearer {access_token}\""),
        "header = \"anthropic-version: 2023-06-01\"".to_string(),
        "header = \"anthropic-beta: oauth-2025-04-20\"".to_string(),
        "header = \"content-type: application/json\"".to_string(),
    ];
    curl_request_headers(CLAUDE_MESSAGES_URL, &config_lines, Some(&request_body))
}

/// Exchange a Claude `refreshToken` for a fresh access token. Anthropic's
/// `/v1/oauth/token` takes a JSON body (unlike Codex's form POST), so the body —
/// which carries the refresh token — is serde-built (proper escaping, no
/// injection) and passed via `--data @<0600 file>` inside `curl_request`, never
/// argv or a log line.
fn claude_refresh_token(refresh_token: &str) -> Option<serde_json::Value> {
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "client_id": CLAUDE_OAUTH_CLIENT_ID,
        "refresh_token": refresh_token,
    })
    .to_string();
    let config_lines = [
        "header = \"content-type: application/json\"".to_string(),
        "header = \"anthropic-beta: oauth-2025-04-20\"".to_string(),
        "header = \"user-agent: anthropic-sdk-typescript/0.94.0 userOAuthProvider\"".to_string(),
    ];
    let (code, response) = curl_request(CLAUDE_TOKEN_URL, &config_lines, Some(&body))?;
    if !is_success(code) {
        return None;
    }
    let response = response?;
    response
        .get("access_token")
        .and_then(|v| v.as_str())
        .is_some()
        .then_some(response)
}

/// Persist a Claude token refresh back to THIS account's own `.credentials.json`
/// and nowhere else (security invariant). Best-effort — a write failure only logs
/// and never fails the usage fetch. Rewrites only `accessToken` / `refreshToken` /
/// `expiresAt` (computed from `expires_in`), leaving every other field intact, via
/// a private temp file renamed atomically into place. Mirrors `persist_codex_tokens`.
fn persist_claude_tokens(
    creds_path: &Path,
    original: &serde_json::Value,
    refreshed: &serde_json::Value,
) {
    let mut updated = original.clone();
    let Some(oauth) = updated
        .get_mut("claudeAiOauth")
        .and_then(|v| v.as_object_mut())
    else {
        return;
    };
    let mut changed = false;
    if let Some(v) = refreshed.get("access_token").and_then(|v| v.as_str()) {
        oauth.insert(
            "accessToken".to_string(),
            serde_json::Value::String(v.to_string()),
        );
        changed = true;
    }
    if let Some(v) = refreshed.get("refresh_token").and_then(|v| v.as_str()) {
        oauth.insert(
            "refreshToken".to_string(),
            serde_json::Value::String(v.to_string()),
        );
        changed = true;
    }
    if let (Some(secs), Some(now_ms)) = (
        refreshed.get("expires_in").and_then(|v| v.as_u64()),
        now_epoch_ms(),
    ) {
        oauth.insert(
            "expiresAt".to_string(),
            serde_json::Value::from(now_ms + secs * 1000),
        );
        changed = true;
    }
    if !changed {
        return;
    }
    let Ok(serialized) = serde_json::to_string_pretty(&updated) else {
        return;
    };
    let Some(dir) = creds_path.parent() else {
        return;
    };
    let tmp = ScopedPath(dir.join(format!(
        ".credentials.json.herdr-usage-{}.tmp",
        unique_suffix()
    )));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = create_private_file(&tmp.0)?;
        file.write_all(serialized.as_bytes())?;
        file.sync_all()
    })();
    if write_result.is_err() {
        tracing::warn!("usage fetch: failed to write refreshed claude tokens");
        return;
    }
    if let Err(err) = std::fs::rename(&tmp.0, creds_path) {
        tracing::warn!(error = %err, "usage fetch: failed to replace claude .credentials.json");
    }
}

/// Wall-clock milliseconds since the Unix epoch, for the `expiresAt` the Claude
/// credentials store (which is epoch-ms, unlike Codex's `expires_in` seconds).
fn now_epoch_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

/// Parse Claude live usage from the `anthropic-ratelimit-unified-*` RESPONSE
/// headers of a `/v1/messages` call (keys lowercased). Pure. `5h`/`7d`
/// `utilization` (0..1 → 0..100%) map to "5h"/"weekly" windows with epoch-second
/// resets; a window is exhausted when its `-status` is a NON-allowed status (e.g.
/// "rejected") or it reads ≥100%. Anthropic sends "allowed_warning" once a window
/// crosses its soft threshold (~0.75) — that is still ALLOWED, not exhausted, so
/// only a status that does not start with "allowed" counts as blocked. `None`
/// when no window header is present.
///
/// `7d_oi` ("seven_day_overage_included") is the Fable week, reported only on a
/// Fable request. It is its own window: an account at 100% there is refused
/// Fable but still serves other models while its overall week has room, so it
/// never makes the account inactive. The overall `-status` follows whichever
/// window decided THIS request, so it is ignored when that was the Fable week.
fn parse_claude_usage_headers(
    headers: &std::collections::HashMap<String, String>,
) -> Option<(AccountUsage, bool)> {
    fn parse_window(
        headers: &std::collections::HashMap<String, String>,
        key: &str,
        label: &str,
    ) -> Option<(UsageWindow, bool)> {
        let util = headers.get(&format!("anthropic-ratelimit-unified-{key}-utilization"))?;
        let used_percent = (util.parse::<f64>().ok()?.clamp(0.0, 1.0) * 100.0) as f32;
        // "allowed" and "allowed_warning" are both still serving; only a status
        // that is NOT an allowed-* variant (e.g. "rejected") means blocked.
        let reached = headers
            .get(&format!("anthropic-ratelimit-unified-{key}-status"))
            .is_some_and(|status| !status.starts_with("allowed"));
        let exhausted = reached || used_percent >= 100.0;
        let window = UsageWindow {
            label: label.to_string(),
            used_percent: Some(used_percent),
            resets_at: headers
                .get(&format!("anthropic-ratelimit-unified-{key}-reset"))
                .cloned(),
            status: Some(if exhausted { "exhausted" } else { "ok" }.to_string()),
        };
        Some((window, exhausted))
    }

    let mut windows = Vec::new();
    let mut any_exhausted = false;
    for (key, label) in [("5h", "5h"), ("7d", "weekly"), ("7d_oi", "fable weekly")] {
        if let Some((window, exhausted)) = parse_window(headers, key, label) {
            any_exhausted |= exhausted && key != "7d_oi";
            windows.push(window);
        }
    }
    if windows.is_empty() {
        return None;
    }
    // The overall unified status also gates activeness, when present. Same rule:
    // "allowed"/"allowed_warning" are serving; only a non-allowed status blocks.
    let decided_by_fable = headers
        .get("anthropic-ratelimit-unified-representative-claim")
        .is_some_and(|claim| claim == "seven_day_overage_included");
    if !decided_by_fable
        && headers
            .get("anthropic-ratelimit-unified-status")
            .is_some_and(|status| !status.starts_with("allowed"))
    {
        any_exhausted = true;
    }

    let mut usage = AccountUsage {
        windows,
        source: Some("live".to_string()),
        // Which account answered: a setup token cannot read the profile, but
        // every reply names the organization.
        organization_id: headers.get("anthropic-organization-id").cloned(),
        ..Default::default()
    };
    usage.backfill_flat_fields();
    Some((usage, !any_exhausted))
}

// --- shared parse helpers -----------------------------------------------------

fn is_object(value: Option<&serde_json::Value>) -> bool {
    value.is_some_and(serde_json::Value::is_object)
}

fn window_used_percent(window: Option<&serde_json::Value>, key: &str) -> Option<f32> {
    let used = window?.get(key)?.as_f64()?;
    Some(used.clamp(0.0, 100.0) as f32)
}

/// Label for a live Codex window from its `limit_window_seconds` duration,
/// falling back to `fallback` when the duration is absent.
fn codex_window_label(window: Option<&serde_json::Value>, fallback: &str) -> String {
    window
        .and_then(|w| w.get("limit_window_seconds"))
        .and_then(serde_json::Value::as_u64)
        .map(window_label_from_seconds)
        .unwrap_or_else(|| fallback.to_string())
}

/// Human label for a rate-limit window from its duration in seconds:
/// 18000→"5h", 604800→"weekly", else whole days ("Nd"), whole hours ("Nh"),
/// or minutes ("Nm"). Shared by the live and local Codex readers so both derive
/// the label from the real window length instead of its position.
pub(crate) fn window_label_from_seconds(seconds: u64) -> String {
    match seconds {
        18000 => "5h".to_string(),
        604800 => "weekly".to_string(),
        s if s >= 86400 && s % 86400 == 0 => format!("{}d", s / 86400),
        s if s >= 3600 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// The first present reset marker among `keys`, rendered as a string (epoch
/// numbers stringify, matching the local reader's `resets_at`).
fn window_resets_at(window: Option<&serde_json::Value>, keys: &[&str]) -> Option<String> {
    let window = window?;
    keys.iter()
        .find_map(|key| window.get(*key))
        .and_then(json_scalar_to_string)
}

fn json_scalar_to_string(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn window_status(used_percent: Option<f32>, reached: bool) -> String {
    if reached || used_percent.is_some_and(|used| used >= 100.0) {
        "exhausted".to_string()
    } else {
        "ok".to_string()
    }
}

fn is_success(code: u16) -> bool {
    (200..300).contains(&code)
}

// --- curl plumbing (token never in argv) -------------------------------------

/// A filesystem path removed when dropped, so a token-bearing config file or a
/// response-body file never lingers — even on an early return / error path.
struct ScopedPath(PathBuf);

impl Drop for ScopedPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Run one `curl` request whose secret-bearing lines (Authorization header,
/// POST data) are written to a mode-0600 `-K` config file — never argv. Returns
/// the HTTP status and the parsed JSON body (parsed only when the body is valid
/// JSON). `None` only when curl could not run or produced no status code.
fn curl_request(
    url: &str,
    config_lines: &[String],
    request_body: Option<&str>,
) -> Option<(u16, Option<serde_json::Value>)> {
    let config = ScopedPath(unique_temp_path("cfg"));
    {
        // Written and closed (flushed) before curl reads the file below.
        let mut file = match create_private_file(&config.0) {
            Ok(file) => file,
            Err(err) => {
                tracing::warn!(error = %err, "usage fetch: failed to create curl config");
                return None;
            }
        };
        for line in config_lines {
            if writeln!(file, "{line}").is_err() {
                return None;
            }
        }
    }

    // A POST body (if any) goes in its OWN 0600 temp file referenced as `--data
    // @<file>`, NOT a `data = "..."` config line — curl's `-K` parser truncates a
    // double-quoted value at the first inner quote, so a JSON body (e.g. an OAuth
    // refresh) would ship broken. RAII-cleaned; carries only the request body.
    let req_body = ScopedPath(unique_temp_path("req"));
    if let Some(body) = request_body {
        let write = (|| -> std::io::Result<()> {
            let mut file = create_private_file(&req_body.0)?;
            file.write_all(body.as_bytes())
        })();
        if write.is_err() {
            tracing::warn!("usage fetch: failed to write request body file");
            return None;
        }
    }

    let body = ScopedPath(unique_temp_path("body"));
    // Pre-create the response file 0600 so a body carrying account PII (the
    // Codex usage response includes an email + user id) is never briefly
    // world-readable; curl's `-o` opens it with O_TRUNC and keeps these perms.
    if let Err(err) = create_private_file(&body.0) {
        tracing::warn!(error = %err, "usage fetch: failed to create response file");
        return None;
    }
    let mut command = crate::noninteractive_process::curl_command();
    command
        .arg("-sS")
        .arg("-K")
        .arg(&config.0)
        .arg("-A")
        .arg(USAGE_USER_AGENT)
        .arg("--max-time")
        .arg(CURL_MAX_TIME_SECS.to_string())
        .arg("-o")
        .arg(&body.0)
        .arg("-w")
        .arg("%{http_code}");
    if request_body.is_some() {
        command
            .arg("--data")
            .arg(format!("@{}", req_body.0.display()));
    }
    let output = command.arg(url).output().ok()?;

    let code: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    if code == 0 {
        return None;
    }
    let parsed = std::fs::read(&body.0)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    Some((code, parsed))
}

/// Like `curl_request` but returns the RESPONSE HEADERS (lowercased keys) rather
/// than the body — for header-warming usage (Claude reads its live limits off
/// `anthropic-ratelimit-unified-*` response headers). The body is discarded
/// (`-o /dev/null`); headers are dumped to a 0600 temp file via `-D`. Same
/// token-in-`-K`-config, `ScopedPath`-cleanup security model as `curl_request`.
fn curl_request_headers(
    url: &str,
    config_lines: &[String],
    body: Option<&str>,
) -> Option<(u16, std::collections::HashMap<String, String>)> {
    let config = ScopedPath(unique_temp_path("cfg"));
    {
        let mut file = match create_private_file(&config.0) {
            Ok(file) => file,
            Err(err) => {
                tracing::warn!(error = %err, "usage fetch: failed to create curl config");
                return None;
            }
        };
        for line in config_lines {
            if writeln!(file, "{line}").is_err() {
                return None;
            }
        }
    }

    // POST body (if any) goes in its OWN 0600 temp file referenced as `--data
    // @<file>`, NOT a `data = "..."` config line — curl's `-K` parser truncates a
    // double-quoted value at the first inner quote, which silently ships a broken
    // body. The file holds only the request JSON (no token) and is RAII-cleaned.
    let body_file = ScopedPath(unique_temp_path("body"));
    if let Some(body) = body {
        let write = (|| -> std::io::Result<()> {
            let mut file = create_private_file(&body_file.0)?;
            file.write_all(body.as_bytes())
        })();
        if write.is_err() {
            tracing::warn!("usage fetch: failed to write request body file");
            return None;
        }
    }

    let header_dump = ScopedPath(unique_temp_path("hdr"));
    if let Err(err) = create_private_file(&header_dump.0) {
        tracing::warn!(error = %err, "usage fetch: failed to create header file");
        return None;
    }
    let mut command = crate::noninteractive_process::curl_command();
    command
        .arg("-sS")
        .arg("-K")
        .arg(&config.0)
        .arg("-A")
        .arg(USAGE_USER_AGENT)
        .arg("--max-time")
        .arg(CURL_MAX_TIME_SECS.to_string())
        .arg("-D")
        .arg(&header_dump.0)
        .arg("-o")
        .arg("/dev/null")
        .arg("-w")
        .arg("%{http_code}");
    if body.is_some() {
        // `@<path>` reads the raw bytes from the file — no shell/config quoting.
        command
            .arg("--data")
            .arg(format!("@{}", body_file.0.display()));
    }
    let output = command.arg(url).output().ok()?;

    let code: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    if code == 0 {
        return None;
    }
    let dump = std::fs::read_to_string(&header_dump.0).ok()?;
    let mut headers = std::collections::HashMap::new();
    for line in dump.lines() {
        // Skip the "HTTP/2 200" status line (no colon); keep "name: value".
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Some((code, headers))
}

/// Reject any secret value that would break — or inject into — a curl config
/// line. OAuth access tokens are JWT/base64url and never contain these, so a
/// value that does is treated as malformed and the fetch is abandoned.
fn config_safe(value: &str) -> bool {
    !value.chars().any(|character| {
        character == '"'
            || character == '\\'
            || character == '\n'
            || character == '\r'
            || character.is_control()
    })
}

/// Percent-encode a value for an `application/x-www-form-urlencoded` body
/// (unreserved chars pass through; everything else is `%XX`). Used for the
/// refresh token so the POST body is always config-line safe.
fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Create a new file readable/writable only by the owner (0600 on Unix).
/// `create_new` guarantees we never adopt a pre-existing file's permissions.
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn unique_temp_path(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("herdr-usage-{tag}-{}", unique_suffix()))
}

/// A process-unique, collision-resistant suffix (pid + nanos + counter).
fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|delta| delta.as_nanos())
        .unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos}-{seq}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_usage_fixture_parses_windows_plan_and_active() {
        let body = serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 42.5,
                    "limit_window_seconds": 18000,
                    "reset_at": 1_789_827_841i64
                },
                "secondary_window": {
                    "used_percent": 12.0,
                    "reset_at": 1_790_000_000i64
                }
            },
            "rate_limit_reached_type": serde_json::Value::Null
        });

        let (usage, active) = parse_codex_usage(&body).expect("fixture should parse");
        assert!(active, "under-quota snapshot is active");
        assert_eq!(usage.source.as_deref(), Some("live"));
        assert_eq!(usage.plan.as_deref(), Some("pro"));
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[0].label, "5h");
        assert_eq!(usage.windows[0].used_percent, Some(42.5));
        assert_eq!(usage.windows[0].resets_at.as_deref(), Some("1789827841"));
        assert_eq!(usage.windows[0].status.as_deref(), Some("ok"));
        assert_eq!(usage.windows[1].label, "weekly");
        assert_eq!(usage.windows[1].used_percent, Some(12.0));
        // Flat back-compat fields mirror the first two windows.
        assert_eq!(usage.primary_used_percent, Some(42.5));
        assert_eq!(usage.secondary_used_percent, Some(12.0));
        assert_eq!(usage.resets_at.as_deref(), Some("1789827841"));
    }

    #[test]
    fn codex_usage_marks_reached_inactive_and_drops_null_window() {
        let body = serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {
                "limit_reached": true,
                "primary_window": {"used_percent": 100.0, "reset_at": 1_789_827_841i64},
                "secondary_window": serde_json::Value::Null
            },
            "rate_limit_reached_type": {"type": "rate_limit_reached", "details": "default"}
        });

        let (usage, active) = parse_codex_usage(&body).expect("fixture should parse");
        assert!(!active, "rate-limit-reached snapshot is inactive");
        assert_eq!(usage.windows.len(), 1, "null secondary window is skipped");
        assert_eq!(usage.windows[0].status.as_deref(), Some("exhausted"));
    }

    #[test]
    fn codex_usage_garbage_body_is_none() {
        let body = serde_json::json!({"error": {"message": "unauthorized"}});
        assert!(parse_codex_usage(&body).is_none());
    }

    fn claude_headers(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn claude_usage_headers_parse_windows_and_active() {
        // utilization is a 0..1 fraction on the header (0.25 -> 25%).
        let headers = claude_headers(&[
            ("anthropic-ratelimit-unified-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.25"),
            ("anthropic-ratelimit-unified-5h-reset", "1787280600"),
            ("anthropic-ratelimit-unified-7d-status", "allowed"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.5"),
            ("anthropic-ratelimit-unified-7d-reset", "1787443200"),
        ]);
        let (usage, active) = parse_claude_usage_headers(&headers).expect("fixture should parse");
        assert!(active);
        assert_eq!(usage.source.as_deref(), Some("live"));
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[0].label, "5h");
        assert_eq!(usage.windows[0].used_percent, Some(25.0));
        assert_eq!(usage.windows[0].resets_at.as_deref(), Some("1787280600"));
        assert_eq!(usage.windows[1].label, "weekly");
        assert_eq!(usage.windows[1].used_percent, Some(50.0));
        // Flat back-compat fields mirror the first two windows.
        assert_eq!(usage.primary_used_percent, Some(25.0));
        assert_eq!(usage.secondary_used_percent, Some(50.0));
        assert_eq!(usage.resets_at.as_deref(), Some("1787280600"));
    }

    #[test]
    fn claude_usage_headers_rejected_status_is_inactive() {
        let headers = claude_headers(&[
            ("anthropic-ratelimit-unified-7d-status", "rejected"),
            ("anthropic-ratelimit-unified-7d-utilization", "1.0"),
        ]);
        let (_usage, active) = parse_claude_usage_headers(&headers).expect("fixture should parse");
        assert!(!active, "a rejected / 100% window is inactive");
    }

    #[test]
    fn claude_usage_headers_allowed_warning_is_active_not_exhausted() {
        // Anthropic sends "allowed_warning" once a window passes its soft threshold
        // (~0.75). That is STILL serving — it must not be shown as exhausted.
        let headers = claude_headers(&[
            ("anthropic-ratelimit-unified-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-5h-status", "allowed"),
            ("anthropic-ratelimit-unified-5h-utilization", "0.1"),
            ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.78"),
        ]);
        let (usage, active) = parse_claude_usage_headers(&headers).expect("fixture should parse");
        assert!(active, "an allowed_warning account is still active");
        let weekly = usage
            .windows
            .iter()
            .find(|w| w.label == "weekly")
            .expect("weekly window present");
        assert_eq!(weekly.used_percent, Some(78.0));
        assert_eq!(
            weekly.status.as_deref(),
            Some("ok"),
            "78% with allowed_warning is not exhausted"
        );
    }

    /// r2's claude-sd, 2026-12-07: a Fable probe on an account at its Fable limit
    /// is a 429 that still carries every window.
    fn sd_at_fable_limit() -> std::collections::HashMap<String, String> {
        claude_headers(&[
            (
                "anthropic-ratelimit-unified-representative-claim",
                "seven_day_overage_included",
            ),
            ("anthropic-ratelimit-unified-7d_oi-utilization", "1.0"),
            ("anthropic-ratelimit-unified-7d_oi-reset", "1796954400"),
            ("anthropic-ratelimit-unified-7d_oi-status", "rejected"),
            ("anthropic-ratelimit-unified-7d_oi-at-limit", "true"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.88"),
            ("anthropic-ratelimit-unified-7d-reset", "1796954400"),
            ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-status", "rejected"),
            (
                "anthropic-organization-id",
                "9b8ede25-a694-43ab-a83e-6cca0cc68cf9",
            ),
        ])
    }

    #[test]
    fn the_fable_week_is_its_own_window_and_does_not_block_the_account() {
        let headers = sd_at_fable_limit();
        assert!(carries_usage(429, &headers));
        let (usage, active) = parse_claude_usage_headers(&headers).expect("headers parse");
        assert!(
            active,
            "the overall week has room: other models still serve"
        );
        let by_label = |label: &str| {
            usage
                .windows
                .iter()
                .find(|w| w.label == label)
                .unwrap_or_else(|| panic!("{label} window"))
        };
        assert_eq!(by_label("weekly").used_percent, Some(88.0));
        assert_eq!(by_label("weekly").status.as_deref(), Some("ok"));
        assert_eq!(by_label("fable weekly").used_percent, Some(100.0));
        assert_eq!(
            by_label("fable weekly").status.as_deref(),
            Some("exhausted")
        );
        assert_eq!(
            by_label("fable weekly").resets_at.as_deref(),
            Some("1796954400")
        );
        assert_eq!(
            usage.organization_id.as_deref(),
            Some("9b8ede25-a694-43ab-a83e-6cca0cc68cf9")
        );
    }

    #[test]
    fn a_full_overall_week_still_blocks_the_account() {
        let mut headers = sd_at_fable_limit();
        headers.insert(
            "anthropic-ratelimit-unified-representative-claim".into(),
            "seven_day".into(),
        );
        let (_, active) = parse_claude_usage_headers(&headers).expect("headers parse");
        assert!(
            !active,
            "the overall status decided this request and refused it"
        );
    }

    #[test]
    fn only_a_reply_with_usage_headers_counts() {
        let bare = claude_headers(&[("anthropic-organization-id", "x")]);
        // A Fable request without Claude Code's identification: a bare 429.
        assert!(!carries_usage(429, &bare));
        assert!(!carries_usage(401, &sd_at_fable_limit()));
        assert!(carries_usage(200, &sd_at_fable_limit()));
    }

    #[test]
    fn a_home_runs_on_the_setup_token_in_its_settings() {
        let dir = unique_temp_path("claude-home");
        std::fs::create_dir_all(&dir).unwrap();
        let home = dir.display().to_string();
        assert!(claude_settings_token(&home).is_none(), "no settings.json");
        std::fs::write(dir.join("settings.json"), r#"{"env": {"OTHER": "1"}}"#).unwrap();
        assert!(claude_settings_token(&home).is_none(), "no token in env");
        std::fs::write(
            dir.join("settings.json"),
            r#"{"env": {"CLAUDE_CODE_OAUTH_TOKEN": " fixture-token "}}"#,
        )
        .unwrap();
        assert_eq!(
            claude_settings_token(&home).as_deref(),
            Some("fixture-token")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_usage_headers_absent_windows_is_none() {
        // A non-200 / unexpected response carries no unified window headers.
        let headers = claude_headers(&[
            ("content-type", "application/json"),
            ("x-request-id", "abc"),
        ]);
        assert!(parse_claude_usage_headers(&headers).is_none());
    }

    #[test]
    fn backfill_flat_fields_mirrors_first_two_windows() {
        let mut usage = AccountUsage {
            windows: vec![
                UsageWindow {
                    label: "5h".to_string(),
                    used_percent: Some(20.0),
                    resets_at: Some("1700000000".to_string()),
                    status: Some("ok".to_string()),
                },
                UsageWindow {
                    label: "weekly".to_string(),
                    used_percent: Some(70.0),
                    resets_at: None,
                    status: Some("ok".to_string()),
                },
            ],
            source: Some("live".to_string()),
            ..Default::default()
        };
        assert_eq!(usage.primary_used_percent, None);
        usage.backfill_flat_fields();
        assert_eq!(usage.primary_used_percent, Some(20.0));
        assert_eq!(usage.secondary_used_percent, Some(70.0));
        assert_eq!(usage.resets_at.as_deref(), Some("1700000000"));
    }

    #[test]
    fn config_safe_rejects_injection_and_control_chars() {
        assert!(config_safe("eyJhbGciOi.JIUzI1NiIsInR5-cCI_6.abc~123"));
        assert!(!config_safe("tok\"en"));
        assert!(!config_safe("tok\nen"));
        assert!(!config_safe("tok\\en"));
    }

    #[test]
    fn form_encode_percent_encodes_reserved_bytes() {
        assert_eq!(form_encode("abcXYZ0-9._~"), "abcXYZ0-9._~");
        assert_eq!(form_encode("a b&c=d"), "a%20b%26c%3Dd");
    }

    #[test]
    fn unknown_kind_has_no_live_fetch() {
        assert!(fetch_live_usage("kimi", "/tmp/does-not-matter").is_none());
        assert!(!kind_supports_live_usage("kimi"));
        assert!(kind_supports_live_usage("codex"));
        assert!(kind_supports_live_usage("claude"));
        assert!(kind_supports_live_usage("agy"));
        assert_eq!(usage_ttl("agy"), Duration::from_secs(600));
    }

    #[test]
    fn agy_usage_lines_become_used_windows() {
        // `agy -p /usage` on r2, 2026-12-02.
        let text = "Gemini Models\tWeekly Limit Remaining\t96%\t2026-12-08T20:10:03Z\n\
                    Gemini Models\tFive Hour Limit Remaining\t93%\t2026-12-02T06:10:03Z\n\
                    Claude and GPT models\tWeekly Limit Remaining\t0%\t1970-01-01T00:00:00Z\n\
                    not a quota line\n";
        let (usage, active) = parse_agy_usage(text).unwrap();
        let got: Vec<_> = usage
            .windows
            .iter()
            .map(|w| (w.label.as_str(), w.used_percent, w.resets_at.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("gemini weekly", Some(4.0), Some("2026-12-08T20:10:03Z")),
                ("gemini 5h", Some(7.0), Some("2026-12-02T06:10:03Z")),
                ("claude/gpt weekly", Some(100.0), None),
            ]
        );
        assert!(active, "Gemini is still usable with Claude/GPT used up");
        assert_eq!(usage.windows[2].status.as_deref(), Some("exhausted"));
        let (_, active) =
            parse_agy_usage("Gemini Models\tFive Hour Limit Remaining\t0%\tx\n").unwrap();
        assert!(!active, "every group used up");
        assert_eq!(usage.source.as_deref(), Some("live"));
        assert!(parse_agy_usage("Error: /usage failed: deadline exceeded").is_none());
    }

    #[test]
    fn agy_home_comes_from_the_account_config_dir() {
        // Absolute on every platform (`/srv/…` is not absolute on Windows), and never the
        // real HOME, which other tests may change while this one runs.
        let base = std::env::temp_dir().join("herdr-agy-home-test");
        let (user_home, cwd) = (base.join("user"), base.join("cwd"));
        let home = |dir: &str| resolve_agy_home(dir, Some(&user_home), Some(&cwd));
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let custom = base.join("agy-b");
        let agy_dir = custom.join(".gemini").join("antigravity-cli");
        let sep = std::path::MAIN_SEPARATOR;

        // No config_dir: the user's own home.
        assert_eq!(home(""), Some(user_home.clone()));
        assert_eq!(home("  "), Some(user_home.clone()));
        // agy's own directory: the home is two levels up.
        assert_eq!(home("~"), Some(user_home.clone()));
        assert_eq!(home("~/.gemini/antigravity-cli"), Some(user_home.clone()));
        assert_eq!(
            home("~/.agy-b/.gemini/antigravity-cli"),
            Some(user_home.join(".agy-b"))
        );
        assert_eq!(home(&text(&agy_dir)), Some(custom.clone()));
        assert_eq!(
            home(&format!("{}{sep}", text(&agy_dir))),
            Some(custom.clone())
        );
        // Anything else is the home itself, without a trailing separator.
        assert_eq!(home(&text(&custom)), Some(custom.clone()));
        let trailing = home(&format!("{}{sep}", text(&custom))).unwrap();
        assert_eq!(trailing, custom);
        assert!(!text(&trailing).ends_with(['/', '\\']));
        let not_agy = custom.join("antigravity-cli");
        assert_eq!(home(&text(&not_agy)), Some(not_agy));
        // A relative path is taken from the server's working directory.
        assert_eq!(home(".gemini/antigravity-cli"), Some(cwd.clone()));
        assert_eq!(home("agy-b"), Some(cwd.join("agy-b")));
        assert_eq!(
            home("~agy"),
            Some(cwd.join("~agy")),
            "only `~` or `~/` is the home"
        );

        // A path with nothing to resolve it against names no home.
        let unresolved = |dir: &str| resolve_agy_home(dir, None, None);
        assert_eq!(unresolved(""), None);
        assert_eq!(unresolved("~/.agy-b"), None);
        assert_eq!(unresolved("agy-b"), None);
        assert_eq!(unresolved(&text(&custom)), Some(custom.clone()));
    }

    #[test]
    fn ttl_is_per_kind() {
        assert_eq!(usage_ttl("codex"), USAGE_CODEX_TTL);
        assert_eq!(usage_ttl("claude"), USAGE_CLAUDE_TTL);
    }

    #[test]
    fn window_label_derives_from_duration() {
        assert_eq!(window_label_from_seconds(18000), "5h");
        assert_eq!(window_label_from_seconds(604800), "weekly");
        assert_eq!(window_label_from_seconds(3600), "1h");
        assert_eq!(window_label_from_seconds(86400), "1d");
        assert_eq!(window_label_from_seconds(259200), "3d");
        assert_eq!(window_label_from_seconds(1800), "30m");
    }

    #[test]
    fn codex_weekly_only_labels_the_window_weekly() {
        // A pro plan: the primary window is the 7-day one (604800s), no secondary.
        // The label must derive from the duration, not the position (was "5h").
        let body = serde_json::json!({
            "plan_type": "pro",
            "email": "user@example.com",
            "rate_limit": {
                "limit_reached": false,
                "primary_window": {"used_percent": 63.0, "limit_window_seconds": 604800, "reset_at": 1_789_827_841i64},
                "secondary_window": serde_json::Value::Null
            }
        });
        let (usage, active) = parse_codex_usage(&body).expect("fixture should parse");
        assert!(active);
        assert_eq!(usage.windows.len(), 1, "only the weekly window is present");
        assert_eq!(usage.windows[0].label, "weekly");
        assert_eq!(usage.windows[0].used_percent, Some(63.0));
    }

    #[test]
    fn claude_persist_rewrites_only_token_fields_and_preserves_the_rest() {
        let dir = std::env::temp_dir().join(format!("herdr-persist-test-{}", unique_suffix()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let creds_path = dir.join(".credentials.json");
        let original = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "OLD_ACCESS",
                "refreshToken": "OLD_REFRESH",
                "expiresAt": 1_000_000i64,
                "scopes": ["user:inference"],
                "subscriptionType": "max",
                "rateLimitTier": "default_claude_max_20x"
            },
            "otherTopLevel": "keep-me"
        });
        std::fs::write(&creds_path, serde_json::to_string(&original).unwrap()).expect("seed");

        // A refresh that rotates the token and returns a 1h expiry.
        let refreshed = serde_json::json!({
            "access_token": "NEW_ACCESS",
            "refresh_token": "NEW_REFRESH",
            "expires_in": 3600u64
        });
        persist_claude_tokens(&creds_path, &original, &refreshed);

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&creds_path).unwrap()).unwrap();
        let oauth = &written["claudeAiOauth"];
        assert_eq!(oauth["accessToken"], "NEW_ACCESS");
        assert_eq!(oauth["refreshToken"], "NEW_REFRESH");
        // expiresAt rewritten to a future epoch-ms (now + ~1h), well past the old value.
        let exp = oauth["expiresAt"].as_u64().expect("expiresAt is a number");
        assert!(
            exp > now_epoch_ms().unwrap(),
            "expiresAt must be in the future"
        );
        // Untouched fields survive verbatim.
        assert_eq!(oauth["scopes"], serde_json::json!(["user:inference"]));
        assert_eq!(oauth["subscriptionType"], "max");
        assert_eq!(oauth["rateLimitTier"], "default_claude_max_20x");
        assert_eq!(written["otherTopLevel"], "keep-me");

        // A refresh WITHOUT a rotated refresh_token keeps the existing one.
        let no_rotate = serde_json::json!({ "access_token": "NEWER", "expires_in": 3600u64 });
        persist_claude_tokens(&creds_path, &written, &no_rotate);
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&creds_path).unwrap()).unwrap();
        assert_eq!(after["claudeAiOauth"]["accessToken"], "NEWER");
        assert_eq!(
            after["claudeAiOauth"]["refreshToken"], "NEW_REFRESH",
            "an absent refresh_token must not wipe the stored one"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
