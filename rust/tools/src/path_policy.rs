pub(crate) mod directory;

use std::{
    fs::File,
    io::{self, ErrorKind},
};

pub(crate) use directory::{Directory, EntryInfo, FileAccess, Kind, real_directory};

use crate::{
    Result,
    roots::{MODEL_READABLE_ROOTS, MODEL_WRITABLE_ROOTS},
};

pub(crate) const SKILL_WRITE: &str = "skills/ is a read-only mount of activated Skill resources, not a project path; it cannot be written, moved, copied into, or deleted through file tools.";
pub(crate) const SKILL_READ: &str =
    "The skills/ mount is unavailable: no Skill catalog is active in this session.";
const INSTRUCTIONS: &str = "VESICLE.md and VESICLE.<engine>.md are host-managed Persistent Instruction files outside the model-visible file roots.";

pub(crate) struct ProjectPath {
    pub logical: String,
    pub info: Option<EntryInfo>,
    parent: Directory,
    missing_parents: Vec<String>,
}

impl ProjectPath {
    pub fn write(root: &Directory, requested: &str) -> Result<Self> {
        let logical = normalize(requested, &MODEL_WRITABLE_ROOTS, SKILL_WRITE)?;
        if !logical.contains('/') {
            return Err("Fixed writable roots cannot be created, moved, or deleted.".into());
        }
        Self::checked(root, logical, requested)
    }

    pub fn checked(root: &Directory, logical: String, requested: &str) -> Result<Self> {
        let mut parent = root.clone();
        let (parents, name) = logical.rsplit_once('/').unwrap_or(("", &logical));
        let mut parts = parents.split('/').filter(|part| !part.is_empty());
        let mut missing_parents = Vec::new();
        for part in parts.by_ref() {
            match parent.info(part)?.map(|info| info.kind) {
                Some(Kind::Directory) => parent = parent.child(part)?,
                Some(Kind::Symlink) => return Err(link_error(requested)),
                _ => {
                    missing_parents.push(part.to_owned());
                    break;
                }
            }
        }
        missing_parents.extend(parts.map(str::to_owned));
        let info = if missing_parents.is_empty() {
            parent.info(name)?
        } else {
            None
        };
        if info.as_ref().is_some_and(|info| info.kind == Kind::Symlink) {
            return Err(link_error(requested));
        }
        Ok(Self {
            logical,
            info,
            parent,
            missing_parents,
        })
    }

    pub fn name(&self) -> &str {
        self.logical.rsplit('/').next().expect("guarded path")
    }

    pub fn missing_parents(&self) -> impl Iterator<Item = &str> {
        let skip = self.logical.matches('/').count() - self.missing_parents.len();
        self.logical
            .match_indices('/')
            .skip(skip)
            .map(|(i, _)| &self.logical[..i])
    }

    pub fn parent(&self) -> Result<&Directory> {
        if !self.missing_parents.is_empty() {
            return Err(io::Error::from(ErrorKind::NotFound).into());
        }
        Ok(&self.parent)
    }

