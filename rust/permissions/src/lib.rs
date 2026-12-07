//! Provider- and UI-neutral tool approval policy and durable requests.

mod broker;
mod request;
mod shell;

pub use broker::ToolPermissionBroker;
pub use request::{
    PermissionAgent, PermissionRequest, PermissionResolution, create_permission_request, new_uuid,
    normalize_permission_request, parse_permission_request, parse_permission_resolution,
    request_for_plan, timestamp,
};
pub use shell::{
    PROCESS_ENV_POLICY_VERSION, PROCESS_RUNTIME_POLICY_VERSION, ProcessExecutionPlan, ShellCommand,
    ShellPlanResolver, execution_plan_hash, sha256_hex,
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum PermissionMode {
    Manual,
    Inertia,
    #[default]
    Momentum,
    Yolo,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionClass {
    Observe,
    Mutate,
    SkillExec,
    ArbitraryExec,
    Interaction,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPolicyDecision {
    Allow,
    Ask,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionSource {
    Policy,
    User,
    CliOverride,
}

#[derive(Clone, Debug)]
pub struct PermissionRuntimeOptions {
    pub mode: PermissionMode,
    pub dangerously_skip_permissions: bool,
    pub shell_exec_enabled: bool,
    pub shell_interpreter: String,
}

impl Default for PermissionRuntimeOptions {
    fn default() -> Self {
        Self {
            mode: PermissionMode::Momentum,
            dangerously_skip_permissions: false,
            shell_exec_enabled: false,
            shell_interpreter: "auto".into(),
        }
    }
}

pub fn permission_class_for_tool(name: &str) -> PermissionClass {
    use PermissionClass::*;
    match name {
        "request_confirmation" | "request_engine_switch" | "ask_user_question" => Interaction,
        "run_skill_script" => SkillExec,
        "shell_exec" => ArbitraryExec,
        "stat_path"
        | "list_directory"
        | "grep_files"
        | "read_file"
        | "view_image"
        | "web_search"
        | "web_fetch"
        | "web_map"
        | "web_crawl"
        | "web_research"
        | "list_agents"
        | "wait_agent"
        | "shell_output"
        | "read_instructions"
        | "read_skill_resource" => Observe,
        "update_instructions" => Mutate,
        _ => Mutate,
    }
}

pub fn evaluate_permission_policy(
    mode: PermissionMode,
    class: PermissionClass,
) -> PermissionPolicyDecision {
    use PermissionClass::*;
    use PermissionMode::*;
    use PermissionPolicyDecision::*;
    match (mode, class) {
        (_, Interaction) | (Yolo, _) | (Inertia, Observe) => Allow,
        (Manual | Inertia, _) | (Momentum, ArbitraryExec) => Ask,
        (Momentum, _) => Allow,
    }
}

pub fn restore_permission_mode(
    recorded: Option<PermissionMode>,
    explicit: Option<PermissionMode>,
    default: PermissionMode,
    dangerously_skip_permissions: bool,
) -> (PermissionMode, bool) {
    match (dangerously_skip_permissions, explicit, recorded) {
        (true, _, _) => (PermissionMode::Yolo, false),
        (false, Some(mode), _) => (mode, false),
        (false, None, Some(PermissionMode::Yolo)) => (PermissionMode::Momentum, true),
        (false, None, mode) => (mode.unwrap_or(default), false),
    }
}
