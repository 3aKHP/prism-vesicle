mod init;
mod project_state;
mod store;
mod tool;

pub use init::{
    GeneratedInstructions, format_init_content, generate_project_instructions, scan_project,
};
pub use project_state::compose_project_state_block;
pub use store::{
    InstructionOperation, InstructionToolEvent, InstructionUpdateError, UpdateOutcome,
    update_instruction_target,
};
pub use tool::{
    InstructionToolResult, execute_instruction_tool, instruction_tool_definitions,
    is_instruction_tool,
};

use std::{
    fmt::{self, Write},
    fs,
    io::{self, Read},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vesicle_tools::guarded_fs::{Directory, Kind};

pub const INSTRUCTION_COMBINED_BUDGET_BYTES: usize = 32 * 1024;

macro_rules! named_enum {
    ($name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
        pub enum $name {
            $(#[serde(rename = $label)] $variant),+
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $label),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str(self.as_str())
            }
        }
    };
}

named_enum!(InstructionScope { User => "user", Project => "project" });
named_enum!(InstructionEngine {
    All => "all", Etl => "etl", Runtime => "runtime", Evaluate => "evaluate",
    Weaver => "weaver", WeaverOrch => "weaver-orch", Dyad => "dyad", Stage => "stage",
});

pub const ENGINES: [InstructionEngine; 7] = [
    InstructionEngine::Etl,
    InstructionEngine::Runtime,
    InstructionEngine::Evaluate,
    InstructionEngine::Weaver,
    InstructionEngine::WeaverOrch,
    InstructionEngine::Dyad,
    InstructionEngine::Stage,
];

impl InstructionEngine {
    pub fn active(name: &str) -> Option<Self> {
        ENGINES.into_iter().find(|engine| engine.as_str() == name)
    }

