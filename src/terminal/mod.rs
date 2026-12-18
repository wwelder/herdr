mod composer;
mod history_read;
mod id;
mod input_box;
mod runtime;
mod runtime_registry;
pub mod state;
mod title;

pub(crate) use composer::{
    assess_composer, ComposerAssessment, ComposerAssessmentState, ComposerCursorObservation,
    ComposerInputSource, ComposerRegionObservation, ComposerStyleObservation,
    ComposerVisualObservation, ComposerWrite, PromptSubmitWatch,
};
pub(crate) use history_read::{merge_scrolled_up, snapshot_text, ScreenSnapshot, UpwardMerge};
pub use id::TerminalId;
#[cfg(herdr_voice)]
pub(crate) use input_box::AgyLive;
#[cfg(test)]
pub(crate) use input_box::INPUT_BOX_FAST_REDRAW_SETTLE;
pub(crate) use input_box::{
    input_box_resize_settle, read_input_box, InputBoxCell, InputBoxCursor, InputBoxFrame,
    InputBoxReading, INPUT_BOX_AGENTS, INPUT_BOX_REDRAW_NUDGE_AGENTS,
    INPUT_BOX_REDRAW_NUDGE_COOLDOWN, INPUT_BOX_RESIZE_OUTPUT_GRACE, INPUT_BOX_RESIZE_POLL,
    INPUT_BOX_RESIZE_SETTLE,
};
pub use runtime::TerminalRuntime;
pub(crate) use runtime_registry::TerminalRuntimeRegistry;
pub use state::{
    AgentMetadataReport, EffectivePresentation, EffectiveStateChange, RestoreDirWait,
    TerminalState, TerminalStateMutation, TurnOrigin, TurnOutcome,
};
pub(crate) use state::{TurnCounterResetPath, TurnRecord, TurnReplayError};
pub(crate) use title::stripped_terminal_title;
