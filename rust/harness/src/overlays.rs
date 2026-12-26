mod paths;

pub use paths::AssetMetadata;
use paths::{Kind, LayerEntry, lookup};

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::{
    DEPTH_LIMIT, ENTRY_LIMIT, FILE_LIMIT, INVENTORY_LIMIT, Selection, collect_files,
    publish_directory, require_directory,
};

const HOST_ASSETS: [&str; 14] = [
    "agents/explore.agent.yaml",
    "agents/general.agent.yaml",
    "agents/plan.agent.yaml",
    "agents/research.agent.yaml",
    "agents/reviewer.agent.yaml",
    "prompts/agents/base.md",
    "prompts/agents/explore.md",
    "prompts/agents/general.md",
    "prompts/agents/plan.md",
    "prompts/agents/research.md",
    "prompts/agents/reviewer.md",
    "prompts/shared/vesicle-base.md",
    "prompts/shared/side-question.md",
    "prompts/shared/init-project.md",
];

#[derive(Clone, Copy)]
pub enum AssetSource {
    Project,
    User,
    Bundled,
    Managed,
    Host,
}

impl AssetSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Bundled => "bundled",
            Self::Managed => "managed",
            Self::Host => "host",
        }
    }
}

pub struct Asset<'a> {
    pub content: Cow<'a, [u8]>,
    pub source: AssetSource,
}

pub struct LayerStatus {
    pub source: AssetSource,
    pub directory: PathBuf,
    pub files: Option<usize>,
}

pub struct AssetStack<'a> {
    selection: &'a Selection,
    project: &'a Path,
    configuration: &'a Path,
    host: PathBuf,
}