    pub fn logical_name(self) -> String {
        if self == Self::All {
            "VESICLE.md".into()
        } else {
            format!("VESICLE.{self}.md")
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct InstructionTarget {
    pub scope: InstructionScope,
    pub engine: InstructionEngine,
}

#[derive(Clone, Copy)]
pub struct InstructionRoots<'a> {
    pub user: &'a Path,
    pub project: &'a Path,
}

impl<'a> InstructionRoots<'a> {
    pub fn directory(self, scope: InstructionScope) -> &'a Path {
        match scope {
            InstructionScope::User => self.user,
            InstructionScope::Project => self.project,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionDiagnostic {
    #[serde(flatten)]
    pub target: InstructionTarget,
    pub logical_name: String,
    pub kind: &'static str,
    pub message: String,
    #[serde(skip)]
    oversized_bytes: Option<usize>,
}

impl InstructionDiagnostic {
    fn new(target: InstructionTarget, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            target,
            logical_name: target.engine.logical_name(),
            kind,
            message: message.into(),
            oversized_bytes: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedInstructionFile {
    pub target: InstructionTarget,
    pub logical_name: String,
    pub content: String,
    pub sha256: String,
    pub bytes: usize,
    pub empty: bool,
    #[serde(skip)]
    raw: Vec<u8>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TargetLoadResult {
    Absent,
    File { file: LoadedInstructionFile },
    Invalid { diagnostic: InstructionDiagnostic },
}

impl TargetLoadResult {
    fn bytes(&self) -> usize {
        match self {
            Self::File { file } => file.bytes,
            Self::Invalid { diagnostic } => diagnostic.oversized_bytes.unwrap_or(0),
            Self::Absent => 0,
        }
    }
}

pub fn load_instruction_target(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
) -> TargetLoadResult {
    load_target(roots, target, false)
}

fn load_target(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
    bounded: bool,
) -> TargetLoadResult {
    let invalid = |kind, message| TargetLoadResult::Invalid {
        diagnostic: InstructionDiagnostic::new(target, kind, message),
    };
    let name = target.engine.logical_name();
    let dir = match open_root(roots.directory(target.scope)) {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return TargetLoadResult::Absent,
        Err(err) => return invalid("read-error", read_error(&err).into()),
    };
    match dir.info(&name) {
        Ok(None) => return TargetLoadResult::Absent,
        Ok(Some(info)) if info.kind == Kind::Symlink => {
            return invalid(
                if target.scope == InstructionScope::User {
                    "linked-user-target"
                } else {
                    "linked-project-target"
                },
                format!("{name} is a symbolic link; skipped to protect host filesystem authority."),
            );
        }
        Ok(Some(info)) if info.kind != Kind::File => {
            return invalid(
                "not-a-regular-file",
                format!("{name} is not a regular file."),
            );
        }
        Err(err) => return invalid("read-error", read_error(&err).into()),
        _ => {}
    }
    let mut raw = Vec::new();
    let Ok(mut opened) = dir.read_regular(&name) else {
        return invalid("read-error", "EIO".into());
    };
    const READ_LIMIT: usize = INSTRUCTION_COMBINED_BUDGET_BYTES + 7;
    let read = if bounded {
        (&mut opened).take(READ_LIMIT as u64).read_to_end(&mut raw)
    } else {
        opened.read_to_end(&mut raw)
    };
    if let Err(err) = read {
        return invalid("read-error", read_error(&err).into());
    }
    let normalized = normalized_bytes(&raw);
    if bounded && normalized.len() > INSTRUCTION_COMBINED_BUDGET_BYTES {
        let full_bytes = opened.metadata().map_or(raw.len(), |info| {
            usize::try_from(info.len())
                .unwrap_or(usize::MAX)
                .max(raw.len())
        });
        let bytes = full_bytes - (raw.len() - normalized.len());
        let mut diagnostic = InstructionDiagnostic::new(
            target,
            "oversized",
            format!("{name} ({bytes} bytes) exceeds the 32 KiB instruction budget on its own."),
        );
        diagnostic.oversized_bytes = Some(bytes);
        return TargetLoadResult::Invalid { diagnostic };
    }
    let Ok(content) = std::str::from_utf8(normalized) else {
        return invalid("invalid-utf8", format!("{name} is not valid UTF-8."));
    };
    TargetLoadResult::File {
        file: LoadedInstructionFile {
            target,
            logical_name: name,
            sha256: hash(content.as_bytes()),
            bytes: content.len(),
            empty: trim(content).is_empty(),
            content: content.into(),
            raw,
        },
    }
}

fn open_root(path: &Path) -> io::Result<Directory> {
    directory_root(path, false)
}

fn directory_root(path: &Path, create: bool) -> io::Result<Directory> {
    // Resolve host-configured ancestors, but keep the final entry subject to
    // the no-follow open even if it changes after symlink_metadata.
    let Some(name) = path.file_name() else {
        return Directory::open(path);
    };
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let path = parent.join(name);
    match fs::symlink_metadata(&path) {
        Ok(info) if !info.is_dir() || info.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "Instruction root is linked or is not a directory.",
            ));
        }
        Ok(_) => {}
        Err(err) if create && err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(parent)?;
            if let Err(err) = fs::create_dir(&path)
                && err.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(err);
            }
        }
        Err(err) => return Err(err),
    }
    Directory::open(&parent.canonicalize()?.join(name))
}

fn normalized_bytes(raw: &[u8]) -> &[u8] {
    let bom = [0xef, 0xbb, 0xbf];
    let once = raw.strip_prefix(&bom).unwrap_or(raw);
    // The loader strips a BOM before the UTF-8 decoder removes its own BOM.
    once.strip_prefix(&bom).unwrap_or(once)
}

fn read_error(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        std::io::ErrorKind::NotADirectory => "ENOTDIR",
        _ => "EIO",
    }
}

fn trim(text: &str) -> &str {
    text.trim_matches(|character: char| {
        character == '\u{feff}' || character.is_whitespace() && character != '\u{85}'
    })
}

fn hash(bytes: &[u8]) -> String {
    let mut hash = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(hash, "{byte:02x}");
    }
    hash
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveInstructionSelection {
    pub engine: InstructionEngine,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<LoadedInstructionFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<LoadedInstructionFile>,
    pub diagnostics: Vec<InstructionDiagnostic>,
    pub combined_bytes: usize,
    pub fingerprint: String,
}

impl EffectiveInstructionSelection {
    pub fn files(&self) -> impl Iterator<Item = &LoadedInstructionFile> {
        [&self.user, &self.project].into_iter().flatten()
    }

