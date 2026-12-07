use serde::Deserialize;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tool {
    StatPath,
    ListDirectory,
    GrepFiles,
    ReadFile,
    ViewImage,
    CreateFile,
    CreateDirectory,
    WriteFile,
    ReplaceInFile,
    AppendFile,
    DeleteFile,
    CopyFile,
    MoveFile,
    MoveDirectory,
    DeleteDirectory,
}

/// Provider-neutral definitions in the same order as the TypeScript registry.
pub fn schemas() -> &'static str {
    include_str!("schemas.json")
}
