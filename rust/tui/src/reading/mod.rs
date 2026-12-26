//! Unified read-only reading surface (`Tab`/`Shift+Tab`) shared across all 13
//! non-composer `BottomSurface` modes.

pub mod controller;
pub mod document;
pub mod view;

pub use controller::ReadingController;
pub use document::{
    ReadingAnchor, ReadingBlock, ReadingDocument, ReadingProjectionOptions, ReadingRow,
    ReadingTone, build_reading_rows, project_reading_document, reading_anchor_index, reading_text,
};
pub use view::{expanded_reading_area, reading_footer_line, render_reading_view};
