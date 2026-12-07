use std::{collections::VecDeque, io::Read, path::Path};

use icu_collator::Collator;
use serde::Serialize;
use vesicle_tools::{
    guarded_fs::{Directory, Kind},
    roots::PROJECT_CONTENT_ROOTS,
};

use crate::{
    ENGINES, INSTRUCTION_COMBINED_BUDGET_BYTES as LIMIT, InstructionEngine, InstructionRoots,
    InstructionScope, InstructionTarget, TargetLoadResult, load_instruction_target, open_root,
    store::{backup_directory, lock_project_instructions},
    trim,
};

const BACKUP: &str = "VESICLE.md.previous";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeneratedInstructions {
    pub path: String,
    pub overwritten: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub backup_replaced_prior: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub masked_by_engine_overrides: Vec<InstructionEngine>,
}

/// The caller supplies the draft provider. Its input is the bounded project
/// digest followed by any notes, as in the host /init provider request.
pub fn generate_project_instructions(
    project: &Path,
    force: bool,
    notes: Option<&str>,
    draft: impl FnOnce(&str) -> Result<String, String>,
) -> Result<GeneratedInstructions, String> {
    let name = InstructionEngine::All.logical_name();
    let dir = open_root(project).map_err(|err| err.to_string())?;
    let existing = || dir.info(&name).map_err(|err| err.to_string());
    let refuse = |entry: Option<_>| {
        if !force && entry.is_some() {
            return Err(
                "VESICLE.md already exists. Use /init --force to regenerate it; the current file will be backed up to .vesicle/init-backups/VESICLE.md.previous.",
            );
        }
        if entry.is_some_and(|entry: vesicle_tools::guarded_fs::EntryInfo| entry.kind != Kind::File)
        {
            return Err(
                "VESICLE.md exists but is not a regular file. /init --force refuses linked or non-file targets.",
            );
        }
        Ok(())
    };
    let mut input = {
        let (_, _lock) = lock_project_instructions(&dir)?;
        refuse(existing()?)?;
        scan_directory(&dir)
    };
    if let Some(notes) = notes.map(trim).filter(|notes| !notes.is_empty()) {
        input.push_str("\n\nAdditional notes from the user:\n");
        input.push_str(notes);
    }
    let draft = draft(&input)?;
    let content = format_init_content(&draft);
    if content.is_empty() {
        return Err("The provider returned an empty response; VESICLE.md was not written.".into());
    }
    let content = format!("{content}\n");
    if content.len() > LIMIT {
        return Err(format!(
            "The generated VESICLE.md is {} bytes, exceeding the {LIMIT}-byte Persistent Instruction budget, so Persistent Instructions would not load it. The model was too verbose — re-run /init, or narrow the project scan or notes.",
            content.len()
        ));
    }
    let (state, _lock) = lock_project_instructions(&dir)?;
    let mut backup_path = None;
    let mut backup_replaced_prior = false;
    if force && existing()?.is_some() {
        refuse(existing()?)?;
        let (bytes, info) = dir.read_stable_regular(&name)?;
        let backup =
            backup_directory(&state, "init-backups", 0o755).map_err(|err| err.to_string())?;
        if let Some(prior) = backup.info(BACKUP).map_err(|err| err.to_string())? {
            if prior.kind != Kind::File {
                return Err("The /init backup target is linked or is not a regular file.".into());
            }
            backup_replaced_prior = true;
        }
        let staged = backup.stage_regular(&bytes, 0o644)?;
        dir.replace_regular_if_unchanged(&name, content.as_bytes(), 0o644, &info)?;
        staged.promote(BACKUP)?;
        backup_path = Some(".vesicle/init-backups/VESICLE.md.previous");
    } else if let Err(error) = dir.create_regular(&name, content.as_bytes()) {
        if existing()?.is_some() {
            return Err("VESICLE.md was created while /init was generating its draft. Nothing was overwritten; review the current file, or use /init --force to replace it with a backup.".into());
        }
        return Err(error);
    }
    let roots = InstructionRoots {
        project,
        user: project,
    };
    let masked_by_engine_overrides = ENGINES
        .into_iter()
        .filter(|&engine| {
            !matches!(
                load_instruction_target(
                    roots,
                    InstructionTarget {
                        scope: InstructionScope::Project,
                        engine
                    }
                ),
                TargetLoadResult::Absent
            )
        })
        .collect();
    Ok(GeneratedInstructions {
        path: name,
        overwritten: backup_path.is_some(),
        backup_path,
        backup_replaced_prior,
        masked_by_engine_overrides,
    })
}

