use std::{error::Error, fmt};

use crate::InspectError;

#[derive(Debug)]
pub struct SessionError {
    pub code: &'static str,
    pub line: Option<usize>,
    pub phase: Option<&'static str>,
    pub message: String,
}

impl SessionError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            line: None,
            phase: None,
            message: message.into(),
        }
    }

    pub fn in_phase(mut self, phase: &'static str) -> Self {
        self.phase = Some(phase);
        self
    }

    pub(crate) fn io(error: std::io::Error) -> Self {
        let code = match error.kind() {
            std::io::ErrorKind::NotFound => "session.not_found",
            std::io::ErrorKind::AlreadyExists => "session.already_exists",
            _ => "session.io_failed",
        };
        Self::new(code, error.to_string())
    }

    pub(crate) fn input_too_large() -> Self {
        Self::new(
            "session.input_too_large",
            "Session exceeds the 64 MiB limit.",
        )
    }

    pub(crate) fn commit_uncertain(error: std::io::Error) -> Self {
        Self::new(
            "session.commit_uncertain",
            format!(
                "The session append or its rollback could not be confirmed on disk ({error}). Check the session head before retrying."
            ),
        )
    }

    pub fn attachment(error: vesicle_attachments::AttachmentError) -> Self {
        let message = match error.code {
            "attachment.read_failed" => "Image attachment could not be read.",
            "attachment.size_mismatch" | "attachment.hash_mismatch" => {
                "Image attachment changed on disk."
            }
            "attachment.media_mismatch" => "Image attachment MIME changed on disk.",
            _ => error.code,
        };
        Self::new(error.code, message)
    }
}

impl From<InspectError> for SessionError {
    fn from(error: InspectError) -> Self {
        Self {
            code: error.code,
            line: error.line,
            phase: None,
            message: error.code.into(),
        }
    }
}

impl fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for SessionError {}
