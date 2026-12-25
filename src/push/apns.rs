//! APNs HTTP/2 delivery for one alert to one device token.
//!
//! Delivery shells out to `curl --http2` (mirroring `herdr update`) so Herdr
//! adds no in-process HTTP/TLS stack. The auth JWT (team-wide, ~60 min) and the
//! JSON payload are secrets-adjacent, so they are NOT placed on curl's argv
//! (which is world-readable via `/proc/<pid>/cmdline` to any same-user process,
//! including agent panes Herdr spawns). Instead they are passed through a curl
//! config document fed on stdin via `--config -`. The config/argv builders and
//! the status classifier are pure functions, unit-tested without spawning curl.
//!
//! Follow-up (not in this change): set `apns-collapse-id` to coalesce repeated
//! alerts for the same pane.

use std::io::{Read, Write};
use std::process::{Child, Stdio};

use super::{PushKind, PushNotification};

const PROD_HOST: &str = "https://api.push.apple.com";
const SANDBOX_HOST: &str = "https://api.sandbox.push.apple.com";

/// curl writes the numeric HTTP status after the (small) APNs JSON body, on its
/// own line, so the trailing line of stdout is the status and the line(s) before
/// it are the body used to surface the APNs `reason`.
const HTTP_CODE_WRITEOUT: &str = "\n%{http_code}";

/// Outcome of a single delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeliveryOutcome {
    Delivered,
    /// APNs reported the token as permanently unregistered (410) — prune it.
    PruneToken,
    /// APNs rejected the auth token (403: InvalidProviderToken / clock skew /
    /// wrong key id or team id). The cached JWT should be cleared and re-minted.
    AuthExpired,
    /// Transient or unexpected failure — keep the token, log, and move on.
    Failed,
}

/// Map a Herdr agent transition to the APNs alert body. `pane_id`/`workspace_id`
/// are the public API ids so the mobile client can deep-link. `session` names the
/// herdr session that sent it (`default` for the unnamed one): pane ids repeat
/// across sessions, so the client needs it to open the right pane.
pub(super) fn payload_body(notification: &PushNotification) -> String {
    let session = crate::session::active_name();
    payload_body_in(
        notification,
        session
            .as_deref()
            .unwrap_or(crate::session::DEFAULT_SESSION_NAME),
        crate::persist::machine::get_or_create,
    )
}

