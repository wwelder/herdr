//! The origin and the outbound proxy both enforce transcript privacy. A
//! relayed response may come from an older server. Project the wire page so
//! unknown entry kinds and other additive fields survive unchanged.
use super::{error_response_json, ConnectionPrincipal};
use crate::platform::FencePeer;
use serde_json::Value;
use std::collections::HashSet;

pub(super) fn for_caller(
    id: &str,
    line: String,
    principal: &ConnectionPrincipal,
    fence: FencePeer,
) -> String {
    if matches!(principal, ConnectionPrincipal::Owner) && fence == FencePeer::Unfenced {
        line
    } else {
        non_owner(id, line)
    }
}

/// Remove whole entries, including the legacy body, and publish only resent
/// ids that remain on this page. Guests apply their stricter projection next.
pub(super) fn non_owner(id: &str, line: String) -> String {
    let invalid = || {
        error_response_json(
            id.to_owned(),
            "invalid_response",
            "could not project transcript response".into(),
        )
    };
    let Ok(mut response) = serde_json::from_str::<Value>(&line) else {
        return invalid();
    };
    let Some(page) = response.get_mut("result") else {
        return line;
    };
    let Some(entries) = page.get_mut("entries").and_then(Value::as_array_mut) else {
        return if page["type"] == "agent_transcript" {
            invalid()
        } else {
            line
        };
    };
    let count = entries.len();
    entries.retain(|entry| !is_voice_note(entry));
    let mut changed = entries.len() != count;
    if page.get("resent").is_some_and(|ids| !ids.is_null()) {
        let mut resent = page["resent"].take();
        let Some(ids) = resent.as_array_mut() else {
            return invalid();
        };
        let visible: HashSet<_> = page["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        let count = ids.len();
        ids.retain(|id| id.as_str().is_some_and(|id| visible.contains(id)));
        changed |= count != ids.len();
        page["resent"] = resent;
    }
    if changed {
        response.to_string()
    } else {
        line
    }
}

fn is_voice_note(entry: &Value) -> bool {
    if !entry["voice_lines"].is_null() || entry["source"] == "voice_call" {
        return true;
    }
    if entry["kind"] != "note" {
        return false;
    }
    let Some(body) = entry["body"].as_str() else {
        return false;
    };
    // An older relay can drop the optional voice_lines while re-encoding
    // the readable fallback. Older origins also sent raw system notices.
    (entry["source"] == "other"
        && entry["title"] == "Voice call"
        && (body.starts_with("You: ") || body.starts_with("Talker: ")))
        || crate::agent_transcript::agy::is_legacy_voice_body(body)
}

#[cfg(test)]
pub(super) fn voice_page(id: &str) -> String {
    serde_json::json!({"id":id,"result":{
        "type":"agent_transcript","agent":"a","pane_id":"w1:p1","session_id":"s",
        "entries":[
            {"kind":"note","source":"other","id":"call","ts_ms":1,"title":"Voice call","body":"private body","voice_lines":[{"role":"user","at":"now","text":"private speech"}]},
            {"kind":"note","source":"voice_call","id":"old","ts_ms":2,"title":"Voice call","body":"private legacy body"},
            {"kind":"note","source":"other","id":"raw","ts_ms":3,"title":"System notice","body":r#"<voice_call_context>[2026-12-17T19:00:00Z] user: "private audio"</voice_call_context>"#},
            {"kind":"note","source":"other","id":"fallback","ts_ms":3,"title":"Voice call","body":"Talker: private fallback"},
            {"kind":"note","source":"other","id":"ordinary","ts_ms":4,"title":"Job","body":"result","future_field":true},
            {"kind":"note","source":"other","id":"malformed","ts_ms":4,"title":"System notice","body":"<voice_call_context>broken</voice_call_context>"},
            {"kind":"relay","id":"relay","ts_ms":5,"direction":"to_topic","from":"a","text":"unchanged"}
        ], "relay_entries":true,"resent":["call","old","raw","fallback","ordinary","relay","absent"],
        "before":null,"after":"next","pending_ask":null,"working":null
    }}).to_string()
}

#[cfg(test)]
pub(super) fn check_public_page(page: Value) {
    let original: Value = serde_json::from_str(&voice_page("t")).unwrap();
    assert!(!page.to_string().contains("private"));
    let result = &page["result"];
    assert_eq!(
        result["entries"].as_array().unwrap(),
        &original["result"]["entries"].as_array().unwrap()[4..]
    );
    assert_eq!(result["resent"], serde_json::json!(["ordinary", "relay"]));
    assert_eq!(result["after"], "next");
    assert_eq!(result["relay_entries"], true);
}

#[test]
fn voice_transcript_fenced_reader_loses_notes_and_resent_ids_owner_keeps_both() {
    let owner = ConnectionPrincipal::Owner;
    let page = voice_page("t");
    assert_eq!(
        for_caller("t", page.clone(), &owner, FencePeer::Unfenced),
        page
    );
    let response = for_caller("t", page, &owner, FencePeer::Fenced { mount_namespace: 3 });
    check_public_page(serde_json::from_str(&response).unwrap());
}
