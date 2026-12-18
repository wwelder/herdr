//! Local call-host operations. Resolve the terminal, check its foreground
//! process and enqueue the action in one app turn, including after a move.
use std::sync::{mpsc::Sender, Arc};
use std::time::Duration;

use bytes::Bytes;

use super::responses::{encode_error, encode_success};
use crate::api::schema::{
    AgentPromptParams, InputSource, ReadFormat, ReadSource, ResponseResult, VoiceAction,
    VoicePaneParams,
};
use crate::app::{api_helpers, App};
use crate::detect::AgentState;
use crate::terminal::TerminalRuntime;

fn screen(runtime: &TerminalRuntime) -> String {
    // Detection always returns plain text. Recent keeps the bottom buffer
    // independent of scrolling and preserves styles on wrapped lines.
    api_helpers::read_terminal_snapshot(runtime, ReadSource::Recent, ReadFormat::Ansi, Some(32))
        .text
}

impl App {
    pub(crate) fn handle_voice_pane(
        &mut self,
        id: String,
        params: VoicePaneParams,
        reply: Sender<String>,
    ) -> bool {
        let Ok(dir) = crate::voice::voice_dir() else {
            let _ = reply.send(encode_error(
                id,
                "voice_call_expired",
                "voice registry unavailable",
            ));
            return false;
        };
        self.handle_voice_pane_in(id, params, reply, dir)
    }

    fn handle_voice_pane_in(
        &mut self,
        id: String,
        params: VoicePaneParams,
        reply: Sender<String>,
        dir: std::path::PathBuf,
    ) -> bool {
        // The app queue can outlive the connection's response timeout.
        if params.remaining(&dir).is_none() {
            let _ = reply.send(encode_error(
                id,
                "voice_call_expired",
                "voice call ended or action expired",
            ));
            return false;
        }
        let target = &params.target;
        let action = params.action;
        let changed = || {
            let _ = reply.send(encode_error(
                id.clone(),
                "agent_changed",
                "the original agy is no longer in the foreground",
            ));
            false
        };
        let Some(pane) = self.terminal_target_for_terminal_id(&target.terminal_id) else {
            return changed();
        };
        let Some(terminal) = self.state.terminals.get(target.terminal_id.as_str()) else {
            return changed();
        };
        let Some(runtime) = self.lookup_runtime_sender(pane.ws_idx, pane.pane_id) else {
            return changed();
        };
        let Some(pane_id) = self.public_pane_id(pane.ws_idx, pane.pane_id) else {
            return changed();
        };
        let shell = runtime.child_pid();
        if terminal.managed_agent_launch_pending() || !target.pin.matches(shell) {
            return changed();
        }
        let guard =
            Arc::new(move || params.remaining(&dir).is_some() && params.target.pin.matches(shell));
        match action {
            VoiceAction::Snapshot => {
                let _ = reply.send(encode_success(
                    id,
                    ResponseResult::VoiceCallSnapshot {
                        pane_id,
                        working: terminal.state == AgentState::Working,
                        text: screen(runtime),
                    },
                ));
                false
            }
            VoiceAction::Start | VoiceAction::Stop => {
                let command = if action == VoiceAction::Start {
                    "/voice live"
                } else {
                    "/voice stop"
                };
                self.handle_guarded_agent_prompt(
                    id,
                    AgentPromptParams {
                        target: pane_id,
                        text: command.into(),
                        wait: None,
                        input_source: Some(InputSource::App),
                        guest_prompt: None,
                        resize_settling: None,
                    },
                    true,
                    Some(super::agents::PinnedPrompt {
                        target: pane,
                        expected: crate::detect::Agent::Antigravity,
                        current: guard,
                    }),
                    reply,
                )
            }
            VoiceAction::Mute | VoiceAction::Unmute => {
                // A manual F6 can race the host's poll. Recheck the row at
                // dispatch, then guard F6 itself at the PTY write boundary.
                let desired = action == VoiceAction::Mute;
                if crate::voice::Snapshot::parse(&screen(runtime)).muted != Some(!desired) {
                    let _ = reply.send(encode_success(id, ResponseResult::Ok {}));
                    return false;
                }
                let Ok(encoded) = api_helpers::encode_api_keys(runtime, &["F6".into()]) else {
                    let _ = reply.send(encode_error(id, "invalid_key", "cannot encode F6"));
                    return false;
                };
                let key = Bytes::from(encoded.into_iter().flatten().collect::<Vec<_>>());
                let result = runtime.queue_user_input_submission_guarded(
                    Bytes::new(),
                    key,
                    Duration::ZERO,
                    None,
                    Some(crate::pty::SubmissionGuard {
                        occupant_unchanged: guard,
                        check_text: true,
                        watch: None,
                    }),
                );
                match result {
                    Ok(_) => {
                        self.record_pane_input_source(
                            pane.ws_idx,
                            pane.pane_id,
                            Some(InputSource::App),
                        );
                        let _ = reply.send(encode_success(id, ResponseResult::Ok {}));
                        true
                    }
                    Err(err) => {
                        let _ =
                            reply.send(encode_error(id, "agent_send_keys_failed", err.to_string()));
                        false
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