/// `machine_id` is read only for a `Feed` alert.
fn payload_body_in(
    notification: &PushNotification,
    session: &str,
    machine_id: impl FnOnce() -> String,
) -> String {
    let mut payload = serde_json::json!({
        "aps": {
            "alert": {
                "title": notification.title,
                "body": notification.body,
            },
            "sound": "default",
        },
        "pane_id": notification.pane_id,
        "workspace_id": notification.workspace_id,
        "session": session,
    });
    // A gram alert carries the `gram` marker; its `pane_id` names the local
    // agent that sent it (empty for a relayed one), and a tap opens that agent.
    // An agent alert names
    // its kind, agent and question top-level, and is mutable so the notification
    // service extension can hand them to the home-screen widgets.
    let kind = match notification.kind {
        PushKind::Gram | PushKind::Feed | PushKind::GuestDevice => None,
        PushKind::NeedsInput => Some("needs_input"),
        PushKind::Finished => Some("finished"),
        PushKind::Died => Some("died"),
    };
    match kind {
        // A new card opens that card; an urgent one breaks through Focus.
        None if notification.kind == PushKind::Feed => {
            if let Some(feed) = &notification.feed {
                payload["feed"] = serde_json::json!(feed.card);
                // The `origin_machine_id` this server reports in `agent.list`, so HerdrUp
                // opens the card on the machine that sent it.
                payload["feed_machine"] = serde_json::json!(machine_id());
                if let Some(generation) = &feed.generation {
                    payload["feed_generation"] = serde_json::json!(generation);
                }
                if let Some(answer) = &feed.overdue_answer {
                    payload["feed_overdue"] = serde_json::json!(true);
                    payload["feed_answer"] = serde_json::json!(answer);
                }
                // Mutable so HerdrUp's notification service hands the count to its widget.
                payload["pending_cards"] = serde_json::json!(feed.pending);
                // HerdrUp's icon badge: iOS sets it itself, with the app closed.
                payload["aps"]["badge"] = serde_json::json!(feed.pending);
                payload["aps"]["mutable-content"] = serde_json::json!(1);
                if feed.urgent {
                    payload["aps"]["interruption-level"] = serde_json::json!("time-sensitive");
                }
            }
        }
        None => payload["gram"] = serde_json::Value::Bool(true),
        Some(kind) => {
            payload["kind"] = serde_json::json!(kind);
            payload["agent"] = serde_json::json!(notification.agent);
            if let Some(request) = &notification.request {
                payload["request"] = serde_json::json!(request);
            }
            payload["aps"]["mutable-content"] = serde_json::json!(1);
        }
    }
    // A guest added a device: the alert opens the owner's guest list, not a
    // pane.
    if notification.kind == PushKind::GuestDevice {
        payload["guests"] = serde_json::Value::Bool(true);
    }
    // An answerable question (herdr#309): the phone shows the options as
    // notification actions and answers with `agent.answer`. A form ask
    // offers one "Accept recommendations" action (`agent.answer_form` with
    // `values: {}`) when every required field has a default.
    if let Some(ask) = &notification.ask {
        let (body, category) = match &ask.form {
            Some(form) => (
                super::ask::form_body(form),
                form.accept_defaults.then_some(super::ask::FORM_CATEGORY),
            ),
            None => (ask.question.clone(), Some(super::ask::CATEGORY)),
        };
        payload["aps"]["alert"] = serde_json::json!({
            "title": format!("{} asks", ask.agent),
            "body": body,
        });
        if let Some(category) = category {
            payload["aps"]["category"] = serde_json::json!(category);
        }
        payload["aps"]["mutable-content"] = serde_json::json!(1);
        payload["herdr_ask"] = serde_json::json!(ask);
    }
    // iOS plays it at full volume through silent mode and Focus once the owner allows
    // HerdrUp critical alerts. Mutable so HerdrUp's notification service extension can
    // fall back to time-sensitive while they are not allowed.
    if notification.critical {
        payload["aps"]["sound"] =
            serde_json::json!({"critical": 1, "name": "default", "volume": 1.0});
        payload["aps"]["interruption-level"] = serde_json::json!("critical");
        payload["aps"]["mutable-content"] = serde_json::json!(1);
    }
    payload.to_string()
}

/// A push that only sets HerdrUp's icon badge to `cards`, with no banner and no sound: for
/// a count that moved without a new card. iOS applies it with the app closed (0 clears
/// the badge). Sent as an `alert` push, Apple's type for "an alert, badge, or sound".
pub(super) fn badge_payload(cards: usize) -> String {
    serde_json::json!({ "aps": { "badge": cards } }).to_string()
}

fn device_url(sandbox: bool, device_token: &str) -> String {
    let host = if sandbox { SANDBOX_HOST } else { PROD_HOST };
    format!("{host}/3/device/{device_token}")
}

/// The non-sensitive curl argv. The JWT, headers, url, and payload are delivered
/// out-of-band via the stdin config (`--config -`) so no secret lands on argv.
pub(super) fn build_curl_argv() -> Vec<String> {
    vec![
        "--http2".to_string(),
        "-s".to_string(),
        "--connect-timeout".to_string(),
        "10".to_string(),
        "--max-time".to_string(),
        "20".to_string(),
        "-w".to_string(),
        HTTP_CODE_WRITEOUT.to_string(),
        "--config".to_string(),
        "-".to_string(),
    ]
}