    pub fn ensure_parent(&self) -> Result<Directory> {
        let mut parent = self.parent.clone();
        for part in &self.missing_parents {
            match parent.create(part) {
                Ok(()) => parent.sync()?,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            if parent
                .info(part)?
                .is_some_and(|info| info.kind == Kind::Symlink)
            {
                return Err(link_error(&self.logical));
            }
            parent = parent.child(part)?;
        }
        Ok(parent)
    }

    pub fn open_file(&self) -> Result<File> {
        self.parent()?
            .open_file(self.name(), FileAccess::Read, &self.logical)
    }

    pub fn directory(&self) -> Result<Directory> {
        if self.metadata()?.kind != Kind::Directory {
            return Err("Path must be a directory.".into());
        }
        Ok(self.parent()?.child(self.name())?)
    }

    pub fn metadata(&self) -> Result<&EntryInfo> {
        self.info
            .as_ref()
            .ok_or_else(|| io::Error::from(ErrorKind::NotFound).into())
    }

    pub fn file(&self) -> Result<&EntryInfo> {
        let info = self.metadata()?;
        if info.kind != Kind::File {
            return Err("Path must be a file.".into());
        }
        Ok(info)
    }
}

pub(crate) fn link_error(path: &str) -> crate::Error {
    format!("Symbolic links are not allowed in model-visible paths: {path}").into()
}

pub(crate) enum ReadPath {
    Project(ProjectPath),
    Asset(String),
    Skill(String),
}

impl ReadPath {
    pub fn resolve(root: &Directory, requested: &str) -> Result<Self> {
        if crate::skill_mount::is_skill_path(requested) {
            if requested.contains('\0') {
                return Err("Path is required.".into());
            }
            let normalized = crate::skill_mount::normalize_skill_mount_path(requested);
            if normalized.split('/').any(invalid_native_component) {
                return Err(format!("Unsafe skill path: {requested}.").into());
            }
            return Ok(Self::Skill(normalized));
        }
        let slash = requested.replace('\\', "/");
        if in_mount(&slash, "assets") {
            if slash.contains('\0') {
                return Err("Asset path is required.".into());
            }
            if slash
                .split('/')
                .any(|part| matches!(part, "" | "." | "..") || invalid_native_component(part))
            {
                return Err(format!("Unsafe asset path: {requested}.").into());
            }
            return Ok(Self::Asset(slash));
        }
        let logical = normalize(requested, &MODEL_READABLE_ROOTS, SKILL_READ)?;
        if in_mount(&logical, "assets") {
            return Ok(Self::Asset(logical));
        }
        Ok(Self::Project(ProjectPath::checked(
            root, logical, requested,
        )?))
    }
}

pub(crate) fn in_mount(path: &str, root: &str) -> bool {
    path.split('/').next() == Some(root)
}

fn normalize(requested: &str, roots: &[&str], skill_error: &str) -> Result<String> {
    if requested.is_empty() || requested.contains('\0') {
        return Err("Path is required.".into());
    }
    let slash = requested.replace('\\', "/");
    if slash.starts_with('/')
        || (slash
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
            && slash.as_bytes().get(1) == Some(&b':'))
    {
        return Err("Only project-relative paths are allowed.".into());
    }
    if in_mount(&slash, "skills") {
        return Err(skill_error.into());
    }
    let mut parts = Vec::new();
    for part in slash.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!("Path escapes project root: {requested}").into());
                }
            }
            _ if invalid_native_component(part) => {
                return Err(format!("Unsafe project path: {requested}").into());
            }
            _ => parts.push(part),
        }
    }
    let first = parts.first().copied().unwrap_or_default();
    let logical = parts.join("/");
    if first.starts_with("..") {
        return Err(format!("Path escapes project root: {requested}").into());
    }
    if first == "skills" {
        return Err(skill_error.into());
    }
    if roots.contains(&first) {
        return Ok(logical);
    }
    if parts.len() == 1 && persistent_instruction(first) {
        return Err(INSTRUCTIONS.into());
    }
    Err(format!(
        "Path must be under one of: {}. Use list_directory with path \".\" to discover the logical roots.",
        roots.join(", ")
    ).into())
}

fn persistent_instruction(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".md") else {
        return false;
    };
    stem == "vesicle"
        || stem
            .strip_prefix("vesicle.")
            .is_some_and(|engine| !engine.is_empty() && !engine.contains('.'))
}

pub fn valid_native_component(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && !part.contains(['/', '\\', '\0'])
        && !invalid_native_component(part)
}

fn invalid_native_component(part: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    // Refuse Win32 aliases and alternate data streams before joining a component.
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    part.ends_with(['.', ' '])
        || part.contains([':', '<', '>', '"', '|', '?', '*'])
        || part.chars().any(char::is_control)
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|digit| {
                matches!(
                    digit,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}
