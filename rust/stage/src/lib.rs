//! Stage consumer Engine bootstrap, frozen-input drift detection, and prose-first packet model.

pub mod bootstrap;
pub mod message;
pub mod types;

pub use bootstrap::{
    RenderedStageContext, STAGE_CONTEXT_VERSION, compatibility_warnings, inspect_stage_session,
    list_stage_card_paths, render_stage_context, stage_source_drift, start_stage_session,
    validate_stage_invariants,
};
pub use message::{
    MessageCommentSegment, SegmentKind, StageHud, StageMessageContent, StageNormalRenderPart,
    normal_stage_markdown_segments, normal_stage_render_parts, parse_stage_message_content,
    split_message_comment_segments, validate_stage_packet,
};
pub use types::{
    StageBootstrapMetadata, StageBootstrapSource, StageError, StageSessionInspection,
    StartStageSessionOptions, StartedStageSession, parse_stage_bootstrap_metadata,
};
