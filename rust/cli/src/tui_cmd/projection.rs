//! Pure read-only projections from durable Rust domain state (`vesicle-session`,
//! `vesicle-checkpoints`, `vesicle-validators`, `vesicle-subagents`,
//! `vesicle-skills`, `vesicle-quality`) into `vesicle-tui` view DTOs.

use std::path::Path;

use serde_json::Value;
use vesicle_agent_loop::provider::{MessageRole, ToolCall, VesicleMessage};
use vesicle_checkpoints::rewind::list_rewind_points;
use vesicle_permissions::PermissionRequest;
use vesicle_providers::ReasoningTier;
use vesicle_session::{
    SnapshotHead, build_candidate_tree, list_sessions, load_session_records,
    title::project_session_title,
};
use vesicle_subagents::{AgentMetadata, AgentStatus};
use vesicle_tui::{
    app::PendingHostInteraction,
    chat_view::SidebarArtifact,
    panels::{
        BranchBundleStatus, BranchTreeCandidate, BranchTreeFork, HarnessIdentityRef,
        MigrationFindingSeverity, MigrationPreflightFinding, MigrationPreflightReport,
        MigrationVerdict, RewindDiffStats, RewindPoint, SessionPendingEngineSwitch,
        SessionPendingGate, SessionPendingPermission, SessionPendingQuality,
        SessionPendingQuestion, SessionSummary,
    },
    side_question::FrozenSideContext,
    transcript::{
        AgentCardStatus, AgentCardView, ReasoningView, StagePacketView, ToolCardView, ToolStage,
        TranscriptBody, TranscriptItem, TranscriptRole, UsageSummary,
    },
};
use vesicle_validators::scan_artifacts;

/// Project active-branch session records into `TranscriptItem`s for Chat rendering.
pub fn project_transcript_items(records: &[Value], active_engine: &str) -> Vec<TranscriptItem> {
    let mut items = Vec::new();
    for (idx, record) in records.iter().enumerate() {
        let id = record["uuid"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("rec-{idx}"));
        let role = record["role"].as_str().unwrap_or("");
        let content = record["content"].as_str().unwrap_or("").to_owned();
        let kind = record["metadata"]["kind"].as_str();

        match role {
            "user" => {
                if kind == Some("compaction-summary") {
                    items.push(TranscriptItem {
                        id,
                        role: TranscriptRole::System,
                        body: TranscriptBody::System {
                            text: content,
                            is_error: false,
                            is_compact_summary: true,
                        },
                    });
                } else if !content.is_empty() {
                    items.push(TranscriptItem {
                        id,
                        role: TranscriptRole::User,
                        body: TranscriptBody::User {
                            text: content,
                            images: Vec::new(),
                        },
                    });
                }
            }
            "assistant" => {
                let reasoning = record["reasoningContent"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| ReasoningView {
                        content: s.to_owned(),
                        streaming: false,
                    });
                let engine = record["engine"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| Some(active_engine.to_owned()));
                let model = record["model"].as_str().map(str::to_owned);
                let is_bootstrap_opening =
                    record["metadata"]["kind"].as_str() == Some("stage-bootstrap-opening");
                let stage = if active_engine == "stage" {
                    StagePacketView::parse(&content, is_bootstrap_opening, false)
                } else {
                    None
                };
                if !content.is_empty() || reasoning.is_some() {
                    items.push(TranscriptItem {
                        id,
                        role: TranscriptRole::Assistant,
                        body: TranscriptBody::Assistant {
                            content,
                            engine,
                            model,
                            reasoning,
                            stage,
                        },
                    });
                }
            }
            "tool" => {
                let name = record["metadata"]["toolName"]
                    .as_str()
                    .unwrap_or("tool")
                    .to_owned();
                let ok = record["toolOk"].as_bool().unwrap_or(true);
                let target = record["metadata"]["path"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| content.lines().next().unwrap_or("").to_owned());
                items.push(TranscriptItem {
                    id,
                    role: TranscriptRole::Tool,
                    body: TranscriptBody::Tool(ToolCardView {
                        stage: ToolStage::Result,
                        name,
                        target,
                        ok,
                        hunk_header: None,
                        diff_lines: Vec::new(),
                        outcome: None,
                        error_summary: (!ok).then_some(content),
                        images: Vec::new(),
                    }),
                });
            }
            "system" if kind == Some("compaction-summary") => {
                items.push(TranscriptItem {
                    id,
                    role: TranscriptRole::System,
                    body: TranscriptBody::System {
                        text: content,
                        is_error: false,
                        is_compact_summary: true,
                    },
                });
            }
            _ => {}
        }
    }
    items
}

