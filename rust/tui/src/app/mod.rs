//! Full interactive Prism Vesicle TUI shell composing all Wave 0–2 subsystems
//! behind the clean `TuiHostBridge` boundary.

pub mod bridge;
pub mod events;
pub mod render;
pub mod runner;
pub mod state;

pub use bridge::{
    HostEvent, HostSessionSnapshot, PendingHostInteraction, RewindBridgeResult, TuiHostBridge,
};
pub use render::TuiFrameRenderResult;
pub use runner::{TerminalSessionGuard, run_tui_app};
pub use state::{DynTitleWriter, PendingExternalEdit, TuiApp, TuiAppConfig};