impl<'a> AssetStack<'a> {
    pub fn new(
        selection: &'a Selection,
        project: &'a Path,
        configuration: &'a Path,
        bundle: &Path,
    ) -> Self {
        Self {
            selection,
            project,
            configuration,
            host: std::env::var_os("VESICLE_HOST_ASSETS_DIR")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| bundle.join("host-assets")),
        }
    }

    pub fn read(&self, logical: &str) -> Result<Asset<'_>, &'static str> {
        self.read_bounded(logical, FILE_LIMIT)
    }

    pub fn read_bounded(&self, logical: &str, limit: usize) -> Result<Asset<'_>, &'static str> {
        let limit = limit.min(FILE_LIMIT);
        let suffix = normalize(logical, false)?;
        for (root, source) in [
            (self.project, AssetSource::Project),
            (self.configuration, AssetSource::User),
        ] {
            if let Some(entry) = lookup(&root.join("assets"), &suffix)? {
                return Ok(Asset {
                    content: Cow::Owned(entry.read(limit)?),
                    source,
                });
            }
        }
        let pack = self.selection.pack.inventory();
        let logical = format!("assets/{suffix}");
        if let Some(bytes) = pack.asset(&logical) {
            if bytes.len() > limit {
                return Err("harness.inventory_limit");
            }
            return Ok(Asset {
                content: Cow::Borrowed(bytes),
                source: self.baseline_source(),
            });
        }
        if inventory_kind(&pack.manifest().assets, &logical)? == Some(Kind::Directory) {
            return Err("harness.asset_is_directory");
        }
        if (HOST_ASSETS.contains(&suffix.as_str())
            || pack.manifest().external_host_assets.contains(&logical))
            && let Some(entry) = lookup(&self.host, &suffix)?
        {
            return Ok(Asset {
                content: Cow::Owned(entry.read(limit)?),
                source: AssetSource::Host,
            });
        }
        Err("harness.asset_missing")
    }

    /// Observe the highest visible entry, including empty override directories.
    pub fn stat(&self, logical: &str) -> Result<Option<AssetMetadata>, &'static str> {
        let relative = normalize(logical, true)?;
        let host = self.host_inventory();
        for (root, inventory, verified) in self.observation_layers(&host) {
            match observation_entry(&root, inventory, &relative, verified) {
                Ok(Some(entry)) => return Ok(Some(entry.info)),
                Ok(None) => {}
                Err("harness.asset_shadowed") => return Ok(None),
                Err(code) => return Err(code),
            }
        }
        Ok(None)
    }

    /// Immediate children in overlay precedence, with no physical paths exposed.
    pub fn directory_children(
        &self,
        logical: &str,
    ) -> Result<BTreeMap<String, AssetMetadata>, &'static str> {
        let relative = normalize(logical, true)?;
        let host = self.host_inventory();
        let mut children = BTreeMap::new();
        for (root, inventory, verified) in self.observation_layers(&host) {
            let entry = match observation_entry(&root, inventory, &relative, verified) {
                Ok(Some(entry)) if entry.info.is_dir() => entry,
                Ok(Some(_)) | Err("harness.asset_shadowed") => break,
                Ok(None) => continue,
                Err(code) => return Err(code),
            };
            let directory = entry.directory()?;
            let names = match inventory {
                Some(inventory) => inventory.children(&logical_name(&relative)),
                None => directory.names()?,
            };
            for name in names {
                if let std::collections::btree_map::Entry::Vacant(child) = children.entry(name) {
                    if let Some(info) = directory.info(child.key())? {
                        child.insert(info);
                    } else if verified {
                        return Err("harness.asset_changed");
                    }
                }
            }
        }
        Ok(children)
    }

    fn host_inventory(&self) -> BTreeMap<String, ()> {
        HOST_ASSETS
            .into_iter()
            .map(|name| format!("assets/{name}"))
            .chain(
                self.selection
                    .pack
                    .inventory()
                    .manifest()
                    .external_host_assets
                    .iter()
                    .cloned(),
            )
            .map(|name| (name, ()))
            .collect()
    }

    fn observation_layers<'b>(
        &'b self,
        host: &'b BTreeMap<String, ()>,
    ) -> [(PathBuf, Option<&'b dyn AssetInventory>, bool); 4] {
        [
            (self.project.join("assets"), None, false),
            (self.configuration.join("assets"), None, false),
            (
                self.selection.baseline_directory.join("assets"),
                Some(&*self.selection.pack.inventory().manifest().assets),
                true,
            ),
            (self.host.clone(), Some(host), false),
        ]
    }

    pub fn layers(&self) -> Result<Vec<LayerStatus>, &'static str> {
        let mut layers = Vec::new();
        for (root, source) in [
            (self.project, AssetSource::Project),
            (self.configuration, AssetSource::User),
        ] {
            let directory = root.join("assets");
            let files = if path_present(&directory)? {
                Some(collect_files(root, directory.clone())?.len())
            } else {
                None
            };
            layers.push(LayerStatus {
                source,
                directory,
                files,
            });
        }
        layers.push(LayerStatus {
            source: self.baseline_source(),
            directory: self.selection.baseline_directory.join("assets"),
            files: Some(self.selection.pack.inventory().manifest().assets.len()),
        });
        let files = if path_present(&self.host)? {
            Some(self.host_files()?.len())
        } else {
            None
        };
        layers.push(LayerStatus {
            source: AssetSource::Host,
            directory: self.host.clone(),
            files,
        });
        Ok(layers)
    }

    pub fn materialize(&self, logical: &str, global: bool) -> Result<PathBuf, &'static str> {
        let relative = normalize(logical, true)?;
        let root = if global {
            self.configuration
        } else {
            self.project
        };
        let target = if relative.is_empty() {
            root.join("assets")
        } else {
            root.join("assets").join(&relative)
        };
        if path_present(&target)? {
            return Err("harness.override_exists");
        }
        let file = if relative.is_empty() {
            None
        } else {
            match self.read(logical) {
                Ok(asset) => Some(asset),
                Err("harness.asset_missing" | "harness.asset_is_directory") => None,
                Err(code) => return Err(code),
            }
        };
        let parent = target.parent().ok_or("harness.invalid_override")?;
        if let Some(asset) = file {
            ensure_path(root, parent)?;
            let mut staged = tempfile::Builder::new()
                .prefix(".asset-stage-")
                .tempfile_in(parent)
                .map_err(|_| "harness.stage_failed")?;
            staged
                .write_all(&asset.content)
                .and_then(|_| staged.as_file().sync_all())
                .map_err(|_| "harness.stage_failed")?;
            staged
                .persist_noclobber(&target)
                .map_err(|_| "harness.materialize_failed")?;
            return Ok(target);
        }
        let prefix = if relative.is_empty() {
            "assets/".to_owned()
        } else {
            format!("assets/{relative}/")
        };
        let logical_directory = prefix.trim_end_matches('/');
        let files = self.effective_files(logical_directory)?;
        ensure_path(root, parent)?;
        let stage = tempfile::Builder::new()
            .prefix(".asset-stage-")
            .tempdir_in(parent)
            .map_err(|_| "harness.stage_failed")?;
        let mut remaining = INVENTORY_LIMIT;
        for name in files {
            let filename = name.strip_prefix(&prefix).ok_or("harness.invalid_path")?;
            let asset = self.read(&name)?;
            remaining = remaining
                .checked_sub(asset.content.len())
                .ok_or("harness.inventory_limit")?;
            let target = stage.path().join(filename);
            fs::create_dir_all(target.parent().ok_or("harness.invalid_path")?)
                .map_err(|_| "harness.stage_failed")?;
            fs::write(target, asset.content).map_err(|_| "harness.stage_failed")?;
        }
        publish_directory(
            stage.path(),
            &target,
            "harness.override_exists",
            "harness.materialize_failed",
        )?;
        Ok(target)
    }

    fn baseline_source(&self) -> AssetSource {
        if self.selection.managed {
            AssetSource::Managed
        } else {
            AssetSource::Bundled
        }
    }

    fn host_files(&self) -> Result<Vec<String>, &'static str> {
        let mut files = Vec::new();
        for name in self.host_inventory().into_keys() {
            let suffix = normalize(&name, false)?;
            if let Some(entry) = lookup(&self.host, &suffix)? {
                if !entry.info.is_file() {
                    return Err("harness.asset_is_directory");
                }
                files.push(name);
            }
        }
        Ok(files)
    }

    pub fn effective_files(&self, directory: &str) -> Result<Vec<String>, &'static str> {
        let relative = normalize(directory, true)?;
        let logical = logical_name(&relative);
        if !self.stat(&logical)?.is_some_and(|info| info.is_dir()) {
            return Err("harness.asset_missing");
        }
        let mut pending = vec![(logical, 0)];
        let mut files = Vec::new();
        let mut entries = 0;
        while let Some((logical, depth)) = pending.pop() {
            if depth > DEPTH_LIMIT {
                return Err("harness.inventory_limit");
            }
            let children = self.directory_children(&logical)?;
            entries += children.len();
            if entries > ENTRY_LIMIT {
                return Err("harness.inventory_limit");
            }
            for (name, info) in children {
                let path = format!("{logical}/{name}");
                if info.is_file() {
                    files.push(path);
                } else {
                    pending.push((path, depth + 1));
                }
            }
        }
        Ok(files)
    }
}

