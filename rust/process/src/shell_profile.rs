use std::{
    env, fs,
    path::{Path, PathBuf},
    str::FromStr,
};

use serde::{Deserialize, Serialize, de::value::StrDeserializer};
use vesicle_permissions::{ProcessExecutionPlan, ShellCommand, ShellPlanResolver};

use crate::runtime::{ProcessOptions, execute_process_argv};

const PLATFORM: &str = if cfg!(windows) {
    "win32"
} else if cfg!(target_os = "macos") {
    "darwin"
} else {
    env::consts::OS
};
pub const POWERSHELL_UTF8_PREFIX: &str = "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $OutputEncoding=[Console]::OutputEncoding } catch {}; ";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShellInterpreterPreference {
    #[default]
    Auto,
    Shell(ProcessShellId),
}

impl FromStr for ShellInterpreterPreference {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "auto" {
            Ok(Self::Auto)
        } else {
            value.parse().map(Self::Shell)
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessShellId {
    PosixSh,
    Bash,
    Zsh,
    Fish,
    Nushell,
    #[serde(rename = "powershell-7")]
    Powershell7,
    #[serde(rename = "windows-powershell-5.1")]
    WindowsPowershell51,
    Cmd,
    GitBash,
    #[serde(skip_deserializing, skip_serializing)]
    LegacyPowershell,
}

impl FromStr for ProcessShellId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(StrDeserializer::<serde::de::value::Error>::new(value))
            .map_err(|_| format!("Unknown shell interpreter \"{value}\"."))
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedShellProfile {
    pub id: ProcessShellId,
    pub executable_path: String,
    pub display_name: &'static str,
    pub model_guidance: &'static str,
}

#[derive(Default)]
pub struct HostShellPlanResolver;

impl ShellPlanResolver for HostShellPlanResolver {
    fn resolve(
        &self,
        command: ShellCommand,
        interpreter: &str,
    ) -> Result<ProcessExecutionPlan, String> {
        let shell = resolve_shell_profile(interpreter.parse()?).ok_or_else(|| {
            format!(
                "Configured shell interpreter \"{interpreter}\" is not available on {PLATFORM}."
            )
        })?;
        Ok(command.into_plan(shell.id.as_str().into(), shell.executable_path))
    }
}

pub fn parse_shell_exec_plan(
    arguments: &str,
    interpreter: &str,
) -> Result<ProcessExecutionPlan, String> {
    let args = if arguments.is_empty() {
        "{}"
    } else {
        arguments
    };
    HostShellPlanResolver.resolve(ShellCommand::parse(args)?, interpreter)
}

pub fn resolve_shell_profile(
    preference: ShellInterpreterPreference,
) -> Option<ResolvedShellProfile> {
    let (id, path) = resolve_native(preference)?;
    Some(profile(id, path.into_os_string().into_string().ok()?))
}

fn which(command: &str) -> Option<PathBuf> {
    env::var_os("PATH")
        .into_iter()
        .flat_map(|path| env::split_paths(&path).collect::<Vec<_>>())
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| {
            let mut path = dir.into_os_string();
            // Bun.which retains the spelling of PATH, including repeated separators.
            path.push(std::path::MAIN_SEPARATOR_STR);
            path.push(command);
            PathBuf::from(path)
        })
        .find(|path| executable(path))
}

fn executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    metadata.is_file()
}

#[cfg(not(windows))]
fn resolve_native(preference: ShellInterpreterPreference) -> Option<(ProcessShellId, PathBuf)> {
    use ProcessShellId::{Bash, Fish, Nushell, PosixSh, Zsh};
    use ShellInterpreterPreference::{Auto, Shell};

    let (id, command, fallback): (_, _, &[_]) = match preference {
        Auto | Shell(PosixSh) => return Some((PosixSh, "/bin/sh".into())),
        Shell(Bash) => (Bash, "bash", &["/bin/bash", "/usr/bin/bash"]),
        Shell(Zsh) => (Zsh, "zsh", &["/bin/zsh", "/usr/bin/zsh"]),
        Shell(Fish) => (Fish, "fish", &["/usr/bin/fish", "/bin/fish"]),
        Shell(Nushell) => (Nushell, "nu", &["/usr/bin/nu", "/usr/local/bin/nu"]),
        _ => return None,
    };
    let cargo_nu = env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .filter(|_| id == Nushell)
        .map(|home| PathBuf::from(home).join(".cargo/bin/nu"));
    which(command)
        .into_iter()
        .chain(fallback.iter().map(PathBuf::from))
        .chain(cargo_nu)
        .find(|path| path.exists())
        .map(|path| (id, path))
}

