use std::{
    fmt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vesicle_permissions::PermissionMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageError {
    pub code: &'static str,
    pub message: String,
}

impl StageError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for StageError {}

impl From<vesicle_session::SessionError> for StageError {
    fn from(error: vesicle_session::SessionError) -> Self {
        Self::new("stage.session_error", error.message)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct StageBootstrapSource {
    pub path: String,
    pub sha256: String,
}

/// Frozen host-owned context for one Stage session. Never regenerated on resume.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageBootstrapMetadata {
    pub schema: String,
    pub character: StageBootstrapSource,
    pub scenario: StageBootstrapSource,
    pub context_version: String,
    pub rendered_character_context: String,
    pub rendered_opening: String,
}

pub fn parse_stage_bootstrap_metadata(value: &Value) -> Option<StageBootstrapMetadata> {
    let obj = value.as_object()?;
    if obj.get("schema")?.as_str()? != "prism-stage-bootstrap/v1" {
        return None;
    }
    let context_version = obj.get("contextVersion")?.as_str()?;
    if context_version != "stage-context/v1" && context_version != "stage-context/v2" {
        return None;
    }
    let rendered_character_context = obj.get("renderedCharacterContext")?.as_str()?.to_owned();
    let rendered_opening = obj.get("renderedOpening")?.as_str()?.to_owned();
    let parse_source = |key: &str| -> Option<StageBootstrapSource> {
        let s = obj.get(key)?.as_object()?;
        Some(StageBootstrapSource {
            path: s.get("path")?.as_str()?.to_owned(),
            sha256: s.get("sha256")?.as_str()?.to_owned(),
        })
    };
    Some(StageBootstrapMetadata {
        schema: "prism-stage-bootstrap/v1".into(),
        character: parse_source("character")?,
        scenario: parse_source("scenario")?,
        context_version: context_version.to_owned(),
        rendered_character_context,
        rendered_opening,
    })
}

pub struct StartStageSessionOptions<'a> {
    pub root_dir: &'a Path,
    pub user_config_dir: &'a Path,
    pub bundle_root: &'a Path,
    pub character_path: &'a str,
    pub scenario_path: &'a str,
    pub provider: &'a str,
    pub provider_id: &'a str,
    pub model: &'a str,
    pub permission_mode: PermissionMode,
    pub reasoning_tier: Option<&'a str>,
    pub session_id: Option<&'a str>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartedStageSession {
    pub session_id: String,
    pub session_path: PathBuf,
    pub system_prompt: String,
    pub opening: String,
    pub opening_record_uuid: String,
    pub bootstrap: StageBootstrapMetadata,
    pub warnings: Vec<String>,
    pub tools: Vec<String>,
    pub stop_gates: Vec<String>,
    pub validators: Vec<String>,
    pub quality_mode: String,
    pub root_failures: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageSessionInspection {
    pub session_id: String,
    pub engine: String,
    pub bootstrap: StageBootstrapMetadata,
    pub drifted_sources: Vec<String>,
    pub tools: Vec<String>,
    pub stop_gates: Vec<String>,
    pub invariants_ok: bool,
}