/// Escape a value for a curl config double-quoted string. curl un-escapes `\\`
/// and `\"` inside quotes, so backslashes MUST be escaped before double-quotes
/// (order matters — escaping quotes first would then double-escape the added
/// backslashes). The JSON payload contains `"`, so this has to be exact.
pub(super) fn quote_config_value(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Build the curl config document (one directive per line) that carries the url, method,
/// headers (including the bearer JWT + `apns-push-type` / `apns-priority`), and JSON body.
/// Pure: no I/O, so the escaping and header set can be asserted directly. An alert uses
/// `"alert"` / `"10"`; a Live Activity UPDATE uses `"liveactivity"` / `"5"`.
pub(super) fn build_curl_config_typed(
    url: &str,
    jwt: &str,
    topic: &str,
    push_type: &str,
    priority: &str,
    payload: &str,
) -> String {
    let mut config = String::new();
    config.push_str(&format!("url = {}\n", quote_config_value(url)));
    config.push_str("request = \"POST\"\n");
    config.push_str(&format!(
        "header = {}\n",
        quote_config_value(&format!("authorization: bearer {jwt}"))
    ));
    config.push_str(&format!(
        "header = {}\n",
        quote_config_value(&format!("apns-topic: {topic}"))
    ));
    config.push_str(&format!(
        "header = {}\n",
        quote_config_value(&format!("apns-push-type: {push_type}"))
    ));
    config.push_str(&format!(
        "header = {}\n",
        quote_config_value(&format!("apns-priority: {priority}"))
    ));
    config.push_str(&format!("data = {}\n", quote_config_value(payload)));
    config
}

/// The APNs payload for a Live Activity UPDATE push. `content_state` is the widget's
/// dynamic ContentState — its keys must match the app's `AgentActivityAttributes.State`
/// (headline / status / needsYouCount / workingCount / totalCount). `timestamp` is Unix
/// seconds; Apple uses it to order updates and drop stale ones.
pub(super) fn live_activity_payload(content_state: &serde_json::Value, timestamp: u64) -> String {
    serde_json::json!({
        "aps": {
            "timestamp": timestamp,
            "event": "update",
            "content-state": content_state,
        }
    })
    .to_string()
}

/// Split curl's combined stdout into `(body, status)`. `stdout` is
/// `<body>\n<http_code>`.
pub(super) fn split_body_status(stdout: &str) -> (&str, &str) {
    let stdout = stdout.trim_end();
    match stdout.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim()),
        None => ("", stdout.trim()),
    }
}

/// Extract the APNs `reason` string from a `{"reason":"..."}` error body.
fn reason_from_body(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
}

fn classify_status(status: &str) -> DeliveryOutcome {
    match status {
        "200" => DeliveryOutcome::Delivered,
        // 410 Unregistered is Apple's one documented permanent "token is dead"
        // signal. A 400 BadDeviceToken can also mean the token was minted for
        // the OTHER environment (prod vs sandbox), so pruning on it would delete
        // every token when `push.sandbox` is misconfigured — treat it as Failed.
        "410" => DeliveryOutcome::PruneToken,
        "403" => DeliveryOutcome::AuthExpired,
        _ => DeliveryOutcome::Failed,
    }
}

/// Like [`classify_status`], with the APNs `reason`: a token minted for another app
/// (`DeviceTokenNotForTopic`) can never take this host's topic, so it is dropped too
/// rather than retried on every Live Activity tick. A wrong `push.topic` would drop
/// every token, but such a config delivers nothing, and HerdrUp registers its device
/// and Live Activity tokens again on its next connect.
fn classify_response(status: &str, reason: Option<&str>) -> DeliveryOutcome {
    match (status, reason) {
        ("400", Some("DeviceTokenNotForTopic")) => DeliveryOutcome::PruneToken,
        _ => classify_status(status),
    }
}

/// The last six characters of a token, to tell devices apart in the log. Tokens are
/// not secrets, but the log needs no more of them.
fn token_tail(token: &str) -> &str {
    token
        .char_indices()
        .rev()
        .nth(5)
        .map_or(token, |(index, _)| &token[index..])
}

/// Classify curl's combined output. Test-only convenience that mirrors what
/// `deliver_one` does (split then classify) so the end-to-end parsing is
/// unit-tested; production splits once to also surface the reason.
#[cfg(test)]
fn classify(stdout: &str) -> DeliveryOutcome {
    let (_, status) = split_body_status(stdout);
    classify_status(status)
}

/// Deliver one alert to one device token by spawning curl and feeding the
/// sensitive directives on stdin. Best-effort: any spawn/IO failure is logged
/// and treated as a transient failure (token kept).
pub(super) fn deliver_one(
    device_token: &str,
    jwt: &str,
    topic: &str,
    sandbox: bool,
    payload: &str,
) -> DeliveryOutcome {
    deliver_one_typed(device_token, jwt, topic, sandbox, "alert", "10", payload)
}

