use std::{collections::BTreeMap, fmt, path::PathBuf};

use serde::{Deserialize, Serialize};

pub const SKILL_ACTIVATION_KIND: &str = "skill-activation";
pub const SKILL_REATTACH_KIND: &str = "skill-activation-reattach";
pub const SKILL_CATALOG_RECORD_KIND: &str = "skill-catalog";
pub const SKILL_CONTEXT_LOST_KIND: &str = "skill-context-lost";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillScope {
    Harness,
    User,
    Host,
    Project,
    Installed,
}

impl SkillScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Harness => "harness",
            Self::User => "user",
            Self::Host => "host",
            Self::Project => "project",
            Self::Installed => "installed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "harness" => Some(Self::Harness),
            "user" => Some(Self::User),
            "host" => Some(Self::Host),
            "project" => Some(Self::Project),
            "installed" => Some(Self::Installed),
            _ => None,
        }
    }
}

impl fmt::Display for SkillScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Active filesystem discovery scopes. `installed` is resolved separately from
/// the Skill Store by the session catalog.
pub const DISCOVERY_SCOPES: [SkillScope; 4] = [
    SkillScope::Harness,
    SkillScope::User,
    SkillScope::Project,
    SkillScope::Host,
];

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillDiagnosticKind {
    MissingFrontmatter,
    MissingClosingFence,
    InvalidUtf8,
    OversizedSkill,
    NameMissing,
    NameInvalid,
    NameDirectoryMismatch,
    DescriptionMissing,
    DescriptionEmpty,
    DescriptionOversized,
    UnsupportedField,
    AllowedToolsIgnored,
    ResourcePathUnsafe,
    ResourceSymlink,
    ResourceOversized,
    ResourceCountOversize,
    ParseError,
    NotARegularFile,
    LinkedRoot,
    ReadError,
    Shadowed,
    Invalid,
}

impl SkillDiagnosticKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MissingFrontmatter => "missing-frontmatter",
            Self::MissingClosingFence => "missing-closing-fence",
            Self::InvalidUtf8 => "invalid-utf8",
            Self::OversizedSkill => "oversized-skill",
            Self::NameMissing => "name-missing",
            Self::NameInvalid => "name-invalid",
            Self::NameDirectoryMismatch => "name-directory-mismatch",
            Self::DescriptionMissing => "description-missing",
            Self::DescriptionEmpty => "description-empty",
            Self::DescriptionOversized => "description-oversized",
            Self::UnsupportedField => "unsupported-field",
            Self::AllowedToolsIgnored => "allowed-tools-ignored",
            Self::ResourcePathUnsafe => "resource-path-unsafe",
            Self::ResourceSymlink => "resource-symlink",
            Self::ResourceOversized => "resource-oversized",
            Self::ResourceCountOversize => "resource-count-oversize",
            Self::ParseError => "parse-error",
            Self::NotARegularFile => "not-a-regular-file",
            Self::LinkedRoot => "linked-root",
            Self::ReadError => "read-error",
            Self::Shadowed => "shadowed",
            Self::Invalid => "invalid",
        }
    }
}

impl fmt::Display for SkillDiagnosticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SkillDiagnostic {
    pub kind: SkillDiagnosticKind,
    pub message: String,
}

impl SkillDiagnostic {
    pub fn new(kind: SkillDiagnosticKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    pub unknown_fields: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillResourceKind {
    Reference,
    Asset,
    Script,
    Other,
}

impl SkillResourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Asset => "asset",
            Self::Script => "script",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for SkillResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SkillResource {
    pub path: String,
    pub kind: SkillResourceKind,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedSkillMarkdown {
    pub metadata: SkillMetadata,
    pub body: String,
    pub body_sha256: String,
    pub bytes: usize,
    pub lines: usize,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseSkillResult {
    Ok(Box<ParsedSkillMarkdown>),
    Err { diagnostics: Vec<SkillDiagnostic> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedSkillContent {
    pub metadata: SkillMetadata,
    pub body: String,
    pub body_sha256: String,
    pub bytes: usize,
    pub lines: usize,
    pub resources: Vec<SkillResource>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoadedSkillOutcome {
    Ok(Box<LoadedSkillContent>),
    Err { diagnostics: Vec<SkillDiagnostic> },
}

impl LoadedSkillOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok(_))
    }

    pub fn ok(&self) -> Option<&LoadedSkillContent> {
        match self {
            Self::Ok(content) => Some(content),
            Self::Err { .. } => None,
        }
    }

    pub fn diagnostics(&self) -> &[SkillDiagnostic] {
        match self {
            Self::Ok(content) => &content.diagnostics,
            Self::Err { diagnostics } => diagnostics,
        }
    }
}

/// One skill root read from disk. `root_directory` is internal host state and
/// must never appear in model-visible catalog entries or diagnostics.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadedSkill {
    pub name: String,
    pub scope: SkillScope,
    pub root_directory: PathBuf,
    pub parsed: LoadedSkillOutcome,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SkillCatalogEntry {
    pub name: String,
    pub description: String,
    pub scope: SkillScope,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OmittedSkill {
    pub name: String,
    pub scope: SkillScope,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SkillCatalog {
    pub entries: Vec<SkillCatalogEntry>,
    pub hash: String,
    pub omitted: Vec<OmittedSkill>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillToolEvent {
    #[serde(rename_all = "camelCase")]
    SkillActivation {
        name: String,
        scope: SkillScope,
        content_hash: String,
        already_active: bool,
        resources: Vec<SkillResource>,
        diagnostics: Vec<SkillDiagnostic>,
    },
    #[serde(rename_all = "camelCase")]
    SkillResourceRead {
        name: String,
        path: String,
        bytes: u64,
        truncated: bool,
    },
    #[serde(rename_all = "camelCase")]
    SkillScriptExec {
        name: String,
        content_hash: String,
        resource_hash: String,
        path: String,
        interpreter: String,
        args: Vec<String>,
    },
}
