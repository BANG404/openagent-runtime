//! Private, explicit model-boundary recording and offline execution support.
//! Normal model clients retain their existing transport when no scope is armed.
mod artifact;
mod contract;
pub(crate) mod http;
mod runner;
pub(crate) mod session;
pub use artifact::{read_model_capture, seal_model_capture, ModelCaptureManifest};
pub use contract::{
    EventGate, ReplayAssertion, ReplayCase, ReplayReport, ReplayStep, RuntimeAction,
    RuntimeInitial, ScriptedEffect,
};
pub use contract::{ModelHttpRequest, ModelHttpResponse, Record, RecordedHttpError, ReplayError};
pub use runner::{run_case, validate_case};
pub use session::{scope_model_io, ModelIoSession};
