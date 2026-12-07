//! Per-turn file history, candidate manifests, and append-only rewind.

pub mod candidate_files;
mod diff;
mod disk;
pub mod file_history;
pub mod rewind;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use std::time::SystemTime;
use vesicle_session::SessionError;

fn error(code: &'static str, message: impl Into<String>) -> SessionError {
    SessionError::new(code, message)
}

fn io(error: std::io::Error) -> SessionError {
    self::error("checkpoint.io_failed", error.to_string())
}

fn timestamp() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn system_record(metadata: Value) -> Value {
    json!({"role": "system", "content": "", "metadata": metadata})
}
