//! The server starts a call in two app turns so waiting for the detached
//! host to bind never stalls input. Only the second turn may send input.
use std::sync::mpsc::Sender;

use super::agents::agent_not_found;
use super::responses::{encode_error, encode_error_body, encode_success};
use crate::api::schema::{
    AgentPromptParams, InputSource, Method, ReadFormat, ReadSource, Request, ResponseResult,
    VoiceCallStartParams, VoiceTarget,
};
use crate::app::{api_helpers, App};
use crate::detect::{Agent, AgentState};
use crate::terminal::TerminalRuntime;

impl App {
    /// Resolve one local pane and its current agent atomically. The connection
    /// thread does the process inspection and waits for the host off the app loop.
    #[cfg(unix)]
    pub(super) fn handle_voice_call_probe(&self, id: String, target: &str) -> String {
        let (ws_idx, pane) = match self.parse_current_public_pane_id(target) {
            Some(pane) => pane,
            None => match self.resolve_agent_target(target) {
                Ok(resolved) => (resolved.ws_idx, resolved.pane_id),
                Err(err) => return encode_error_body(id, self.agent_target_error_body(err)),
            },
        };
        let Some(pane_id) = self.public_pane_id(ws_idx, pane) else {
            return agent_not_found(id, target);
        };
        let terminal = self.state.workspaces[ws_idx]
            .terminal_id(pane)
            .and_then(|terminal_id| self.state.terminals.get(terminal_id));
        let Some(terminal) = terminal else {
            return agent_not_found(id, target);
        };
        let agent = terminal.agent_name.clone().unwrap_or_else(|| "agy".into());
        let shell_pid = self
            .lookup_runtime_sender(ws_idx, pane)
            .and_then(|runtime| runtime.child_pid());
        encode_success(
            id,
            ResponseResult::VoiceCallProbed {
                terminal_id: terminal.id.to_string(),
                pane_id,
                agent,
                shell_pid,
            },
        )
    }

    fn voice_pane(&self, target: &VoiceTarget) -> Option<(String, &TerminalRuntime, bool)> {
        let pane = self.terminal_target_for_terminal_id(&target.terminal_id)?;
        let terminal = self.state.terminals.get(target.terminal_id.as_str())?;
        let runtime = self.lookup_runtime_sender(pane.ws_idx, pane.pane_id)?;
        let pane_id = self.public_pane_id(pane.ws_idx, pane.pane_id)?;
        if terminal.managed_agent_launch_pending() || !target.pin.matches(runtime.child_pid()) {
            return None;
        }
        Some((pane_id, runtime, terminal.state == AgentState::Working))
    }

    pub(super) fn handle_voice_snapshot(&self, id: String, target: VoiceTarget) -> String {
        let Some((pane_id, runtime, working)) = self.voice_pane(&target) else {
            return agent_changed(id);
        };
        // Recent preserves ANSI styles on wrapped lines independent of scrolling.
        let text = api_helpers::read_terminal_snapshot(
            runtime,
            ReadSource::Recent,
            ReadFormat::Ansi,
            Some(32),
        )
        .text;
        encode_success(
            id,
            ResponseResult::VoiceCallSnapshot {
                pane_id,
                working,
                text,
            },
        )
    }

    pub(crate) fn handle_voice_call_start(
        &mut self,
        id: String,
        params: VoiceCallStartParams,
        reply: Sender<String>,
    ) -> bool {
        let Some((target, host_pid)) = params.ready else {
            let _ = reply.send(encode_error(
                id,
                "voice_start_failed",
                "voice host is not ready",
            ));
            return false;
        };
        // A stalled app can outlive the host's connection window. Resolve
        // by stable terminal id, then use its current public pane id in this
        // same turn, with all the usual empty-box and submission guards.
        if !crate::platform::process_alive(host_pid)
            || !self
                .state
                .terminals
                .get(target.terminal_id.as_str())
                .is_some_and(|t| t.effective_known_agent() == Some(Agent::Antigravity))
        {
            let _ = reply.send(agent_changed(id));
            return false;
        }
        let Some((pane_id, _, _)) = self.voice_pane(&target) else {
            let _ = reply.send(agent_changed(id));
            return false;
        };
        self.handle_deferred_agent_api_request(
            Request {
                id,
                method: Method::AgentPromptIntoEmptyBox(AgentPromptParams {
                    target: pane_id,
                    text: "/voice live".into(),
                    wait: None,
                    input_source: Some(InputSource::App),
                    guest_prompt: None,
                    resize_settling: None,
                }),
            },
            reply,
        )
    }
}

fn agent_changed(id: String) -> String {
    encode_error(
        id,
        "agent_changed",
        "the original agy is no longer in the foreground",
    )
}

#[cfg(test)]
mod tests;