#[cfg(windows)]
fn resolve_native(preference: ShellInterpreterPreference) -> Option<(ProcessShellId, PathBuf)> {
    use ProcessShellId::{Cmd, GitBash, Nushell, Powershell7, WindowsPowershell51};
    use ShellInterpreterPreference::{Auto, Shell};

    let system_root = PathBuf::from(
        env::var_os("SystemRoot")
            .or_else(|| env::var_os("WINDIR"))
            .unwrap_or_else(|| r"C:\Windows".into()),
    );
    let program_files =
        PathBuf::from(env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into()));
    let resolve = |id| {
        let candidates = match id {
            Powershell7 => [
                Some(program_files.join(r"PowerShell\7\pwsh.exe")),
                which("pwsh.exe"),
                None,
            ],
            WindowsPowershell51 => [
                Some(system_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe")),
                which("powershell.exe"),
                None,
            ],
            Cmd => [
                Some(system_root.join(r"System32\cmd.exe")),
                env::var_os("COMSPEC")
                    .filter(|path| !path.is_empty())
                    .map(PathBuf::from),
                which("cmd.exe"),
            ],
            GitBash => [
                Some(program_files.join(r"Git\bin\bash.exe")),
                which("git.exe").and_then(|git| {
                    std::path::absolute(git.parent()?.join(r"..\bin\bash.exe")).ok()
                }),
                which("bash.exe"),
            ],
            Nushell => [
                which("nu.exe"),
                env::var_os("USERPROFILE")
                    .or_else(|| env::var_os("HOME"))
                    .filter(|home| !home.is_empty())
                    .map(|home| PathBuf::from(home).join(r".cargo\bin\nu.exe")),
                None,
            ],
            _ => return None,
        };
        candidates
            .into_iter()
            .flatten()
            .find(|path| path.exists() && (id != GitBash || is_git_for_windows_bash(path)))
            .map(|path| (id, path))
    };
    match preference {
        Auto => resolve(Powershell7).or_else(|| resolve(WindowsPowershell51)),
        Shell(id) => resolve(id),
    }
}

#[cfg(windows)]
fn is_git_for_windows_bash(path: &Path) -> bool {
    let Some(bin) = path.parent().filter(|dir| component_is(dir, "bin")) else {
        return false;
    };
    let Some(parent) = bin.parent() else {
        return false;
    };
    let root = if component_is(parent, "usr") {
        parent.parent()
    } else {
        Some(parent)
    };
    root.is_some_and(|root| root.join(r"cmd\git.exe").exists())
}

#[cfg(windows)]
fn component_is(path: &Path, name: &str) -> bool {
    path.file_name()
        .and_then(|part| part.to_str())
        .is_some_and(|part| part.eq_ignore_ascii_case(name))
}

pub fn build_shell_invocation(profile: &ResolvedShellProfile, command: &str) -> Vec<String> {
    use ProcessShellId::*;
    let flags: &[_] = match profile.id {
        Powershell7 | WindowsPowershell51 | LegacyPowershell => {
            &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"]
        }
        Bash | GitBash => &["--noprofile", "--norc", "-c"],
        Zsh => &["-f", "-c"],
        Fish => &["--no-config", "-c"],
        Nushell => &["-n", "-c"],
        Cmd => &["/D", "/S", "/C"],
        PosixSh => &["-c"],
    };
    let command = if profile.id == Cmd {
        format!("chcp 65001>nul & {command}")
    } else {
        command.into()
    };
    std::iter::once(profile.executable_path.clone())
        .chain(flags.iter().map(|flag| (*flag).into()))
        .chain(std::iter::once(command))
        .collect()
}

