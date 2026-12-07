use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use vesicle_session::SessionError;

use crate::VesicleRequest;

const NO_TOOLS_COMPACT_PREAMBLE: &str = r"CRITICAL: Respond with TEXT ONLY. Do NOT call tools.

- You already have the context to summarize in the conversation above.
- Do not ask follow-up questions.
- Your entire response must be plain text: an <analysis> block followed by a <summary> block.";

const FULL_COMPACT_PROMPT: &str = r"Your task is to create a detailed summary of the conversation so far so a future
model can continue the work without the removed turns. Preserve the user's
explicit intent, project decisions, relevant files and artifacts, tool outcomes,
unresolved issues, current workflow state, and the next useful step.

In <analysis>, check the conversation chronologically for:
1. User requests and corrections.
2. Important technical concepts and architecture decisions.
3. Files, commands, generated artifacts, and tool outcomes.
4. Errors encountered and how they were fixed.
5. Pending tasks and the exact current state.

In <summary>, provide a compact but specific continuation brief. Include only
facts that are useful for continuing the session.";

const PARTIAL_COMPACT_PROMPT: &str = r"Summarize the conversation context from the selected user message onward so a
future model can continue the work without the removed turns. Preserve user
intent, decisions, generated files, tool outcomes, unresolved issues, and the
state needed to continue. Do not call tools. Respond with plain text only in a
single <summary>...</summary> block.";

#[derive(Debug)]
pub enum SummaryError {
    Failed(String),
    Cancelled(String),
}

impl From<SessionError> for SummaryError {
    fn from(error: SessionError) -> Self {
        if error.code == "compact.cancelled" {
            Self::Cancelled(error.message)
        } else {
            Self::Failed(error.message)
        }
    }
}

impl From<SummaryError> for SessionError {
    fn from(error: SummaryError) -> Self {
        match error {
            SummaryError::Failed(message) => Self::new("compact.failed", message),
            SummaryError::Cancelled(message) => Self::new("compact.cancelled", message),
        }
    }
}

pub trait CompactionSummarizer {
    fn summarize(
        &mut self,
        request: &VesicleRequest<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<String, SummaryError>;
}

pub type ProviderStateEnvelope = Value;

pub trait NativeCompactionHook {
    fn compact(
        &mut self,
        request: &VesicleRequest<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<Option<ProviderStateEnvelope>, SummaryError>;

    fn commit_compact(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub enum Cancellation<'a> {
    #[default]
    None,
    Flag(&'a AtomicBool),
    /// A cancellation handshake invoked with the append lock held.
    AtPublication(fn() -> Result<(), SummaryError>),
}

impl Cancellation<'_> {
    pub fn check(self) -> Result<(), SummaryError> {
        if matches!(self, Self::Flag(flag) if flag.load(Ordering::Acquire)) {
            Err(SummaryError::Cancelled("Compaction cancelled.".into()))
        } else {
            Ok(())
        }
    }

    pub(crate) fn check_before_publication(self) -> Result<(), SummaryError> {
        if let Self::AtPublication(check) = self {
            return check();
        }
        self.check()
    }
}

fn trim(value: &str) -> &str {
    value.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
}

fn block(content: &str, name: &str) -> Option<(std::ops::Range<usize>, std::ops::Range<usize>)> {
    let lower = content.to_ascii_lowercase();
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = lower.find(&open)?;
    let inner = start + open.len();
    let end = inner + lower[inner..].find(&close)?;
    Some((start..end + close.len(), inner..end))
}

pub fn format_compact_summary(content: &str) -> String {
    let mut without_analysis = content.to_owned();
    if let Some((range, _)) = block(&without_analysis, "analysis") {
        without_analysis.replace_range(range, "");
    }
    let summary = block(&without_analysis, "summary")
        .map_or(without_analysis.as_str(), |(_, inner)| {
            &without_analysis[inner]
        });
    trim(summary).into()
}

pub fn build_portable_summary_prompt(
    instructions: Option<&str>,
    previous_summary: Option<&str>,
) -> String {
    let mut prompt = compact_prompt(FULL_COMPACT_PROMPT, instructions);
    if let Some(previous) = previous_summary.map(trim).filter(|text| !text.is_empty()) {
        prompt.push_str("\n\nA previous compaction already produced the summary below. Merge it with the newly evicted turns so the result is one continuous brief. Do not repeat verbatim what is already in it, and do not summarize any turn that is still retained verbatim after this compaction.");
        prompt.push_str("\n\nPrevious summary:\n");
        prompt.push_str(previous);
    }
    prompt
}

pub fn build_partial_compact_prompt(pivot: &str, instructions: Option<&str>) -> String {
    compact_prompt(
        &format!("{PARTIAL_COMPACT_PROMPT}\n\nSelected pivot user message:\n{pivot}"),
        instructions,
    )
}

fn compact_prompt(base: &str, instructions: Option<&str>) -> String {
    let mut prompt = format!("{NO_TOOLS_COMPACT_PREAMBLE}\n\n{base}");
    if let Some(instructions) = instructions.map(trim).filter(|text| !text.is_empty()) {
        prompt.push_str("\n\nAdditional summary instructions:\n");
        prompt.push_str(instructions);
    }
    prompt
}
