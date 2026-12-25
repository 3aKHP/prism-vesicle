use std::{collections::BTreeMap, io::Read, path::Path};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vesicle_harness::{
    AssetStack, EngineProfile, QualityMode, load_selection, parse_engine_profile,
};
use vesicle_instructions::{
    InstructionEngine, InstructionRoots, compose_system_prompt_with_instructions,
};
use vesicle_session::{SessionStore, SnapshotOptions, load_session_snapshot};
use vesicle_tools::{
    guarded_fs::{Directory, Kind, valid_native_component},
    roots::{PROJECT_CONTENT_ROOTS, ensure_writable_roots},
};

use crate::types::{
    StageBootstrapMetadata, StageBootstrapSource, StageError, StageSessionInspection,
    StartStageSessionOptions, StartedStageSession, parse_stage_bootstrap_metadata,
};

pub const STAGE_CONTEXT_VERSION: &str = "stage-context/v2";
const STAGE_COMPLETION_FILE_LIMIT: usize = 200;
const PROFILE_LIMIT: usize = 128 * 1024;
const PROMPT_LIMIT: usize = 4 * 1024 * 1024;
const CARD_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedStageContext {
    pub character_context: String,
    pub opening: String,
    pub unclosed_logic_marker: bool,
}

/// List guarded project-relative files eligible for Stage card selection.
/// Excludes scratch `tmp/` and `.gitkeep` stubs.
pub fn list_stage_card_paths(root_dir: &Path) -> Result<Vec<String>, StageError> {
    let project = root_dir.canonicalize().map_err(|error| {
        StageError::new(
            "stage.project_unavailable",
            format!("Project directory is unavailable: {error}"),
        )
    })?;
    let root = Directory::open(&project).map_err(|error| {
        StageError::new(
            "stage.project_unavailable",
            format!("Cannot open project directory: {error}"),
        )
    })?;

    let mut paths = Vec::new();
    for content_root in PROJECT_CONTENT_ROOTS {
        if paths.len() >= STAGE_COMPLETION_FILE_LIMIT {
            break;
        }
        let Ok(Some(info)) = root.info(content_root) else {
            continue;
        };
        if info.kind != Kind::Directory {
            continue;
        }
        let Ok(dir) = root.child(content_root) else {
            continue;
        };
        collect_cards(&dir, content_root, &mut paths);
    }
    paths.sort();
    Ok(paths)
}

fn collect_cards(dir: &Directory, prefix: &str, out: &mut Vec<String>) {
    if out.len() >= STAGE_COMPLETION_FILE_LIMIT {
        return;
    }
    let Ok(mut names) = dir.names() else {
        return;
    };
    names.sort();
    for name in names {
        if out.len() >= STAGE_COMPLETION_FILE_LIMIT {
            break;
        }
        let Ok(Some(info)) = dir.info(&name) else {
            continue;
        };
        let rel = format!("{prefix}/{name}");
        match info.kind {
            Kind::Directory => {
                if let Ok(child) = dir.child(&name) {
                    collect_cards(&child, &rel, out);
                }
            }
            Kind::File => {
                if name == ".gitkeep" {
                    continue;
                }
                out.push(rel);
            }
            Kind::Symlink | Kind::Other => {}
        }
    }
}

/// Enforce the strict Stage engine profile invariants:
/// - zero model-visible tools (`default_tools.is_empty()`)
/// - zero stop gates (`stop_gates.is_empty()`)
/// - quality mode must be observe-only (never `rewrite` or `strict`)
pub fn validate_stage_invariants(
    profile: &EngineProfile,
    quality_mode: QualityMode,
) -> Result<(), StageError> {
    if !profile.default_tools.is_empty() || !profile.stop_gates.is_empty() {
        return Err(StageError::new(
            "stage.invalid_profile",
            "The active Harness Stage profile must expose an empty tool surface and no stop gates.",
        ));
    }
    if !matches!(quality_mode, QualityMode::Observe | QualityMode::Off) {
        return Err(StageError::new(
            "stage.invalid_quality_mode",
            "Stage quality binding must be observe-only or off.",
        ));
    }
    Ok(())
}