/// Inputs for projecting a frozen, sanitized `/btw` context snapshot.
pub struct FrozenSideContextInput<'a> {
    pub session_id: &'a str,
    pub engine: &'a str,
    pub provider_id: &'a str,
    pub model_id: &'a str,
    pub reasoning_tier: Option<ReasoningTier>,
    pub vision_enabled: bool,
    pub engine_system_prompt: &'a str,
}

/// Extract a frozen, sanitized `/btw` context snapshot from a session snapshot JSON.
pub fn project_frozen_side_context(
    input: &FrozenSideContextInput<'_>,
    snapshot: &Value,
) -> FrozenSideContext {
    let mut messages = Vec::new();
    if let Some(raw_msgs) = snapshot["messages"].as_array() {
        for msg in raw_msgs {
            let role = match msg["role"].as_str() {
                Some("user") => MessageRole::User,
                Some("assistant") => MessageRole::Assistant,
                Some("tool") => MessageRole::Tool,
                Some("system") => MessageRole::System,
                _ => continue,
            };
            let tool_calls = msg["toolCalls"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|tc| {
                            Some(ToolCall {
                                id: tc["id"].as_str()?.to_owned(),
                                name: tc["name"].as_str()?.to_owned(),
                                arguments: String::new(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            messages.push(VesicleMessage {
                role,
                content: msg["content"].as_str().unwrap_or("").to_owned(),
                kind: None,
                reasoning_content: None,
                thinking_blocks: None,
                tool_call_id: msg["toolCallId"].as_str().map(str::to_owned),
                tool_ok: msg["toolOk"].as_bool(),
                tool_calls,
                provider_state: None,
                web_search: None,
                images: msg["images"].as_array().cloned(),
            });
        }
    }
    FrozenSideContext::capture(
        input.session_id,
        input.engine,
        input.provider_id,
        input.model_id,
        None,
        input.reasoning_tier,
        input.vision_enabled,
        input.engine_system_prompt,
        &messages,
    )
}

/// Extract any durable pending interaction recorded in a session snapshot.
pub fn project_pending_interaction(snapshot: &Value) -> Option<PendingHostInteraction> {
    if let Some(perm) = snapshot.get("pendingPermission").filter(|v| v.is_object())
        && let Ok(request) = serde_json::from_value::<PermissionRequest>(perm.clone())
    {
        return Some(PendingHostInteraction::Permission(Box::new(request)));
    }
    if let Some(gate_val) = snapshot.get("pendingGate").filter(|v| v.is_object())
        && let Some(tool_call_id) = gate_val["toolCallId"].as_str()
        && let Ok(gate) = serde_json::from_value(gate_val["request"].clone())
    {
        return Some(PendingHostInteraction::Gate {
            gate,
            tool_call_id: tool_call_id.to_owned(),
        });
    }
    if let Some(sw_val) = snapshot
        .get("pendingEngineSwitch")
        .filter(|v| v.is_object())
        && let Some(tool_call_id) = sw_val["toolCallId"].as_str()
        && let Ok(request) = serde_json::from_value(sw_val["request"].clone())
    {
        return Some(PendingHostInteraction::EngineSwitch {
            request,
            tool_call_id: tool_call_id.to_owned(),
        });
    }
    if let Some(q_val) = snapshot
        .get("pendingUserQuestion")
        .filter(|v| v.is_object())
        && let Some(tool_call_id) = q_val["toolCallId"].as_str()
        && let Ok(question) = serde_json::from_value(q_val["request"].clone())
    {
        return Some(PendingHostInteraction::Question {
            question,
            tool_call_id: tool_call_id.to_owned(),
        });
    }
    None
}

/// Compute aggregate token usage from session records.
pub fn project_session_usage(records: &[Value]) -> Option<UsageSummary> {
    let mut summary = UsageSummary::default();
    let mut seen = false;
    for rec in records {
        if let Some(usage) = rec.get("usage").filter(|v| v.is_object()) {
            seen = true;
            let input = usage["inputTokens"].as_u64().unwrap_or(0);
            let output = usage["outputTokens"].as_u64().unwrap_or(0);
            let cached = usage["cachedInputTokens"].as_u64().unwrap_or(0);
            summary.input_tokens = summary.input_tokens.saturating_add(input);
            summary.output_tokens = summary.output_tokens.saturating_add(output);
            summary.cached_input_tokens = summary.cached_input_tokens.saturating_add(cached);
            if input > 0 {
                summary.context_input_tokens = input;
            }
        }
    }
    seen.then_some(summary)
}

/// Project project-root artifacts into sidebar entries.
pub fn project_sidebar_artifacts(project_root: &Path) -> Vec<SidebarArtifact> {
    scan_artifacts(project_root)
        .into_iter()
        .map(|entry| SidebarArtifact {
            path: entry.path,
            quality_warning: false,
        })
        .collect()
}

/// Project SubAgent metadata list into sidebar/transcript `AgentCardView`s.
pub fn project_agent_cards(agents: &[AgentMetadata]) -> Vec<AgentCardView> {
    agents
        .iter()
        .map(|a| {
            let status = match a.status {
                AgentStatus::Created => AgentCardStatus::Queued,
                AgentStatus::Running => AgentCardStatus::Running,
                AgentStatus::Completed => AgentCardStatus::Completed,
                AgentStatus::Failed => AgentCardStatus::Failed,
                AgentStatus::Cancelled => AgentCardStatus::Cancelled,
            };
            AgentCardView {
                run_id: a.run_id.clone(),
                handle: a.handle.clone(),
                profile_id: a.spec.profile_id.clone(),
                mode: format!("{:?}", a.spec.mode).to_lowercase(),
                description: a.spec.description.clone(),
                status,
                delivery: None,
                progress: None,
                result_preview: a.result.clone(),
                tool_uses: None,
                total_tokens: a
                    .usage
                    .as_ref()
                    .and_then(|u| u.total_tokens)
                    .map(|t| t.max(0.0) as u64),
                elapsed_ms: None,
                parent_session_id: Some(a.spec.parent_session_id.clone()),
            }
        })
        .collect()
}

/// Project all project sessions for `/resume` picker.
pub fn project_session_summaries(project_root: &Path) -> Result<Vec<SessionSummary>, String> {
    let raw = list_sessions(project_root, false).map_err(|e| e.message)?;
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let session_id = entry["sessionId"].as_str().unwrap_or("").to_owned();
        if session_id.is_empty() {
            continue;
        }
        let title = entry["title"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let preview = entry["preview"].as_str().unwrap_or("").to_owned();
        let record_count = entry["recordCount"].as_u64().unwrap_or(0) as usize;
        let updated_at = entry["updatedAt"].as_str().unwrap_or("").to_owned();
        let pending_gate = entry["pendingGate"]["gate"]
            .as_str()
            .map(|g| SessionPendingGate {
                gate: g.to_owned(),
                summary: entry["pendingGate"]["summary"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            });
        let pending_engine_switch =
            entry["pendingEngineSwitch"]["targetEngine"]
                .as_str()
                .map(|t| SessionPendingEngineSwitch {
                    target_engine: t.to_owned(),
                    reason: entry["pendingEngineSwitch"]["reason"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                });
        let pending_user_question =
            entry["pendingUserQuestion"]["header"]
                .as_str()
                .map(|h| SessionPendingQuestion {
                    header: h.to_owned(),
                    question: entry["pendingUserQuestion"]["question"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                });
        let pending_permission =
            entry["pendingPermission"]["toolName"]
                .as_str()
                .map(|t| SessionPendingPermission {
                    tool: t.to_owned(),
                    command: entry["pendingPermission"]["command"]
                        .as_str()
                        .map(str::to_owned),
                });
        let pending_quality =
            entry["pendingQuality"]["state"]
                .as_str()
                .map(|s| SessionPendingQuality {
                    state: s.to_owned(),
                    finding_count: entry["pendingQuality"]["findingCount"]
                        .as_u64()
                        .unwrap_or(0) as usize,
                });
        out.push(SessionSummary {
            session_id,
            title,
            preview,
            record_count,
            updated_at,
            pending_gate,
            pending_engine_switch,
            pending_user_question,
            pending_permission,
            pending_quality,
        });
    }
    Ok(out)
}

/// Project candidate branch tree for `/branch` (`Ctrl+B`) picker.
pub fn project_branch_tree(
    project_root: &Path,
    session_id: &str,
) -> Result<Vec<BranchTreeFork>, String> {
    let records = load_session_records(project_root, session_id).map_err(|e| e.message)?;
    let raw_forks = build_candidate_tree(&records).map_err(|e| e.message)?;
    Ok(raw_forks.iter().filter_map(parse_branch_fork).collect())
}

fn parse_branch_fork(value: &Value) -> Option<BranchTreeFork> {
    let fork_record_uuid = value["forkRecordUuid"].as_str()?.to_owned();
    let prompt_excerpt = value["promptExcerpt"].as_str().unwrap_or("").to_owned();
    let active_path = value["activePath"].as_bool().unwrap_or(false);
    let candidates = value["candidates"]
        .as_array()
        .map(|arr| arr.iter().filter_map(parse_branch_candidate).collect())
        .unwrap_or_default();
    Some(BranchTreeFork {
        fork_record_uuid,
        prompt_excerpt,
        active_path,
        candidates,
    })
}

fn parse_branch_candidate(value: &Value) -> Option<BranchTreeCandidate> {
    let root_uuid = value["rootUuid"].as_str()?.to_owned();
    let endpoint_uuid = value["endpointUuid"].as_str()?.to_owned();
    let excerpt = value["excerpt"].as_str().unwrap_or("").to_owned();
    let ts = value["ts"].as_str().unwrap_or("").to_owned();
    let active_path = value["activePath"].as_bool().unwrap_or(false);
    let authored_turn_count = value["authoredTurnCount"].as_u64().unwrap_or(1) as usize;
    let bundle_status = match value["bundleStatus"].as_str() {
        Some("bundled") => BranchBundleStatus::Bundled,
        Some("degraded") => BranchBundleStatus::Degraded,
        _ => BranchBundleStatus::Missing,
    };
    let tainted = value["tainted"].as_bool().unwrap_or(false);
    let fork = value.get("fork").and_then(parse_branch_fork).map(Box::new);
    Some(BranchTreeCandidate {
        root_uuid,
        endpoint_uuid,
        excerpt,
        ts,
        active_path,
        authored_turn_count,
        bundle_status,
        tainted,
        fork,
    })
}

/// Project selectable rewind points for `/rewind`.
pub fn project_rewind_points(
    project_root: &Path,
    session_id: &str,
) -> Result<Vec<RewindPoint>, String> {
    let raw = list_rewind_points(project_root, session_id, SnapshotHead::Latest)
        .map_err(|e| e.message)?;
    let values = serde_json::to_value(&raw).map_err(|e| e.to_string())?;
    let mut points = Vec::new();
    if let Some(arr) = values.as_array() {
        for item in arr {
            let Some(uuid) = item["uuid"].as_str() else {
                continue;
            };
            points.push(RewindPoint {
                uuid: uuid.to_owned(),
                parent_uuid: item["parentUuid"].as_str().map(str::to_owned),
                content: item["content"].as_str().unwrap_or("").to_owned(),
                timestamp: item["timestamp"].as_str().unwrap_or("").to_owned(),
                branch_head_uuid: item["branchHeadUuid"].as_str().map(str::to_owned),
                turn_diff_stats: parse_diff_stats(&item["turnDiffStats"]),
                diff_stats: parse_diff_stats(&item["diffStats"]),
                checkpoint_tainted: item["checkpointTainted"].as_bool().unwrap_or(false),
                failed_turn: item["failedTurn"].as_bool().unwrap_or(false),
            });
        }
    }
    Ok(points)
}

pub fn parse_diff_stats(value: &Value) -> Option<RewindDiffStats> {
    if !value.is_object() {
        return None;
    }
    let files_changed = value["filesChanged"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(RewindDiffStats {
        files_changed,
        insertions: value["insertions"].as_u64().unwrap_or(0) as usize,
        deletions: value["deletions"].as_u64().unwrap_or(0) as usize,
    })
}

/// Convert a migration preflight JSON report into `MigrationPreflightReport`.
pub fn project_migration_preflight(
    session_id: &str,
    engine: &str,
    report: &Value,
) -> Option<MigrationPreflightReport> {
    let required = report["migrationRequired"].as_bool().unwrap_or(false);
    if !required {
        return None;
    }
    let verdict = match report["verdict"].as_str() {
        Some("blocking") => MigrationVerdict::Blocking,
        Some("warning") => MigrationVerdict::Warning,
        _ => MigrationVerdict::Clean,
    };
    let parse_id = |v: &Value| {
        Some(HarnessIdentityRef {
            pack_id: v["packId"].as_str()?.to_owned(),
            pack_version: v["packVersion"].as_str()?.to_owned(),
        })
    };
    let findings = report["findings"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let sev = match f["severity"].as_str() {
                        Some("blocking") => MigrationFindingSeverity::Blocking,
                        _ => MigrationFindingSeverity::Warning,
                    };
                    Some(MigrationPreflightFinding {
                        severity: sev,
                        layer: f["layer"].as_str().unwrap_or("harness").to_owned(),
                        message: f["message"].as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(MigrationPreflightReport {
        session_id: session_id.to_owned(),
        engine: engine.to_owned(),
        from: parse_id(&report["from"]),
        to: parse_id(&report["to"]),
        findings,
        verdict,
    })
}

/// Read the durable projected session title from records, if any.
pub fn project_title_from_records(records: &[Value]) -> Option<String> {
    project_session_title(records)
        .and_then(|val| val["title"].as_str().map(str::to_owned))
        .filter(|t| !t.is_empty())
}
