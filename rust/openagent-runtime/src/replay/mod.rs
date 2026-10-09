//! Private, explicit model-boundary recording and offline execution support.
//! Normal model clients retain their existing transport when no scope is armed.
mod anchor;
mod artifact;
pub(crate) mod capture;
mod contract;
pub(crate) mod control;
pub(crate) mod effect;
pub(crate) mod http;
mod journal;
pub(crate) mod retry;
mod runner;
pub(crate) mod session;
pub use anchor::{read_runtime_anchor, AnchorCheckpoint, RuntimeAnchor};
pub use artifact::{read_model_capture, seal_model_capture, ModelCaptureManifest};
pub use capture::{read_runtime_capture, RuntimeCapture, RuntimeCaptureManifest};
pub use contract::{
    EventGate, ReplayAssertion, ReplayCase, ReplayReport, ReplayStep, RuntimeAction,
    RuntimeApprovalSettings, RuntimeCaptureProvenance, RuntimeInitial, RuntimeReplaySettings,
    RuntimeRetryModel, ScriptedEffect,
};
pub use contract::{ModelHttpRequest, ModelHttpResponse, Record, RecordedHttpError, ReplayError};
pub use control::RuntimeControlStatus;
pub use journal::{read_model_journal_prefix, LiveModelCapture, ModelJournalStatus};
pub use runner::{run_case, validate_case};
pub use session::{scope_model_io, ModelIoSession};