/// Like [`deliver_one`] but with an explicit `apns-push-type` + `apns-priority`, so a
/// Live Activity update (`"liveactivity"` / `"5"`) reuses the exact same curl/stdin
/// delivery + status classification as an alert.
pub(super) fn deliver_one_typed(
    device_token: &str,
    jwt: &str,
    topic: &str,
    sandbox: bool,
    push_type: &str,
    priority: &str,
    payload: &str,
) -> DeliveryOutcome {
    let url = device_url(sandbox, device_token);
    let config = build_curl_config_typed(&url, jwt, topic, push_type, priority, payload);

    let Some(stdout) = run_curl_with_stdin_config(&config) else {
        return DeliveryOutcome::Failed;
    };
    let (body, status) = split_body_status(&stdout);
    let reason = reason_from_body(body);
    let outcome = classify_response(status, reason.as_deref());
    let token = token_tail(device_token);
    match outcome {
        // Alerts are rare (one per new card), so each accepted one is logged: the log
        // is the only record that a push reached Apple. Live Activity updates are not.
        DeliveryOutcome::Delivered if push_type == "alert" => {
            tracing::info!(push_type, token, "apns push accepted");
        }
        DeliveryOutcome::Delivered => {}
        // Status and APNs reason are diagnostics, not secrets.
        _ => tracing::warn!(
            push_type,
            token,
            status = %status,
            reason = %reason.as_deref().unwrap_or("unknown"),
            "apns push delivery rejected"
        ),
    }
    outcome
}

/// Upper bound on curl's stdout. A response is a small JSON body plus the status
/// line; the relay URL is configurable, so a faulty or hostile endpoint must not
/// be able to grow the daemon's memory without limit.
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;

