//! The origin and the outbound proxy both enforce transcript privacy. A
//! relayed response may come from an older server. Project the wire page so
//! agy exposes only conversation turns, independent of the model provider.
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
/// ids that remain on this page. Never inspect note contents.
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
    // An OMP session can use the agy provider or have no model at all.
    // Only a reader stamp identifies the store. Without one a note can be
    // private, while a relay, summary or suggestion is unambiguously non-agy.
    let source = page["source_kind"].as_str();
    let agy = source == Some("agy");
    let known_other = matches!(source, Some("omp" | "claude" | "codex"));
    let Some(entries) = page.get_mut("entries").and_then(Value::as_array_mut) else {
        return if page["type"] == "agent_transcript" {
            invalid()
        } else {
            line
        };
    };
    let count = entries.len();
    entries.retain(|entry| {
        known_other
            || match entry["kind"].as_str() {
                Some("user" | "reply" | "thinking" | "step" | "plan" | "ask" | "turn_end") => true,
                Some("relay" | "summary" | "topic_suggestion") => !agy,
                _ => false,
            }
    });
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

#[cfg(test)]
pub(super) fn voice_page(id: &str) -> String {
    serde_json::json!({"id":id,"result":{
        "type":"agent_transcript","source_kind":"agy","agent":"a","pane_id":"w1:p1","session_id":"s",
        "entries":[
            {"kind":"note","source":"other","id":"call","ts_ms":1,"title":"Voice call","body":"private body","voice_lines":[{"role":"user","at":"now","text":"private speech"}]},
            {"kind":"note","source":"voice_call","id":"old","ts_ms":2,"title":"Voice call","body":"private legacy body"},
            {"kind":"note","source":"other","id":"raw","ts_ms":3,"title":"System notice","body":r#"<voice_call_context>[2026-12-17T19:00:00Z] user: "private audio"</voice_call_context>"#},
            {"kind":"note","source":"other","id":"fallback","ts_ms":3,"title":"Voice call","body":"Talker: private fallback"},
            {"kind":"note","source":"other","id":"ordinary","ts_ms":4,"title":"Job","body":"result","future_field":true},
            {"kind":"note","source":"other","id":"malformed","ts_ms":4,"title":"System notice","body":"<voice_call_context>broken</voice_call_context>"},
            {"kind":"relay","id":"relay","ts_ms":5,"direction":"to_topic","from":"a","text":"private"},
            {"kind":"unknown","id":"new","body":"private"},
            {"kind":"user","id":"question","text":"hello"},
            {"kind":"reply","id":"answer","text":"hi","future_field":true},
            {"kind":"thinking","id":"thought"},
            {"kind":"step","id":"tool"},
            {"kind":"plan","id":"plan"},
            {"kind":"ask","id":"ask"},
            {"kind":"turn_end","id":"end"}
        ], "model":{"harness":"agy"}, "relay_entries":true,"resent":["call","old","raw","fallback","ordinary","relay","absent","new","question","tool"],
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
        &original["result"]["entries"].as_array().unwrap()[8..]
    );
    assert_eq!(result["resent"], serde_json::json!(["question", "tool"]));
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

#[test]
fn voice_transcript_projection_uses_the_reader_even_when_the_model_disagrees() {
    let mut page: Value = serde_json::from_str(&voice_page("t")).unwrap();
    page["result"]["model"] = serde_json::json!({"harness":"omp"});
    check_public_page(serde_json::from_str(&non_owner("t", page.to_string())).unwrap());

    let result = &mut page["result"];
    result["agent"] = "agy".into();
    result["entries"] = serde_json::json!([
        {"kind":"note","id":"n"}, {"kind":"relay","id":"r"},
        {"kind":"summary","id":"s"}, {"kind":"topic_suggestion","id":"t"},
        {"kind":"user","id":"u"}
    ]);
    result["resent"] = serde_json::json!(["n", "r", "s", "t", "u", "absent"]);
    for model in [serde_json::json!({"harness":"agy"}), Value::Null] {
        page["result"]["model"] = model;
        for source in ["omp", "claude", "codex"] {
            page["result"]["source_kind"] = source.into();
            let projected: Value = serde_json::from_str(&non_owner("t", page.to_string())).unwrap();
            assert_eq!(projected["result"]["entries"], page["result"]["entries"]);
            assert_eq!(
                projected["result"]["resent"],
                serde_json::json!(["n", "r", "s", "t", "u"])
            );
            assert_eq!(projected["result"]["after"], "next");
        }
        page["result"]
            .as_object_mut()
            .unwrap()
            .remove("source_kind");
        let legacy: Value = serde_json::from_str(&non_owner("t", page.to_string())).unwrap();
        assert_eq!(
            legacy["result"]["entries"].as_array().unwrap(),
            &page["result"]["entries"].as_array().unwrap()[1..]
        );
        assert_eq!(
            legacy["result"]["resent"],
            serde_json::json!(["r", "s", "t", "u"])
        );
        assert_eq!(legacy["result"]["relay_entries"], true);
        assert_eq!(legacy["result"]["after"], "next");
    }
}