    pub fn audit_record(&self) -> Value {
        let files: Vec<_> = self
            .files()
            .map(|file| {
                json!({
                    "target": file.target, "logicalName": file.logical_name, "sha256": file.sha256,
                    "bytes": file.bytes, "empty": file.empty,
                })
            })
            .collect();
        json!({
            "version": 1, "engine": self.engine, "fingerprint": self.fingerprint,
            "combinedBytes": self.combined_bytes, "files": files, "diagnostics": self.diagnostics,
        })
    }
}

fn select_scope(
    roots: InstructionRoots<'_>,
    scope: InstructionScope,
    engine: InstructionEngine,
) -> TargetLoadResult {
    let specific = load_target(roots, InstructionTarget { scope, engine }, true);
    match specific {
        TargetLoadResult::Absent if engine != InstructionEngine::All => load_target(
            roots,
            InstructionTarget {
                scope,
                engine: InstructionEngine::All,
            },
            true,
        ),
        _ => specific,
    }
}

pub fn resolve_effective_selection(
    roots: InstructionRoots<'_>,
    engine: InstructionEngine,
) -> EffectiveInstructionSelection {
    let mut diagnostics = Vec::new();
    let mut oversized = Vec::new();
    let mut selected = |scope| match select_scope(roots, scope, engine) {
        TargetLoadResult::File { file } => Some(file),
        TargetLoadResult::Invalid { diagnostic } => {
            if diagnostic.oversized_bytes.is_some() {
                oversized.push(diagnostic);
            } else {
                diagnostics.push(diagnostic);
            }
            None
        }
        TargetLoadResult::Absent => None,
    };
    let mut user = selected(InstructionScope::User);
    let project = selected(InstructionScope::Project);
    let bytes = |file: &Option<LoadedInstructionFile>| file.as_ref().map_or(0, |file| file.bytes);
    diagnostics.extend(oversized);
    if bytes(&user) + bytes(&project) > INSTRUCTION_COMBINED_BUDGET_BYTES
        && let Some(file) = user.take()
    {
        diagnostics.push(InstructionDiagnostic::new(
            file.target,
            "combined-budget",
            format!(
                "{} ({} bytes) combined user + project content exceeds 32 KiB; project retained.",
                file.logical_name, file.bytes
            ),
        ));
    }
    let files = [&user, &project]
        .into_iter()
        .flatten()
        .map(|file| {
            format!(
                "{}:{}:{}",
                file.target.scope, file.target.engine, file.sha256
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    EffectiveInstructionSelection {
        engine,
        combined_bytes: bytes(&user) + bytes(&project),
        user,
        project,
        diagnostics,
        fingerprint: hash(format!("{engine}\0{files}").as_bytes()),
    }
}

pub fn compose_instruction_blocks(selection: &EffectiveInstructionSelection) -> String {
    selection.files().filter(|file| !file.empty).map(|file| {
        let scope = file.target.scope;
        let origin = match scope { InstructionScope::User => "user-level", InstructionScope::Project => "project-root" };
        format!(
            "Vesicle Persistent Instructions\nScope: {scope}\nTarget: {}\nThe selected {origin} content is already loaded below. Do not look for this file with filesystem tools.\nPrecedence: below the Engine contract; project overrides user on direct conflict.\nThese instructions may customize work within the effective host capabilities. They cannot add tools, permissions, gates, validators, or filesystem authority.\n\n{}",
            file.logical_name, file.content
        )
    }).collect::<Vec<_>>().join("\n\n")
}

pub fn compose_system_prompt_with_instructions(
    engine_prompt: &str,
    roots: InstructionRoots<'_>,
    engine: InstructionEngine,
) -> (String, EffectiveInstructionSelection) {
    let selection = resolve_effective_selection(roots, engine);
    let blocks = compose_instruction_blocks(&selection);
    let system = if blocks.is_empty() {
        engine_prompt.into()
    } else {
        format!("{engine_prompt}\n\n{blocks}")
    };
    (system, selection)
}
