use std::{
    fmt, fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    loader::SKILL_FILE_NAME,
    parser::{MAX_NAME_LENGTH, is_valid_skill_name},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CreateSkillScope {
    User,
    Project,
}

impl CreateSkillScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

impl fmt::Display for CreateSkillScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CreateSkillOptions {
    pub scope: CreateSkillScope,
    pub force: bool,
}

#[derive(Clone, Debug)]
pub struct CreateSkillResult {
    pub name: String,
    pub scope: CreateSkillScope,
    pub root: PathBuf,
    pub backup_path: Option<PathBuf>,
}

/// Scaffold a standard Agent Skills directory (`SKILL.md`, `scripts/`,
/// `references/`, `assets/`) in `user` or `project` scope.
pub fn create_skill(
    name: &str,
    project_root: &Path,
    user_config_dir: &Path,
    options: CreateSkillOptions,
) -> Result<CreateSkillResult, String> {
    if !is_valid_skill_name(name) {
        return Err(format!(
            "Skill name \"{name}\" must be 1-{MAX_NAME_LENGTH} lowercase alphanumeric segments joined by single hyphens (no leading, trailing, or repeated hyphens)."
        ));
    }

    let parent_dir = match options.scope {
        CreateSkillScope::Project => project_root.join(".agents").join("skills"),
        CreateSkillScope::User => user_config_dir.join("skills"),
    };
    let root = parent_dir.join(name);

    let mut backup_path = None;
    if root.exists() || fs::symlink_metadata(&root).is_ok() {
        if !options.force {
            return Err(format!(
                "Skill \"{name}\" already exists in the {} scope. Use --force to back it up and replace it.",
                options.scope
            ));
        }
        let backup_dir = match options.scope {
            CreateSkillScope::Project => project_root.join(".vesicle").join("skill-backups"),
            CreateSkillScope::User => user_config_dir.join("skill-backups"),
        };
        fs::create_dir_all(&backup_dir).map_err(|error| error.to_string())?;
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let backup = backup_dir.join(format!("{name}.{millis}"));
        fs::rename(&root, &backup).map_err(|error| error.to_string())?;
        backup_path = Some(backup);
    }

    fs::create_dir_all(root.join("scripts")).map_err(|error| error.to_string())?;
    fs::create_dir_all(root.join("references")).map_err(|error| error.to_string())?;
    fs::create_dir_all(root.join("assets")).map_err(|error| error.to_string())?;
    fs::write(root.join(SKILL_FILE_NAME), scaffold_skill_markdown(name))
        .map_err(|error| error.to_string())?;

    Ok(CreateSkillResult {
        name: name.to_owned(),
        scope: options.scope,
        root,
        backup_path,
    })
}

fn scaffold_skill_markdown(name: &str) -> String {
    let title = name
        .split('-')
        .map(|segment| {
            let mut chars = segment.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "---\nname: {name}\ndescription: \"TODO: Describe what {title} does and when to use it.\"\n---\n\n# {title}\n\nTODO: Write the Skill instructions here.\n\n## When to use\n\nTODO: Describe the trigger conditions for this Skill.\n\n## Procedure\n\nTODO: Describe the step-by-step procedure.\n"
    )
}