pub fn format_init_content(content: &str) -> &str {
    let content = trim(content);
    if let Some((opening, rest)) = content.split_once('\n')
        && let Some(language) = opening.strip_prefix("```")
        && language.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        if trim(rest) == "```" {
            return "";
        }
        if let Some((body, closing)) = rest.rsplit_once('\n')
            && trim(closing) == "```"
        {
            return trim(body);
        }
    }
    content
}

pub fn scan_project(project: &Path) -> String {
    let Ok(directory) = open_root(project) else {
        return String::new();
    };
    scan_directory(&directory)
}

fn scan_directory(directory: &Directory) -> String {
    let mut lines = Vec::new();
    let mut units = 0;
    let mut push = |line: String| {
        let next = units + line.encode_utf16().count() + 1;
        if next > 8 * 1024 {
            return false;
        }
        lines.push(line);
        units = next;
        true
    };
    if directory
        .info(&InstructionEngine::All.logical_name())
        .is_ok_and(|info| info.is_some())
    {
        push("Note: a VESICLE.md already exists at the project root and will be replaced (the host backs up the previous version).".into());
    }
    let collator =
        Collator::try_new(Default::default(), Default::default()).expect("bundled collation data");
    for root in PROJECT_CONTENT_ROOTS {
        let Ok(dir) = directory.child(root) else {
            continue;
        };
        if !push(format!("{root}/")) {
            break;
        }
        let mut pending = VecDeque::from([(dir, root.to_string(), 0)]);
        let mut files = 0;
        let mut skipped = 0;
        'walk: while let Some((dir, prefix, depth)) = pending.pop_front() {
            let Ok(mut names) = dir.names() else { continue };
            names.sort_by(|left, right| collator.compare(left, right));
            for name in names {
                if matches!(name.as_str(), ".gitkeep" | ".vesicle") {
                    continue;
                }
                let Ok(Some(info)) = dir.info(&name) else {
                    continue;
                };
                let path = format!("{prefix}/{name}");
                if info.kind == Kind::Directory && depth < 4 {
                    if let Ok(child) = dir.child(&name) {
                        pending.push_back((child, path, depth + 1));
                    }
                } else if info.kind == Kind::File {
                    if files >= 60 {
                        skipped += 1;
                        continue;
                    }
                    files += 1;
                    let mut line = format!("  - {path} ({})", format_bytes(info.bytes()));
                    if let Some(head) =
                        read_head(&dir, &name, info.bytes()).filter(|head| !head.is_empty())
                    {
                        line.push_str(&format!(" — \"{head}\""));
                    }
                    if !push(line) {
                        break 'walk;
                    }
                }
            }
        }
        if skipped > 0 {
            push(format!(
                "  …{skipped} more file{} not shown",
                if skipped == 1 { "" } else { "s" }
            ));
        }
        push(String::new());
    }
    trim(&lines.join("\n")).into()
}

fn read_head(dir: &Directory, name: &str, bytes: u64) -> Option<String> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    if bytes > 6 * 1024 || !matches!(ext.as_str(), "md" | "yaml" | "yml" | "txt" | "json") {
        return None;
    }
    let mut bytes = Vec::new();
    dir.read_regular(name)
        .ok()?
        .take(6 * 1024 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 6 * 1024 {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let collapsed = text
        .split(|character: char| trim(character.encode_utf8(&mut [0; 4])).is_empty())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Some(String::from_utf16_lossy(
        &collapsed.encode_utf16().take(240).collect::<Vec<_>>(),
    ))
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::generate_project_instructions;
    use std::fs;

    #[test]
    fn a_file_created_by_the_draft_callback_is_preserved() {
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join("VESICLE.md");
        let result =
            generate_project_instructions(project.path(), false, Some("write briefly"), |input| {
                assert!(input.ends_with("Additional notes from the user:\nwrite briefly"));
                fs::write(&path, "Created during generation.").unwrap();
                Ok("Draft response".into())
            });
        assert!(result.unwrap_err().contains("created while /init"));
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "Created during generation."
        );
        assert!(!project.path().join(".vesicle/init-backups").exists());
    }
}
