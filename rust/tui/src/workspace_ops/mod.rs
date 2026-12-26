//! Workspace B4 & B5 domain owners: guarded file management (`a`/`A`/`m`/`c`/`d`
//! and `.vesicle/trash/`), in-page artifact validation (`v` findings, anchor
//! line jumps, and path-owned current/stale snapshots), display-width-priority
//! status bar composition, and B5 external-editor handoff (`Ctrl+X`).

pub mod external_editor;
pub mod file_ops;
pub mod status_bar;
pub mod validation;

pub use external_editor::{
    DirtyGateChoice, DirtyGatePrompt, EditorLaunchError, EditorLauncher, EditorPlatform,
    EditorSource, ExternalDiskState, ExternalEditorHandoffOutcome, ExternalEditorHooks,
    ExternalEditorKeyOutcome, ExternalEditorOwner, ExternalEditorRequestOutcome,
    MAX_EXTERNAL_RELOAD_BYTES, ResolvedEditor, SystemEditorLauncher, format_dirty_gate_bar,
    parse_settings_editor, render_dirty_gate_bar, resolve_editor_command,
    resolve_editor_command_for_host, resolve_editor_command_with_probe, split_command_line,
};
pub use file_ops::{
    FileOpDialog, FileOpError, FileOpKeyOutcome, FileOpOutcome, FileOperationOwner, OpsBarKind,
    OpsBarState, OverwriteOp, StatusNotice, ValidatedProjectPath, copy_entry, create_directory,
    create_file, entry_exists, move_entry, remove_file, render_file_op_bar, trash_entry,
    trash_entry_with_timestamp, validate_project_relative_path,
};
pub use status_bar::{
    DialogStatusInput, EditorStatusInput, FindingsStatusInput, InputBarStatusInput, StatusTone,
    TreeStatusInput, ViewerStatusInput, compose_status, dialog_status, editor_status,
    findings_status, input_bar_status, render_workspace_status_bar, tree_status, truncate_path,
    viewer_status,
};
pub use validation::{
    FileIdentity, FindingLocation, LocatedFinding, PathValidationSnapshot, ValidationKeyOutcome,
    ValidationPanelState, ValidationSeverity, ValidationVerdict, extract_anchors,
    find_finding_line, is_validation_eligible_path, locate_finding, normalize_rel_path,
    render_validation_panel, run_validation, run_validation_with,
};
