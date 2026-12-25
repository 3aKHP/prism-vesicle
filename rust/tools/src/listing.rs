use chrono::SecondsFormat;
use icu_collator::Collator;
use serde::Deserialize;
use serde_json::{Value, json};
use vesicle_harness::AssetStack;

use crate::{
    Result, ToolExecutionResult,
    path_policy::{Directory, EntryInfo, Kind, ReadPath},
    read::{asset_error, asset_stat, modified_at, require_skill_mount},
    roots::MODEL_READABLE_ROOTS,
    skill_mount::{SkillMount, SkillMountKind},
};

#[derive(Deserialize)]
pub(crate) struct ListArgs {
    path: String,
    #[serde(default)]
    recursive: bool,
    detail: Option<String>,
}

pub(crate) fn list(
    root: &Directory,
    assets: &AssetStack<'_>,
    skill_mount: Option<&dyn SkillMount>,
    args: ListArgs,
) -> Result<ToolExecutionResult> {
    let detail = args.detail.as_deref().unwrap_or("full");
    if !matches!(detail, "full" | "names") {
        return Err("list_directory.detail must be full or names.".into());
    }
    let names = detail == "names";
    if matches!(args.path.as_str(), "." | "./" | ".\\") {
        let mut roots: Vec<&str> = MODEL_READABLE_ROOTS.to_vec();
        if skill_mount.is_some() {
            roots.push("skills");
        }
        let count = roots.len();
        let entries = roots
            .into_iter()
            .map(|root| {
                if names {
                    json!(root)
                } else if root == "assets" || root == "skills" {
                    json!({"path": root, "type": "directory", "readOnly": true})
                } else {
                    json!({"path": root, "type": "directory"})
                }
            })
            .collect();
        return Ok(list_result(
            ".",
            detail,
            "ok",
            entries,
            &Observation {
                directory_count: count,
                ..Observation::default()
            },
        ));
    }
    let target = ReadPath::resolve(root, &args.path)?;
    if let ReadPath::Skill(path) = &target {
        let mount = require_skill_mount(skill_mount)?;
        let Some(info) = mount.stat(path)? else {
            return Ok(list_result(
                path,
                detail,
                "not_found",
                vec![],
                &Observation::default(),
            ));
        };
        if info.kind != SkillMountKind::Directory {
            return Ok(list_result(
                path,
                detail,
                "not_directory",
                vec![],
                &Observation::default(),
            ));
        }
        let Some(listing) = mount.list_directory(path, args.recursive, names)? else {
            return Ok(list_result(
                path,
                detail,
                "not_found",
                vec![],
                &Observation::default(),
            ));
        };
        let entries = listing
            .entries
            .into_iter()
            .map(|entry| {
                if names {
                    return json!(entry.path);
                }
                let mut value = json!({
                    "path": entry.path,
                    "type": entry.kind.label(),
                    "modifiedAt": entry.modified_at.to_rfc3339_opts(SecondsFormat::Millis, true),
                });
                if let Some(size) = entry.size {
                    value["size"] = json!(size);
                }
                value
            })
            .collect();
        return Ok(list_result(
            path,
            detail,
            "ok",
            entries,
            &Observation {
                entries: Vec::new(),
                file_count: listing.file_count,
                directory_count: listing.directory_count,
                other_count: 0,
                truncated: listing.truncated,
            },
        ));
    }
    let asset_info;
    let (path, info) = match &target {
        ReadPath::Project(target) => (&target.logical, target.info.as_ref()),
        ReadPath::Asset(path) => {
            asset_info = asset_stat(assets, path)?;
            (path, asset_info.as_ref())
        }
        ReadPath::Skill(_) => unreachable!("handled above"),
    };
    let status = match info.map(|info| info.kind) {
        None => "not_found",
        Some(Kind::Directory) => "ok",
        _ => "not_directory",
    };
    if status != "ok" {
        return Ok(list_result(
            path,
            detail,
            status,
            vec![],
            &Observation::default(),
        ));
    }
    let directory = WalkDirectory::open(&target, assets)?;
    let mut observation = directory.observe(
        path,
        Bounds {
            recursive: args.recursive,
            files_only: names,
            entries: 500,
            directories: 2_000,
            depth: 8,
            project_state: false,
        },
    )?;
    observation.sort_paths();
    let entries = observation
        .entries
        .iter()
        .map(|entry| {
            if names {
                return json!(entry.path);
            }
            let mut value = json!({
                "path": entry.path, "type": entry.info.kind.label(), "modifiedAt": modified_at(&entry.info),
            });
            if entry.info.kind == Kind::File {
                value["size"] = json!(entry.info.bytes);
            }
            value
        })
        .collect();
    Ok(list_result(path, detail, status, entries, &observation))
}

fn list_result(
    path: &str,
    detail: &str,
    status: &str,
    entries: Vec<Value>,
    observed: &Observation,
) -> ToolExecutionResult {
    let count = entries.len();
    ToolExecutionResult::success(
        json!({
            "path": path, "status": status, "detail": detail, "entries": entries,
            "fileCount": observed.file_count, "directoryCount": observed.directory_count,
            "otherCount": observed.other_count,
            "empty": status == "ok" && observed.file_count + observed.directory_count + observed.other_count == 0,
            "truncated": observed.truncated,
        }).to_string(),
        "list_directory", false,
        json!({"path": path, "entryCount": count, "truncated": observed.truncated}),
    )
}

pub struct ProjectRootObservation {
    pub files: usize,
    pub non_files: usize,
    pub truncated: bool,
}

