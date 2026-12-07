use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PROCESS_ENV_POLICY_VERSION: u32 = 2;
pub const PROCESS_RUNTIME_POLICY_VERSION: u32 = 2;

/// Field order is part of the TypeScript approval hash format.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessExecutionPlan {
    pub command: String,
    pub cwd: String,
    pub shell: String,
    pub executable_path: String,
    pub runtime_policy_version: u32,
    pub timeout_ms: u32,
    pub env_policy_version: u32,
    pub run_in_background: bool,
}

pub fn execution_plan_hash(plan: &ProcessExecutionPlan) -> String {
    sha256_hex(serde_json::to_string(plan).expect("serializable execution plan"))
}

pub fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub struct ShellCommand {
    pub command: String,
    pub timeout_ms: u32,
    pub run_in_background: bool,
}

impl ShellCommand {
    pub fn parse(arguments: &str) -> Result<Self, String> {
        let args: Value = serde_json::from_str(arguments)
            .map_err(|_| "shell_exec arguments must be valid JSON.")?;
        let command = args["command"]
            .as_str()
            .ok_or("shell_exec requires a string command.")?
            .trim_matches(|ch: char| ch.is_whitespace() && ch != '\u{85}' || ch == '\u{feff}');
        let timeout_ms = match args.get("timeoutMs") {
            Some(value) => {
                let timeout = value
                    .as_f64()
                    .ok_or("shell_exec timeoutMs must be a number.")?;
                if timeout.fract() != 0.0 || !(1.0..=600_000.0).contains(&timeout) {
                    return Err("shell_exec timeoutMs must be an integer from 1 to 600000.".into());
                }
                timeout as u32
            }
            None => 120_000,
        };
        let run_in_background = args
            .get("runInBackground")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or("shell_exec runInBackground must be a boolean.")
            })
            .transpose()?
            .unwrap_or(false);
        if command.is_empty() {
            return Err("shell_exec requires a non-empty command.".into());
        }
        Ok(Self {
            command: command.into(),
            timeout_ms,
            run_in_background,
        })
    }

    pub fn into_plan(self, shell: String, executable_path: String) -> ProcessExecutionPlan {
        ProcessExecutionPlan {
            command: self.command,
            cwd: ".".into(),
            shell,
            executable_path,
            runtime_policy_version: PROCESS_RUNTIME_POLICY_VERSION,
            timeout_ms: self.timeout_ms,
            env_policy_version: PROCESS_ENV_POLICY_VERSION,
            run_in_background: self.run_in_background,
        }
    }
}

/// Resolve a validated command against the current host shell profile.
pub trait ShellPlanResolver {
    fn resolve(
        &self,
        command: ShellCommand,
        interpreter: &str,
    ) -> Result<ProcessExecutionPlan, String>;
}

impl<F> ShellPlanResolver for F
where
    F: Fn(ShellCommand, &str) -> Result<ProcessExecutionPlan, String>,
{
    fn resolve(
        &self,
        command: ShellCommand,
        interpreter: &str,
    ) -> Result<ProcessExecutionPlan, String> {
        self(command, interpreter)
    }
}