/// Spawn curl with the fixed [`build_curl_argv`] and feed `config` on stdin, so
/// url, headers and body never reach argv. Returns curl's stdout
/// (`<body>\n<http_code>`), or `None` after logging a spawn/IO failure or an
/// oversized response. stderr goes to null, so curl never blocks on it.
pub(super) fn run_curl_with_stdin_config(config: &str) -> Option<String> {
    let mut child = match crate::noninteractive_process::curl_command()
        .args(build_curl_argv())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            tracing::warn!(error = %err, "push curl failed to spawn");
            return None;
        }
    };

    // Write the config to stdin and close it (EOF) before draining stdout. The
    // config is tiny and curl reads it fully before issuing the request, so this
    // cannot deadlock.
    {
        let Some(mut stdin) = child.stdin.take() else {
            tracing::warn!("push curl child stdin was unavailable");
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        if let Err(err) = stdin.write_all(config.as_bytes()) {
            tracing::warn!(error = %err, "failed to write curl config to stdin");
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
    }

    collect_capped_stdout(child, MAX_RESPONSE_BYTES)
}

/// Read at most `cap` bytes of `child`'s stdout, then reap it. Output past the
/// cap kills the child and yields `None`; none of the remote bytes are logged.
fn collect_capped_stdout(mut child: Child, cap: u64) -> Option<String> {
    let Some(stdout) = child.stdout.take() else {
        tracing::warn!("push curl child stdout was unavailable");
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    match read_capped(stdout, cap) {
        Ok(Some(bytes)) => {
            if let Err(err) = child.wait() {
                tracing::warn!(error = %err, "failed to reap curl");
            }
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        Ok(None) => {
            tracing::warn!(
                cap_bytes = cap,
                "push response exceeded the size cap; dropped"
            );
            let _ = child.kill();
            let _ = child.wait();
            None
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to collect curl output");
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

/// All of `reader` when it ends within `cap` bytes, or `None` once it exceeds
/// the cap. Reads at most `cap + 1` bytes either way.
fn read_capped(reader: impl Read, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    reader.take(cap + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= cap).then_some(bytes))
}

#[cfg(test)]
mod tests {
    use super::super::PushKind;
    use super::*;

    fn sample_notification() -> PushNotification {
        PushNotification {
            turn_origin: None,
            title: "claude finished".to_string(),
            body: "herdr · 1".to_string(),
            pane_id: "w1-1".to_string(),
            workspace_id: "w_1".to_string(),
            kind: PushKind::Finished,
            agent: "claude".to_string(),
            request: None,
            critical: false,
            #[cfg(unix)]
            guest_scope: None,
            ask_source: None,
            ask: None,
            feed: None,
        }
    }

    fn machine() -> String {
        "machine_test".into()
    }

    #[test]
    fn payload_body_carries_alert_sound_and_public_ids() {
        let payload: serde_json::Value =
            serde_json::from_str(&payload_body(&sample_notification())).unwrap();
        assert_eq!(payload["aps"]["alert"]["title"], "claude finished");
        assert_eq!(payload["aps"]["alert"]["body"], "herdr · 1");
        assert_eq!(payload["aps"]["sound"], "default");
        assert_eq!(payload["pane_id"], "w1-1");
        assert_eq!(payload["workspace_id"], "w_1");
        // Agent-transition alerts carry no gram marker.
        assert!(payload.get("gram").is_none());
        // Nor, without a pending ask, any question.
        assert!(payload.get("herdr_ask").is_none());
        assert!(payload["aps"].get("category").is_none());
        // It names its kind and agent for the notification service extension, and
        // carries no request: the body is the workspace fallback, not a question.
        assert_eq!(payload["aps"]["mutable-content"], 1);
        assert_eq!(payload["kind"], "finished");
        assert_eq!(payload["agent"], "claude");
        assert!(payload.get("request").is_none());
    }

    #[test]
    fn a_critical_alert_sounds_through_silent_mode() {
        let mut notification = sample_notification();
        let normal: serde_json::Value = serde_json::from_str(&payload_body(&notification)).unwrap();
        assert_eq!(normal["aps"]["sound"], "default");
        assert!(normal["aps"].get("interruption-level").is_none());

        notification.critical = true;
        let critical: serde_json::Value =
            serde_json::from_str(&payload_body(&notification)).unwrap();
        assert_eq!(critical["aps"]["interruption-level"], "critical");
        assert_eq!(critical["aps"]["sound"]["critical"], 1);
        assert_eq!(critical["aps"]["sound"]["name"], "default");
        assert_eq!(critical["aps"]["sound"]["volume"], 1.0);
        assert_eq!(critical["aps"]["mutable-content"], 1);
    }

    #[test]
    fn payload_body_carries_a_needs_input_request() {
        let mut notification = sample_notification();
        notification.kind = PushKind::NeedsInput;
        notification.title = "claude needs attention".to_string();
        notification.body = "Bash command git push Do you want to proceed?".to_string();
        notification.request = Some("Bash command\ngit push\nDo you want to proceed?".to_string());
        let payload: serde_json::Value =
            serde_json::from_str(&payload_body(&notification)).unwrap();
        assert_eq!(payload["kind"], "needs_input");
        assert_eq!(payload["agent"], "claude");
        assert_eq!(
            payload["request"],
            "Bash command\ngit push\nDo you want to proceed?"
        );
        assert_eq!(payload["aps"]["alert"]["title"], "claude needs attention");
        assert_eq!(payload["aps"]["mutable-content"], 1);

        notification.kind = PushKind::Died;
        notification.request = None;
        let died: serde_json::Value = serde_json::from_str(&payload_body(&notification)).unwrap();
        assert_eq!(died["kind"], "died");
        assert!(died.get("request").is_none());
    }

    #[test]
    fn payload_body_names_the_sending_session() {
        let named: serde_json::Value =
            serde_json::from_str(&payload_body_in(&sample_notification(), "bot-r", machine))
                .unwrap();
        assert_eq!(named["session"], "bot-r");
        assert_eq!(named["pane_id"], "w1-1");
        let default: serde_json::Value =
            serde_json::from_str(&payload_body_in(&sample_notification(), "default", machine))
                .unwrap();
        assert_eq!(default["session"], "default");
    }

    #[test]
    fn payload_body_marks_gram_alerts() {
        let mut notification = sample_notification();
        notification.kind = PushKind::Gram;
        notification.pane_id = String::new();
        notification.workspace_id = String::new();
        let payload: serde_json::Value =
            serde_json::from_str(&payload_body(&notification)).unwrap();
        assert_eq!(payload["gram"], serde_json::Value::Bool(true));
        // A gram is not an agent alert: no kind, agent or extension hook.
        assert!(payload.get("kind").is_none());
        assert!(payload.get("agent").is_none());
        assert!(payload["aps"].get("mutable-content").is_none());
    }

    #[test]
    fn an_overdue_alert_uses_a_try_only_when_it_is_sent_to_a_device() {
        use super::super::{overdue_key, plan_alerts, unplanned, PushConfig};
        use crate::persist::devices::RegisteredDevice;
        let answer = "1800000000-0000000000000001";
        let mut overdue = sample_notification();
        overdue.kind = PushKind::Feed;
        overdue.pane_id = String::new();
        overdue.feed = Some(super::super::PushFeed {
            card: format!("fleet/q-1/{answer}"),
            generation: None,
            urgent: false,
            pending: 0,
            overdue_answer: Some(answer.into()),
        });
        let mut new_card = overdue.clone();
        new_card.feed.as_mut().unwrap().card = "fleet/q-2".into();
        new_card.feed.as_mut().unwrap().overdue_answer = None;
        let notifications = vec![new_card, overdue];
        let claimed: Vec<_> = notifications.iter().filter_map(overdue_key).collect();
        let key = ("fleet".to_owned(), "q-1".to_owned(), answer.to_owned());
        assert_eq!(claimed, vec![key.clone()]);
        let cfg = PushConfig {
            enabled: true,
            key_path: Some("/tmp/AuthKey.p8".into()),
            key_id: Some("ABC123DEFG".into()),
            team_id: Some("TEAM123456".into()),
            topic: Some("com.example.herdr".into()),
            ..PushConfig::default()
        };
        let phone = |feed: bool| RegisteredDevice {
            notify_finishes_mine_only: false,
            device_token: "token".into(),
            platform: "ios".into(),
            notify_needs_input: feed,
            notify_dies: false,
            notify_finishes: false,
            notify_gram: false,
            muted_panes: Vec::new(),
            registered_unix_ms: 0,
            relay_capability: None,
        };
        // No phone, or none that takes Feed alerts: the try is given back.
        for devices in [vec![], vec![phone(false)]] {
            let plan = plan_alerts(&cfg, &notifications, &devices);
            assert_eq!(
                unplanned(claimed.clone(), &notifications, &plan),
                vec![key.clone()]
            );
        }
        let devices = vec![phone(true)];
        let plan = plan_alerts(&cfg, &notifications, &devices);
        assert!(unplanned(claimed, &notifications, &plan).is_empty());
    }

    #[test]
    fn payload_body_opens_a_new_card_time_sensitive_only_when_urgent() {
        let mut notification = sample_notification();
        notification.kind = PushKind::Feed;
        notification.pane_id = String::new();
        notification.feed = Some(super::super::PushFeed {
            card: "fleet/q-1".into(),
            generation: Some("g-7".into()),
            urgent: false,
            pending: 3,
            overdue_answer: None,
        });
        let normal: serde_json::Value =
            serde_json::from_str(&payload_body_in(&notification, "default", machine)).unwrap();
        assert_eq!(normal["feed"], "fleet/q-1");
        assert_eq!(normal["feed_generation"], "g-7");
        assert_eq!(normal["feed_machine"], "machine_test");
        assert!(normal.get("feed_overdue").is_none());
        assert_eq!(normal["pending_cards"], 3);
        assert_eq!(
            normal["aps"]["badge"], 3,
            "the icon badge comes with the alert"
        );
        assert_eq!(
            badge_payload(0),
            r#"{"aps":{"badge":0}}"#,
            "and alone: no alert"
        );
        assert_eq!(normal["aps"]["mutable-content"], 1);
        assert!(normal["aps"].get("interruption-level").is_none());
        notification.feed.as_mut().unwrap().urgent = true;
        let payload: serde_json::Value =
            serde_json::from_str(&payload_body_in(&notification, "default", machine)).unwrap();
        assert_eq!(payload["feed"], "fleet/q-1");
        assert_eq!(payload["aps"]["interruption-level"], "time-sensitive");
        assert!(payload.get("gram").is_none());
        assert!(payload.get("kind").is_none());
    }

    #[test]
    fn only_feed_alerts_name_this_servers_origin_machine_id() {
        let mut notification = sample_notification();
        let agent: serde_json::Value = serde_json::from_str(&payload_body(&notification)).unwrap();
        assert!(agent.get("feed_machine").is_none());
        notification.kind = PushKind::Feed;
        notification.feed = Some(super::super::PushFeed {
            card: "fleet/q-1".into(),
            generation: None,
            urgent: false,
            pending: 1,
            overdue_answer: None,
        });
        let feed: serde_json::Value = serde_json::from_str(&payload_body(&notification)).unwrap();
        assert_eq!(
            feed["feed_machine"],
            crate::persist::machine::get_or_create()
        );
        assert_eq!(feed["feed"], "fleet/q-1");
        assert!(feed.get("feed_generation").is_none());
    }

    #[test]
    fn overdue_receipt_alert_links_to_card_without_reply_actions() {
        let mut notification = sample_notification();
        notification.kind = PushKind::Feed;
        notification.feed = Some(super::super::PushFeed {
            card: "fleet/q/answer".into(),
            generation: Some("g-1".into()),
            urgent: false,
            pending: 0,
            overdue_answer: Some("answer".into()),
        });
        let payload: serde_json::Value =
            serde_json::from_str(&payload_body_in(&notification, "default", machine)).unwrap();
        assert_eq!(payload["feed"], "fleet/q/answer");
        assert_eq!(payload["feed_overdue"], true);
        assert_eq!(payload["feed_answer"], "answer");
        assert_eq!(payload["feed_generation"], "g-1");
        assert_eq!(payload["feed_machine"], "machine_test");
        assert_eq!(payload["aps"]["badge"], 0);
        assert!(payload["aps"].get("category").is_none());
        assert!(payload.get("herdr_ask").is_none());
    }

    #[test]
    fn payload_body_turns_a_pending_ask_into_an_actionable_question() {
        let mut notification = sample_notification();
        notification.kind = PushKind::NeedsInput;
        notification.ask = Some(super::super::PushAsk {
            agent: "jarvis".into(),
            pane_id: "w1-1".into(),
            machine_id: "machine-1".into(),
            ask_id: "call_7".into(),
            question: "Ship it?".into(),
            options: vec!["Yes".into(), "No".into()],
            form: None,
        });
        let payload: serde_json::Value =
            serde_json::from_str(&payload_body(&notification)).unwrap();
        assert_eq!(
            payload["aps"],
            serde_json::json!({
                "alert": {"title": "jarvis asks", "body": "Ship it?"},
                "sound": "default",
                "category": "herdr.ask",
                "mutable-content": 1,
            })
        );
        assert_eq!(
            payload["herdr_ask"],
            serde_json::json!({
                "agent": "jarvis",
                "pane_id": "w1-1",
                "machine_id": "machine-1",
                "ask_id": "call_7",
                "question": "Ship it?",
                "options": ["Yes", "No"],
            })
        );
        assert_eq!(payload["pane_id"], "w1-1");
    }

    #[test]
    fn live_activity_payload_carries_event_timestamp_and_content_state() {
        let content_state = serde_json::json!({ "headline": "claude", "status": "working" });
        let payload: serde_json::Value =
            serde_json::from_str(&live_activity_payload(&content_state, 1_700_000_000)).unwrap();
        assert_eq!(payload["aps"]["event"], "update");
        assert_eq!(payload["aps"]["timestamp"], 1_700_000_000u64);
        assert_eq!(payload["aps"]["content-state"]["headline"], "claude");
        assert_eq!(payload["aps"]["content-state"]["status"], "working");
    }

    #[test]
    fn build_curl_config_typed_sets_live_activity_headers() {
        let config = build_curl_config_typed(
            "https://api.push.apple.com/3/device/tok",
            "jwt",
            "com.example.herdr.push-type.liveactivity",
            "liveactivity",
            "5",
            "{}",
        );
        assert!(config.contains("header = \"apns-push-type: liveactivity\""));
        assert!(config.contains("header = \"apns-priority: 5\""));
        assert!(
            config.contains("header = \"apns-topic: com.example.herdr.push-type.liveactivity\"")
        );
    }

    #[test]
    fn quote_config_value_escapes_backslash_before_quote() {
        // Backslash must be escaped first; escaping the quote first would then
        // double-escape the inserted backslash.
        assert_eq!(quote_config_value(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[test]
    fn curl_config_carries_secrets_and_argv_does_not() {
        let payload = payload_body(&sample_notification());
        let url = device_url(false, "dev-token");
        let config = build_curl_config_typed(
            &url,
            "jwt-abc",
            "com.example.herdr",
            "alert",
            "10",
            &payload,
        );

        assert!(config.contains(&format!("url = \"{url}\"")));
        assert!(config.contains("request = \"POST\""));
        assert!(config.contains("header = \"authorization: bearer jwt-abc\""));
        assert!(config.contains("header = \"apns-topic: com.example.herdr\""));
        assert!(config.contains("header = \"apns-push-type: alert\""));
        assert!(config.contains("header = \"apns-priority: 10\""));
        assert!(config.contains("data = "));
        // The JSON payload's double-quotes are escaped for the config format.
        assert!(config.contains("\\\""));

        // The secret JWT and the payload must never appear on the argv.
        let argv = build_curl_argv();
        assert!(argv.iter().all(|arg| !arg.contains("jwt-abc")));
        assert!(!argv.contains(&payload));
        assert!(argv.contains(&"--config".to_string()));
        assert!(argv.contains(&"-".to_string()));
        assert!(argv.contains(&"--http2".to_string()));
        assert_eq!(
            argv[argv.iter().position(|arg| arg == "-w").unwrap() + 1],
            HTTP_CODE_WRITEOUT
        );
    }

    #[test]
    fn device_url_selects_host_by_environment() {
        assert_eq!(
            device_url(false, "tok"),
            "https://api.push.apple.com/3/device/tok"
        );
        assert_eq!(
            device_url(true, "tok"),
            "https://api.sandbox.push.apple.com/3/device/tok"
        );
    }

    #[test]
    fn classify_prunes_only_on_410_and_flags_403() {
        assert_eq!(classify("\n200"), DeliveryOutcome::Delivered);
        assert_eq!(
            classify("{\"reason\":\"Unregistered\"}\n410"),
            DeliveryOutcome::PruneToken
        );
        assert_eq!(
            classify("{\"reason\":\"InvalidProviderToken\"}\n403"),
            DeliveryOutcome::AuthExpired
        );
        // 400 BadDeviceToken is NOT a prune: a prod token hitting the sandbox
        // host (or vice-versa) returns this, and pruning would wipe every token.
        assert_eq!(
            classify("{\"reason\":\"BadDeviceToken\"}\n400"),
            DeliveryOutcome::Failed
        );
        assert_eq!(classify("\n500"), DeliveryOutcome::Failed);
        assert_eq!(classify(""), DeliveryOutcome::Failed);
    }

    #[test]
    fn a_token_for_another_app_is_dropped_but_bad_device_token_is_kept() {
        assert_eq!(
            classify_response("400", Some("DeviceTokenNotForTopic")),
            DeliveryOutcome::PruneToken
        );
        assert_eq!(
            classify_response("400", Some("BadDeviceToken")),
            DeliveryOutcome::Failed
        );
        assert_eq!(classify_response("410", None), DeliveryOutcome::PruneToken);
        assert_eq!(classify_response("200", None), DeliveryOutcome::Delivered);
        assert_eq!(token_tail("abcdef0123456789"), "456789");
        assert_eq!(token_tail("abc"), "abc");
    }

    #[test]
    fn reason_from_body_extracts_apns_reason() {
        assert_eq!(
            reason_from_body("{\"reason\":\"BadDeviceToken\"}").as_deref(),
            Some("BadDeviceToken")
        );
        assert_eq!(reason_from_body("").as_deref(), None);
        assert_eq!(reason_from_body("not json").as_deref(), None);
    }

    #[test]
    fn read_capped_stops_one_byte_past_the_cap() {
        assert_eq!(read_capped(&b"abc"[..], 3).unwrap(), Some(b"abc".to_vec()));
        assert_eq!(read_capped(&b"abcd"[..], 3).unwrap(), None);

        // An endless reader stops after cap + 1 bytes instead of buffering forever.
        let mut endless = std::io::repeat(b'x');
        assert_eq!(read_capped(&mut endless, 1024).unwrap(), None);
        let mut counted = CountingReader::default();
        assert_eq!(read_capped(&mut counted, 1024).unwrap(), None);
        assert_eq!(counted.read, 1025);
    }

    #[derive(Default)]
    struct CountingReader {
        read: u64,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            buf.fill(b'x');
            self.read += buf.len() as u64;
            Ok(buf.len())
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn oversized_child_output_is_dropped_and_the_child_reaped() {
        // `yes` writes forever; without the cap this would never return.
        let child = std::process::Command::new("yes")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        assert_eq!(collect_capped_stdout(child, MAX_RESPONSE_BYTES), None);
        // Reaped: no zombie is left behind under this pid.
        assert!(!is_zombie(pid));
    }

    #[cfg(unix)]
    #[test]
    fn small_child_output_is_returned() {
        let child = std::process::Command::new("printf")
            .arg("{}\\n200")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = collect_capped_stdout(child, MAX_RESPONSE_BYTES).unwrap();
        assert_eq!(split_body_status(&stdout), ("{}", "200"));
    }

    /// True while `pid` exists as an unreaped zombie. A reaped pid has no /proc entry.
    #[cfg(target_os = "linux")]
    fn is_zombie(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|stat| {
                stat.rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
            })
            .unwrap_or(false)
    }
}