/// Observe one canonical root with the same bounded, sorted traversal used by
/// the file tools. A failed lookup inside a visible root makes it incomplete.
pub fn observe_project_state_root(
    project: &Directory,
    assets: &AssetStack<'_>,
    root: &str,
) -> std::result::Result<Option<ProjectRootObservation>, String> {
    let is_asset = root == "assets";
    let directory = if is_asset {
        let Some(info) = assets.stat(root).map_err(str::to_owned)? else {
            return Ok(None);
        };
        if !info.is_dir() {
            return Err("Asset root is not a directory.".into());
        }
        WalkDirectory::Assets(assets)
    } else {
        if !MODEL_READABLE_ROOTS.contains(&root) {
            return Err("Unknown project-state root.".into());
        }
        let Some(info) = project.info(root).map_err(|err| err.to_string())? else {
            return Ok(None);
        };
        if info.kind != Kind::Directory {
            return Err("Project root is not a directory.".into());
        }
        WalkDirectory::Project(project.child(root).map_err(|err| err.to_string())?)
    };
    let observed = directory
        .observe(
            root,
            Bounds {
                recursive: true,
                files_only: is_asset,
                entries: if is_asset { 1001 } else { 1024 },
                directories: 64,
                depth: 4,
                project_state: true,
            },
        )
        .map_err(|err| err.0)?;
    Ok(Some(ProjectRootObservation {
        files: observed.file_count,
        non_files: observed.directory_count + observed.other_count,
        truncated: observed.truncated,
    }))
}

pub(crate) enum WalkDirectory<'a> {
    Project(Directory),
    Assets(&'a AssetStack<'a>),
}

pub(crate) struct Bounds {
    pub recursive: bool,
    pub files_only: bool,
    pub entries: usize,
    pub directories: usize,
    pub depth: usize,
    pub project_state: bool,
}

pub(crate) struct Entry {
    pub path: String,
    info: EntryInfo,
}

#[derive(Default)]
pub(crate) struct Observation {
    pub entries: Vec<Entry>,
    file_count: usize,
    directory_count: usize,
    other_count: usize,
    pub truncated: bool,
}

impl Observation {
    pub fn sort_paths(&mut self) {
        let collator = Collator::try_new(Default::default(), Default::default())
            .expect("compiled collation data");
        self.entries
            .sort_by(|left, right| collator.compare(&left.path, &right.path));
    }
}

impl<'a> WalkDirectory<'a> {
    pub fn open(target: &ReadPath, assets: &'a AssetStack<'a>) -> Result<Self> {
        Ok(match target {
            ReadPath::Project(target) => Self::Project(target.directory()?),
            ReadPath::Asset(_) => Self::Assets(assets),
            ReadPath::Skill(_) => unreachable!("skills mount handled before WalkDirectory"),
        })
    }

    pub fn observe(&self, path: &str, bounds: Bounds) -> Result<Observation> {
        let mut observed = Observation::default();
        let mut visited = 0;
        self.visit(path, 0, &bounds, &mut visited, &mut observed)?;
        Ok(observed)
    }

    fn visit(
        &self,
        path: &str,
        depth: usize,
        bounds: &Bounds,
        visited: &mut usize,
        observed: &mut Observation,
    ) -> Result<bool> {
        *visited += 1;
        let partial = bounds.project_state;
        let tolerate_directory_error = partial && depth > 0;
        let mut children = match self {
            Self::Project(directory) => {
                let names = match directory.names() {
                    Ok(names) => names,
                    Err(_) if tolerate_directory_error => {
                        observed.truncated = true;
                        return Ok(false);
                    }
                    Err(error) => return Err(error.into()),
                };
                let mut children = Vec::new();
                for name in names {
                    if partial && matches!(name.as_str(), ".gitkeep" | ".vesicle") {
                        continue;
                    }
                    match directory.info(&name) {
                        Ok(Some(info)) => children.push((name, info)),
                        Ok(None) | Err(_) if partial => observed.truncated = true,
                        Ok(None) => {}
                        Err(error) => return Err(error.into()),
                    }
                }
                children
            }
            Self::Assets(stack) => match stack.directory_children(path) {
                Ok(children) => children
                    .into_iter()
                    .map(|(name, info)| (name, EntryInfo::from_asset(info)))
                    .collect(),
                Err(_) if tolerate_directory_error => {
                    observed.truncated = true;
                    return Ok(false);
                }
                Err(code) => return Err(asset_error(path, code)),
            },
        };
        let collator = Collator::try_new(Default::default(), Default::default())
            .expect("compiled collation data");
        children.sort_by(|(left, _), (right, _)| collator.compare(left, right));
        for (name, info) in children {
            let kind = info.kind;
            let included = !bounds.files_only || kind == Kind::File;
            if included && observed.entries.len() == bounds.entries {
                observed.truncated = true;
                return Ok(true);
            }
            match kind {
                Kind::File => observed.file_count += 1,
                Kind::Directory => observed.directory_count += 1,
                _ => observed.other_count += 1,
            }
            let path = format!("{path}/{name}");
            if included {
                observed.entries.push(Entry {
                    path: path.clone(),
                    info,
                });
            }
            if bounds.recursive && kind == Kind::Directory {
                if depth == bounds.depth || *visited == bounds.directories {
                    observed.truncated = true;
                    continue;
                }
                let child = match self {
                    Self::Project(directory) => match directory.child(&name) {
                        Ok(child) => Self::Project(child),
                        Err(_) if partial => {
                            observed.truncated = true;
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    },
                    Self::Assets(stack) => Self::Assets(stack),
                };
                if child.visit(&path, depth + 1, bounds, visited, observed)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}
