use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use crate::{
    FILE_LIMIT, Selection, checked_metadata, collect_files, publish_directory, read_regular,
    require_directory,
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
            host: bundle.join("host-assets"),
        }
    }

    pub fn read(&self, logical: &str) -> Result<Asset<'_>, &'static str> {
        let suffix = normalize(logical, false)?;
        for (root, source) in [
            (self.project, AssetSource::Project),
            (self.configuration, AssetSource::User),
        ] {
            if let Some(path) = layer_file(&root.join("assets"), &suffix)? {
                return Ok(Asset {
                    content: Cow::Owned(read_regular(&path, FILE_LIMIT)?),
                    source,
                });
            }
        }
        let pack = self.selection.pack.inventory();
        let logical = format!("assets/{suffix}");
        if let Some(bytes) = pack.asset(&logical) {
            return Ok(Asset {
                content: Cow::Borrowed(bytes),
                source: self.baseline_source(),
            });
        }
        if (HOST_ASSETS.contains(&suffix.as_str())
            || pack.manifest().external_host_assets.contains(&logical))
            && let Some(path) = layer_file(&self.host, &suffix)?
        {
            return Ok(Asset {
                content: Cow::Owned(read_regular(&path, FILE_LIMIT)?),
                source: AssetSource::Host,
            });
        }
        Err("harness.asset_missing")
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
        let files = self.files_below(&prefix)?;
        if files.is_empty() {
            return Err("harness.asset_missing");
        }
        ensure_path(root, parent)?;
        let stage = tempfile::Builder::new()
            .prefix(".asset-stage-")
            .tempdir_in(parent)
            .map_err(|_| "harness.stage_failed")?;
        for name in files {
            let filename = name.strip_prefix(&prefix).ok_or("harness.invalid_path")?;
            let asset = self.read(&name)?;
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
        let manifest = self.selection.pack.inventory().manifest();
        let names: BTreeSet<_> = HOST_ASSETS
            .into_iter()
            .map(|name| format!("assets/{name}"))
            .chain(manifest.external_host_assets.iter().cloned())
            .collect();
        let mut files = Vec::new();
        for name in names {
            let suffix = normalize(&name, false)?;
            if layer_file(&self.host, &suffix)?.is_some() {
                files.push(name);
            }
        }
        Ok(files)
    }

    fn files_below(&self, prefix: &str) -> Result<Vec<String>, &'static str> {
        let inventory = self.selection.pack.inventory();
        let mut candidates: BTreeSet<_> = inventory.manifest().assets.keys().cloned().collect();
        candidates.extend(self.host_files()?);
        for root in [self.configuration, self.project] {
            let directory = root.join("assets");
            if path_present(&directory)? {
                candidates.extend(collect_files(root, directory)?.into_keys());
            }
        }
        let mut files = Vec::new();
        for name in candidates
            .into_iter()
            .filter(|name| name.starts_with(prefix))
        {
            match self.read(&name) {
                Ok(_) => files.push(name),
                Err(
                    "harness.asset_missing"
                    | "harness.asset_is_directory"
                    | "harness.asset_shadowed",
                ) => {}
                Err(code) => return Err(code),
            }
        }
        Ok(files)
    }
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

pub(super) fn layer_file(root: &Path, relative: &str) -> Result<Option<PathBuf>, &'static str> {
    if !path_present(root)? {
        return Ok(None);
    }
    if !checked_metadata(root)?.is_dir() {
        return Err("harness.asset_shadowed");
    }
    let mut path = root.to_owned();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        if !path_present(&path)? {
            return Ok(None);
        }
        let metadata = checked_metadata(&path)?;
        if parts.peek().is_some() && !metadata.is_dir() {
            return Err("harness.asset_shadowed");
        }
    }
    let metadata = checked_metadata(&path)?;
    if metadata.is_dir() {
        return Err("harness.asset_is_directory");
    }
    if !metadata.is_file() {
        return Err("harness.regular_file_required");
    }
    Ok(Some(path))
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