/// Start a new Stage session from two guarded, immutable-at-bootstrap card inputs.
pub fn start_stage_session(
    options: &StartStageSessionOptions<'_>,
) -> Result<StartedStageSession, StageError> {
    let (character_rel, character_content) =
        read_content_root_text(options.root_dir, options.character_path)?;
    let (scenario_rel, scenario_content) =
        read_content_root_text(options.root_dir, options.scenario_path)?;

    let selection = load_selection(
        options.root_dir,
        options.user_config_dir,
        options.bundle_root,
    )
    .map_err(|code| StageError::new(code, format!("Failed to verify active Harness: {code}")))?;
    let stack = AssetStack::new(
        &selection,
        options.root_dir,
        options.user_config_dir,
        options.bundle_root,
    );

    let profile_path = "assets/engines/stage.profile.yaml";
    let profile_asset = stack
        .read_bounded(profile_path, PROFILE_LIMIT)
        .map_err(|code| StageError::new(code, format!("Cannot read Stage profile: {code}")))?;
    let profile = parse_engine_profile(&profile_asset.content, "stage")
        .map_err(|code| StageError::new(code, format!("Invalid Stage profile: {code}")))?;

    let quality_mode = selection
        .pack
        .inventory()
        .manifest()
        .quality_bindings
        .get("stage")
        .and_then(|bindings| bindings.get("anti-ai-flavor").copied())
        .unwrap_or(QualityMode::Off);
    validate_stage_invariants(&profile, quality_mode)?;

    let mut asset_entries = vec![json!({
        "path": profile_path,
        "sha256": sha256_hex(&profile_asset.content),
        "source": profile_asset.source.label(),
    })];
    let (engine_prompt, prompt_entries) = load_stage_engine_prompt(&stack, &profile)?;
    asset_entries.extend(prompt_entries);
    let template_path = "assets/templates/tpl_stage_context.md";
    let template_asset = stack
        .read_bounded(template_path, PROMPT_LIMIT)
        .map_err(|code| {
            StageError::new(code, format!("Cannot read Stage context template: {code}"))
        })?;
    asset_entries.push(json!({
        "path": template_path,
        "sha256": sha256_hex(&template_asset.content),
        "source": template_asset.source.label(),
    }));
    let assets_digest = sha256_hex(
        asset_entries
            .iter()
            .map(|entry| {
                format!(
                    "{}\0{}\0{}",
                    entry["path"].as_str().unwrap_or_default(),
                    entry["source"].as_str().unwrap_or_default(),
                    entry["sha256"].as_str().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
            .as_bytes(),
    );
    let assets_audit = json!({
        "sha256": assets_digest,
        "files": asset_entries,
    });
    let template = std::str::from_utf8(&template_asset.content).map_err(|_| {
        StageError::new(
            "stage.invalid_template",
            "Stage context template must be UTF-8.",
        )
    })?;

    let rendered = render_stage_context(template, &character_content, &scenario_content)?;
    let bootstrap = StageBootstrapMetadata {
        schema: "prism-stage-bootstrap/v1".into(),
        character: StageBootstrapSource {
            path: character_rel,
            sha256: sha256_hex(character_content.as_bytes()),
        },
        scenario: StageBootstrapSource {
            path: scenario_rel,
            sha256: sha256_hex(scenario_content.as_bytes()),
        },
        context_version: STAGE_CONTEXT_VERSION.into(),
        rendered_character_context: rendered.character_context,
        rendered_opening: rendered.opening,
    };

    let session_id = match options.session_id {
        Some(id) => id.to_owned(),
        None => {
            let uuid = vesicle_permissions::new_uuid().map_err(|error| {
                StageError::new("stage.uuid_failed", format!("Generate session id: {error}"))
            })?;
            format!("stage-{uuid}")
        }
    };
    let session = SessionStore::create(options.root_dir, &session_id)?;
    let root_failures: Vec<String> = ensure_writable_roots(options.root_dir)
        .into_iter()
        .map(|failure| format!("{}: {}", failure.root, failure.error))
        .collect();

    let roots = InstructionRoots {
        user: options.user_config_dir,
        project: options.root_dir,
    };
    let (instructional_prompt, instruction_selection) =
        compose_system_prompt_with_instructions(&engine_prompt, roots, InstructionEngine::Stage);
    let system_prompt = format!(
        "{instructional_prompt}\n\n{}",
        bootstrap.rendered_character_context
    );

    let bootstrap_json = serde_json::to_value(&bootstrap)
        .map_err(|error| StageError::new("stage.serialize_failed", error.to_string()))?;
    let mut system_meta = json!({
        "engine": "stage",
        "provider": options.provider,
        "providerId": options.provider_id,
        "model": options.model,
        "permissionMode": options.permission_mode,
        "profile": {
            "displayName": profile.display_name,
            "protocolVersion": profile.protocol_version,
            "tools": [],
            "effectiveModelTools": [],
            "validators": profile.validators,
            "stopGates": [],
        },
        "assets": assets_audit,
        "instructions": instruction_selection.audit_record(),
        "harness": selection.identity.session_identity(),
        "stageBootstrap": bootstrap_json,
    });
    if let Some(tier) = options.reasoning_tier {
        system_meta["reasoningTier"] = json!(tier);
    }

    let appended = session.append_many(vec![
        json!({
            "role": "system",
            "content": system_prompt,
            "metadata": system_meta,
        }),
        json!({
            "role": "assistant",
            "content": bootstrap.rendered_opening,
            "metadata": {
                "engine": "stage",
                "kind": "stage-bootstrap-opening",
            }
        }),
    ])?;

    let opening_record_uuid = appended
        .get(1)
        .and_then(|r| r["uuid"].as_str())
        .unwrap_or_default()
        .to_owned();
    let session_path = options
        .root_dir
        .join(".vesicle")
        .join("sessions")
        .join(format!("{session_id}.jsonl"));
    let warnings = compatibility_warnings(
        &character_content,
        &scenario_content,
        rendered.unclosed_logic_marker,
    );
    let quality_mode_str = match quality_mode {
        QualityMode::Off => "off",
        QualityMode::Observe => "observe",
        QualityMode::Rewrite => "rewrite",
        QualityMode::Strict => "strict",
        QualityMode::Analyze => "analyze",
    };

    Ok(StartedStageSession {
        session_id,
        session_path,
        system_prompt,
        opening: bootstrap.rendered_opening.clone(),
        opening_record_uuid,
        bootstrap,
        warnings,
        tools: Vec::new(),
        stop_gates: Vec::new(),
        validators: profile.validators,
        quality_mode: quality_mode_str.into(),
        root_failures,
    })
}

/// Check whether either frozen Stage card changed or became unavailable since bootstrap.
/// Does NOT mutate or reinterpret the frozen session context.
pub fn stage_source_drift(root_dir: &Path, bootstrap: &StageBootstrapMetadata) -> Vec<String> {
    let mut drifted = Vec::new();
    for source in [&bootstrap.character, &bootstrap.scenario] {
        let unchanged = read_content_root_text(root_dir, &source.path)
            .ok()
            .is_some_and(|(_, content)| sha256_hex(content.as_bytes()) == source.sha256);
        if !unchanged {
            drifted.push(source.path.clone());
        }
    }
    drifted
}

/// Inspect a persisted Stage session: extract frozen bootstrap metadata, detect
/// SHA-256 drift on disk, and verify zero-tools / zero-stopGates invariants.
pub fn inspect_stage_session(
    root_dir: &Path,
    session_id: &str,
) -> Result<StageSessionInspection, StageError> {
    let snapshot = load_session_snapshot(root_dir, session_id, SnapshotOptions::default())?;
    let engine = snapshot["engine"].as_str().unwrap_or_default().to_owned();
    if engine != "stage" {
        return Err(StageError::new(
            "stage.not_stage_session",
            format!("Session {session_id} is not a Stage session (engine: {engine})."),
        ));
    }
    let bootstrap = snapshot
        .get("stageBootstrap")
        .and_then(parse_stage_bootstrap_metadata)
        .ok_or_else(|| {
            StageError::new(
                "stage.missing_bootstrap",
                format!("Session {session_id} does not contain valid Stage bootstrap metadata."),
            )
        })?;
    let drifted_sources = stage_source_drift(root_dir, &bootstrap);
    let profile_meta = snapshot["records"]
        .as_array()
        .and_then(|records| {
            records
                .iter()
                .find(|r| r["role"] == "system" && r["metadata"]["stageBootstrap"].is_object())
        })
        .map(|r| &r["metadata"]["profile"]);
    let tools_opt = strict_string_array(profile_meta.and_then(|p| p.get("tools")));
    let effective_tools_opt =
        strict_string_array(profile_meta.and_then(|p| p.get("effectiveModelTools")));
    let stop_gates_opt = strict_string_array(profile_meta.and_then(|p| p.get("stopGates")));
    let invariants_ok = matches!(
        (&tools_opt, &effective_tools_opt, &stop_gates_opt),
        (Some(t), Some(et), Some(g)) if t.is_empty() && et.is_empty() && g.is_empty()
    );
    let tools = tools_opt.unwrap_or_default();
    let stop_gates = stop_gates_opt.unwrap_or_default();
    Ok(StageSessionInspection {
        session_id: session_id.to_owned(),
        engine,
        bootstrap,
        drifted_sources,
        tools,
        stop_gates,
        invariants_ok,
    })
}

pub fn render_stage_context(
    template: &str,
    character_content: &str,
    scenario_content: &str,
) -> Result<RenderedStageContext, StageError> {
    let (visible, logic, unclosed_logic_marker) = split_visible_scenario(scenario_content);
    let mut values = BTreeMap::new();
    values.insert("module_a.raw", character_content);
    values.insert("module_b.visible", visible);
    values.insert("module_b.logic", logic);

    let blocks = extract_fenced_blocks(template);
    if blocks.len() < 2 {
        return Err(StageError::new(
            "stage.invalid_template",
            "Stage context template must declare character and opening blocks.",
        ));
    }
    Ok(RenderedStageContext {
        character_context: fill_template(&blocks[0], &values)?,
        opening: fill_template(&blocks[1], &values)?,
        unclosed_logic_marker,
    })
}

pub fn compatibility_warnings(
    character_content: &str,
    scenario_content: &str,
    unclosed_logic_marker: bool,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if character_content.trim().is_empty() || scenario_content.trim().is_empty() {
        warnings.push(
            "An empty Stage input was frozen unchanged; add narrative material before relying on continuity."
                .into(),
        );
    }
    if !has_yaml_frontmatter(character_content) {
        warnings.push(
            "Module A has no YAML frontmatter; its supplied text was frozen unchanged.".into(),
        );
    }
    if !has_yaml_frontmatter(scenario_content) {
        warnings.push(
            "Module B has no YAML frontmatter; its supplied text was frozen unchanged.".into(),
        );
    }
    if !scenario_content.contains("<!--") {
        warnings.push(
            "Module B has no optional logic content; Stage will continue from visible material."
                .into(),
        );
    }
    if unclosed_logic_marker {
        warnings.push(
            "Module B has an unclosed HTML comment marker; it was kept in visible content unchanged."
                .into(),
        );
    }
    warnings.truncate(3);
    warnings
}

fn split_visible_scenario(content: &str) -> (&str, &str, bool) {
    let Some(start) = content.find("<!--") else {
        return (content, "", false);
    };
    if content[start + 4..].contains("-->") {
        (&content[..start], &content[start..], false)
    } else {
        (content, "", true)
    }
}

fn extract_fenced_blocks(template: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut rest = template;
    while let Some(fence_pos) = rest.find("```") {
        let after_open = &rest[fence_pos + 3..];
        let body_start = if let Some(stripped) = after_open.strip_prefix("\r\n") {
            stripped
        } else if let Some(stripped) = after_open.strip_prefix('\n') {
            stripped
        } else {
            rest = after_open;
            continue;
        };
        let Some(close_pos) = find_closing_fence(body_start) else {
            break;
        };
        let body = &body_start[..close_pos];
        let body = body
            .strip_suffix("\r\n")
            .or_else(|| body.strip_suffix('\n'))
            .unwrap_or(body);
        blocks.push(body.to_owned());
        rest = &body_start[close_pos + 3..];
    }
    blocks
}

fn find_closing_fence(text: &str) -> Option<usize> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let trimmed = line.strip_suffix('\n').unwrap_or(line);
        let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
        if trimmed == "```" {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

fn fill_template(template: &str, values: &BTreeMap<&str, &str>) -> Result<String, StageError> {
    let mut out = String::with_capacity(template.len());
    let mut cursor = 0;
    while let Some(rel_open) = template[cursor..].find('{') {
        let open = cursor + rel_open;
        out.push_str(&template[cursor..open]);
        let Some(rel_close) = template[open + 1..].find('}') else {
            out.push_str(&template[open..]);
            return Ok(out);
        };
        let close = open + 1 + rel_close;
        let key = &template[open + 1..close];
        if key.is_empty() || key.contains('{') {
            return Err(StageError::new(
                "stage.invalid_template",
                "Stage context template contains malformed placeholder.",
            ));
        }
        let Some(value) = values.get(key) else {
            return Err(StageError::new(
                "stage.invalid_template",
                format!("Stage context template has no value for {{{key}}}."),
            ));
        };
        out.push_str(value);
        cursor = close + 1;
    }
    out.push_str(&template[cursor..]);
    Ok(out)
}

fn has_yaml_frontmatter(content: &str) -> bool {
    let stripped = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    stripped.starts_with("---\n") || stripped.starts_with("---\r\n")
}

fn load_stage_engine_prompt(
    stack: &AssetStack<'_>,
    profile: &EngineProfile,
) -> Result<(String, Vec<Value>), StageError> {
    let mut blocks = Vec::new();
    let mut entries = Vec::new();
    let mut bytes = 0usize;
    for path in &profile.system_prompt {
        let asset = stack
            .read_bounded(path, PROMPT_LIMIT.saturating_sub(bytes))
            .map_err(|code| {
                StageError::new(
                    code,
                    format!("Cannot read Stage system prompt {path}: {code}"),
                )
            })?;
        bytes += asset.content.len();
        entries.push(json!({
            "path": path.replace('\\', "/"),
            "sha256": sha256_hex(&asset.content),
            "source": asset.source.label(),
        }));
        let text = std::str::from_utf8(&asset.content).map_err(|_| {
            StageError::new(
                "stage.invalid_prompt",
                format!("Stage system prompt {path} must be UTF-8."),
            )
        })?;
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            blocks.push(trimmed.to_owned());
        }
    }
    Ok((blocks.join("\n\n"), entries))
}

fn read_content_root_text(
    root_dir: &Path,
    requested: &str,
) -> Result<(String, String), StageError> {
    let logical = normalize_content_root_path(requested)?;
    let project = root_dir.canonicalize().map_err(|error| {
        StageError::new(
            "stage.project_unavailable",
            format!("Project directory is unavailable: {error}"),
        )
    })?;
    let mut dir = Directory::open(&project).map_err(|error| {
        StageError::new(
            "stage.project_unavailable",
            format!("Cannot open project directory: {error}"),
        )
    })?;
    let (parents, name) = logical.rsplit_once('/').ok_or_else(|| {
        StageError::new(
            "stage.invalid_path",
            format!("Path must name a file under a project content root: {requested}"),
        )
    })?;
    for part in parents.split('/').filter(|p| !p.is_empty()) {
        match dir.info(part).map_err(io_stage_error)? {
            Some(info) if info.kind == Kind::Directory => {
                dir = dir.child(part).map_err(io_stage_error)?;
            }
            Some(info) if info.kind == Kind::Symlink => {
                return Err(StageError::new(
                    "stage.symlink_rejected",
                    format!("Symbolic links are not allowed in Stage inputs: {requested}"),
                ));
            }
            _ => {
                return Err(StageError::new(
                    "stage.input_not_found",
                    format!("Stage input file is unavailable: {requested}"),
                ));
            }
        }
    }
    match dir.info(name).map_err(io_stage_error)? {
        Some(info) if info.kind == Kind::File => {}
        Some(info) if info.kind == Kind::Symlink => {
            return Err(StageError::new(
                "stage.symlink_rejected",
                format!("Symbolic links are not allowed in Stage inputs: {requested}"),
            ));
        }
        _ => {
            return Err(StageError::new(
                "stage.input_not_found",
                format!("Stage input file is unavailable: {requested}"),
            ));
        }
    }
    let mut file = dir
        .read_regular(name)
        .map_err(|msg| StageError::new("stage.io_error", msg))?;
    let mut bytes = Vec::new();
    (&mut file)
        .take((CARD_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(io_stage_error)?;
    if bytes.len() > CARD_LIMIT {
        return Err(StageError::new(
            "stage.input_too_large",
            format!("Stage input exceeds size limit: {requested}"),
        ));
    }
    let content = String::from_utf8(bytes).map_err(|_| {
        StageError::new(
            "stage.invalid_utf8",
            format!("Stage input must be valid UTF-8: {requested}"),
        )
    })?;
    Ok((logical, content))
}

fn normalize_content_root_path(requested: &str) -> Result<String, StageError> {
    if requested.is_empty() || requested.contains('\0') {
        return Err(StageError::new("stage.invalid_path", "Path is required."));
    }
    let slash = requested.replace('\\', "/");
    if slash.starts_with('/')
        || (slash
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && slash.as_bytes().get(1) == Some(&b':'))
    {
        return Err(StageError::new(
            "stage.invalid_path",
            "Only project-relative paths are allowed.",
        ));
    }
    let mut parts = Vec::new();
    for part in slash.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(StageError::new(
                        "stage.path_escape",
                        format!("Path escapes project root: {requested}"),
                    ));
                }
            }
            _ if !valid_native_component(part) => {
                return Err(StageError::new(
                    "stage.invalid_path",
                    format!("Unsafe project path: {requested}"),
                ));
            }
            _ => parts.push(part),
        }
    }
    let first = parts.first().copied().unwrap_or_default();
    if !PROJECT_CONTENT_ROOTS.contains(&first) {
        return Err(StageError::new(
            "stage.disallowed_root",
            format!(
                "Path must be under one of: {}.",
                PROJECT_CONTENT_ROOTS.join(", ")
            ),
        ));
    }
    if parts.len() < 2 {
        return Err(StageError::new(
            "stage.invalid_path",
            format!("Path must name a file under {first}/: {requested}"),
        ));
    }
    Ok(parts.join("/"))
}

fn strict_string_array(value: Option<&Value>) -> Option<Vec<String>> {
    let arr = value?.as_array()?;
    arr.iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn io_stage_error(error: std::io::Error) -> StageError {
    StageError::new("stage.io_error", format!("Stage filesystem error: {error}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
