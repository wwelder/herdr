use std::collections::HashMap;

use super::{TerminalId, TerminalRuntime};

/// Server-owned live terminal runtimes, keyed by durable terminal id.
///
/// This sits outside `AppState` so pure state can stay focused on workspace,
/// pane, and terminal metadata while the server/application layer owns PTYs,
/// parser backends, detector tasks, and channels.
#[derive(Default)]
pub(crate) struct TerminalRuntimeRegistry {
    runtimes: HashMap<TerminalId, TerminalRuntime>,
}

impl TerminalRuntimeRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self, terminal_id: &TerminalId) -> Option<&TerminalRuntime> {
        self.runtimes.get(terminal_id)
    }

    pub(crate) fn insert(
        &mut self,
        terminal_id: TerminalId,
        runtime: TerminalRuntime,
    ) -> Option<TerminalRuntime> {
        self.runtimes.insert(terminal_id, runtime)
    }

    pub(crate) fn remove(&mut self, terminal_id: &TerminalId) -> Option<TerminalRuntime> {
        self.runtimes.remove(terminal_id)
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &TerminalRuntime> {
        self.runtimes.values()
    }

    #[cfg(unix)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&TerminalId, &TerminalRuntime)> {
        self.runtimes.iter()
    }

    #[cfg(unix)]
    pub(crate) fn set_handoff_readers_paused(&self, paused: bool) {
        for runtime in self.runtimes.values() {
            runtime.set_handoff_reader_paused(paused);
        }
    }

    #[cfg(unix)]
    pub(crate) fn assume_handoff_ownership(&mut self) {
        for runtime in self.runtimes.values_mut() {
            runtime.assume_handoff_ownership();
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.runtimes.len()
    }

    /// Nudges every imported pane but one already redrawing for an API
    /// prompt's nudge (a second nudge would restart that redraw; a nudge the
    /// child did not answer is repeated).
    #[cfg(unix)]
    pub(crate) fn nudge_child_redraw_after_handoff(&self) {
        let now = std::time::Instant::now();
        for runtime in self.runtimes.values() {
            if !runtime.nudged_redraw_in_progress(now) {
                runtime.nudge_child_redraw();
            }
        }
    }

    #[cfg(unix)]
    pub(crate) fn drain_for_handoff(
        &mut self,
    ) -> impl Iterator<Item = (TerminalId, TerminalRuntime)> + '_ {
        self.runtimes.drain()
    }

    #[cfg(test)]
    pub(crate) fn drain(&mut self) -> impl Iterator<Item = (TerminalId, TerminalRuntime)> + '_ {
        self.runtimes.drain()
    }
}

impl From<HashMap<TerminalId, TerminalRuntime>> for TerminalRuntimeRegistry {
    fn from(runtimes: HashMap<TerminalId, TerminalRuntime>) -> Self {
        Self { runtimes }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The first client's handoff nudge skips a pane already redrawing for an
    /// API prompt's nudge, and repeats a nudge the child did not answer.
    #[tokio::test]
    async fn the_handoff_nudge_skips_only_a_redraw_in_progress() {
        let (answered, _answered_rx) = TerminalRuntime::test_with_channel(80, 24);
        let (unanswered, _unanswered_rx) = TerminalRuntime::test_with_channel(80, 24);
        let (fresh, _fresh_rx) = TerminalRuntime::test_with_channel(80, 24);
        answered.nudge_child_redraw();
        answered.test_process_pty_bytes(b"\x1b[?25l\x1b[2J> ");
        unanswered.nudge_child_redraw();
        unanswered.test_process_pty_bytes(b"\x1b[?25h\x1b[0m");
        let nudged = |runtime: &TerminalRuntime| runtime.last_redraw_nudge();
        let before = (nudged(&answered), nudged(&unanswered));
        let mut registry = TerminalRuntimeRegistry::new();
        for (id, runtime) in [
            ("term_a", answered),
            ("term_b", unanswered),
            ("term_c", fresh),
        ] {
            registry.insert(TerminalId::from_persisted(id.into()), runtime);
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
        registry.nudge_child_redraw_after_handoff();
        let runtime = |id: &str| {
            registry
                .get(&TerminalId::from_persisted(id.into()))
                .expect("runtime")
        };
        assert_eq!(nudged(runtime("term_a")), before.0);
        assert!(nudged(runtime("term_b")) > before.1);
        assert!(nudged(runtime("term_c")).is_some());
        let at = nudged(runtime("term_a")).expect("nudged");
        assert!(!runtime("term_a")
            .nudged_redraw_in_progress(at + crate::terminal::INPUT_BOX_RESIZE_SETTLE));
    }
}