fn inventory_kind<V>(
    inventory: &BTreeMap<String, V>,
    logical: &str,
) -> Result<Option<Kind>, &'static str> {
    if inventory.contains_key(logical) {
        return Ok(Some(Kind::File));
    }
    for (i, _) in logical.match_indices('/').skip(1) {
        if inventory.contains_key(&logical[..i]) {
            return Err("harness.asset_shadowed");
        }
    }
    let prefix = format!("{logical}/");
    Ok(inventory
        .range(prefix.clone()..)
        .next()
        .filter(|(path, _)| path.starts_with(&prefix))
        .map(|_| Kind::Directory))
}

trait AssetInventory {
    fn kind(&self, logical: &str) -> Result<Option<Kind>, &'static str>;
    fn children(&self, logical: &str) -> Vec<String>;
}

impl<V> AssetInventory for BTreeMap<String, V> {
    fn kind(&self, logical: &str) -> Result<Option<Kind>, &'static str> {
        inventory_kind(self, logical)
    }

    fn children(&self, logical: &str) -> Vec<String> {
        let prefix = format!("{logical}/");
        self.range(prefix.clone()..)
            .map_while(|(path, _)| path.strip_prefix(&prefix))
            .map(|suffix| {
                suffix
                    .split('/')
                    .next()
                    .expect("inventory child")
                    .to_owned()
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

fn logical_name(relative: &str) -> String {
    if relative.is_empty() {
        "assets".to_owned()
    } else {
        format!("assets/{relative}")
    }
}

fn observation_entry(
    root: &Path,
    inventory: Option<&dyn AssetInventory>,
    relative: &str,
    verified: bool,
) -> Result<Option<LayerEntry>, &'static str> {
    let Some(inventory) = inventory else {
        return lookup(root, relative);
    };
    let Some(expected) = inventory.kind(&logical_name(relative))? else {
        return Ok(None);
    };
    let entry = lookup(root, relative)?;
    if verified && entry.as_ref().is_none_or(|entry| entry.kind() != expected) {
        return Err("harness.asset_changed");
    }
    Ok(entry)
}

pub(super) fn normalize(value: &str, allow_root: bool) -> Result<String, &'static str> {
    let value = value.replace('\\', "/");
    if allow_root && value == "assets" {
        return Ok(String::new());
    }
    let suffix = value
        .strip_prefix("assets/")
        .ok_or("harness.invalid_path")?;
    if suffix.contains('\0')
        || suffix
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || (cfg!(windows) && part.contains(':')))
    {
        return Err("harness.invalid_path");
    }
    Ok(suffix.to_owned())
}

pub(super) fn read_layer_file(
    root: &Path,
    relative: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>, &'static str> {
    lookup(root, relative)?
        .map(|entry| entry.read(limit))
        .transpose()
}

fn path_present(path: &Path) -> Result<bool, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("harness.path_unavailable"),
    }
}

fn ensure_path(root: &Path, parent: &Path) -> Result<(), &'static str> {
    fs::create_dir_all(root).map_err(|_| "harness.create_directory_failed")?;
    let mut path = root.to_owned();
    for part in parent
        .strip_prefix(root)
        .map_err(|_| "harness.invalid_override")?
        .components()
    {
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => require_directory(&path)?,
            Err(_) => return Err("harness.create_directory_failed"),
        }
    }
    Ok(())
}