pub fn build_process_command(plan: &ProcessExecutionPlan) -> Result<Vec<String>, String> {
    use ProcessShellId::*;
    let id = if plan.shell == "powershell" {
        LegacyPowershell
    } else {
        plan.shell.parse()?
    };
    let shell = profile(id, plan.executable_path.clone());
    if matches!(id, Powershell7 | WindowsPowershell51) {
        Ok(build_shell_invocation(
            &shell,
            &format!("{POWERSHELL_UTF8_PREFIX}{}", plan.command),
        ))
    } else {
        Ok(build_shell_invocation(&shell, &plan.command))
    }
}

pub async fn probe_nushell_profile(shell: &ResolvedShellProfile, cwd: &Path) -> Result<(), String> {
    if shell.id != ProcessShellId::Nushell {
        return Ok(());
    }
    let argv = build_shell_invocation(shell, "print ''");
    let result = execute_process_argv(cwd, &argv, 5_000, ProcessOptions::default()).await?;
    if result.timed_out {
        return Err("startup probe timed out after 5000 ms".into());
    }
    if result.exit_code == Some(0) {
        return Ok(());
    }
    let stderr = crate::js_trim(&result.output.stderr);
    Err(if stderr.is_empty() {
        format!(
            "exit code {}",
            result
                .exit_code
                .map_or_else(|| "unknown".into(), |code| code.to_string())
        )
    } else {
        stderr.chars().take(240).collect()
    })
}

impl ProcessShellId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PosixSh => "posix-sh",
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Nushell => "nushell",
            Self::Powershell7 => "powershell-7",
            Self::WindowsPowershell51 => "windows-powershell-5.1",
            Self::Cmd => "cmd",
            Self::GitBash => "git-bash",
            Self::LegacyPowershell => "powershell",
        }
    }
}

fn profile(id: ProcessShellId, executable_path: String) -> ResolvedShellProfile {
    use ProcessShellId::*;
    let (display_name, model_guidance) = match id {
        Powershell7 => (
            "PowerShell 7",
            "Use PowerShell 7 syntax. Pipeline chain operators such as && and || are available.",
        ),
        WindowsPowershell51 => (
            "Windows PowerShell 5.1",
            "Use Windows PowerShell 5.1 syntax. Do not use && or ||; use PowerShell conditionals such as `cmd1; if ($?) { cmd2 }` for dependent commands.",
        ),
        Cmd => (
            "Command Prompt",
            "Use cmd.exe syntax. Use && and || for conditional command chaining, %NAME% for environment variables, and quote paths containing spaces.",
        ),
        GitBash => (
            "Git Bash",
            "Use Bash/POSIX command syntax. The shell runs without user profiles; quote paths containing spaces and account for Git for Windows path conversion.",
        ),
        Bash => (
            "Bash",
            "Use Bash syntax. The shell runs without user profiles; use $NAME for variables, && and || for conditional chaining, and quote paths containing spaces.",
        ),
        Zsh => (
            "Zsh",
            "Use Zsh/POSIX command syntax. The shell runs without user startup files; quote paths containing spaces and use && or || for dependent command chaining.",
        ),
        Fish => (
            "Fish",
            "Use Fish syntax. Variables use $NAME, command substitution uses parentheses, and the shell runs without user configuration.",
        ),
        Nushell => (
            "Nushell",
            "Use Nushell syntax. Pipelines pass structured values, variables use $name, conditions use Nushell expressions, and the shell runs without user configuration.",
        ),
        PosixSh => ("/bin/sh", "Use portable POSIX /bin/sh syntax."),
        LegacyPowershell => ("PowerShell 7 (legacy)", ""),
    };
    ResolvedShellProfile {
        id,
        executable_path,
        display_name,
        model_guidance,
    }
}
