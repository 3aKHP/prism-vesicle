use std::{
    fs::File,
    io::{self, Read, Seek, Write},
};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vesicle_harness::AssetStack;

use crate::{
    PathArgs, Result, ToolExecutionResult,
    definitions::Tool,
    parse,
    path_policy::{
        Directory, EntryInfo, FileAccess, Kind, ProjectPath, ReadPath, SKILL_WRITE, link_error,
    },
    read::asset_error,
    roots::is_scratch_project_path,
};

/// Capture project-relative paths before a mutation. A path can name an
/// existing directory tree or a missing file/directory. An error aborts the
/// tool before it writes. Scratch paths are excluded.
pub trait PreMutationHook {
    fn before_mutate(&mut self, paths: &[String]) -> std::result::Result<(), String>;
}

#[derive(Deserialize)]
struct TextArgs {
    path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplaceArgs {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppendArgs {
    path: String,
    content: String,
    #[serde(default)]
    create_if_missing: bool,
}

#[derive(Deserialize)]
struct DirectoryArgs {
    path: String,
    recursive: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransferArgs {
    source_path: String,
    target_path: String,
    #[serde(default)]
    overwrite: bool,
}

pub(crate) fn execute(
    root: &Directory,
    assets: &AssetStack<'_>,
    tool: Tool,
    args: &str,
    hook: Option<&mut dyn PreMutationHook>,
) -> Result<ToolExecutionResult> {
    let mut mutation = Mutation { root, hook };
    match tool {
        Tool::CreateFile => mutation.write(parse(args)?, false),
        Tool::WriteFile => mutation.write(parse(args)?, true),
        Tool::ReplaceInFile => mutation.replace(parse(args)?),
        Tool::AppendFile => mutation.append(parse(args)?),
        Tool::DeleteFile => mutation.delete_file(parse(args)?),
        Tool::CopyFile => mutation.copy(assets, parse(args)?),
        Tool::MoveFile => mutation.move_file(parse(args)?),
        Tool::CreateDirectory => mutation.create_directory(parse(args)?),
        Tool::MoveDirectory => mutation.move_directory(parse(args)?),
        Tool::DeleteDirectory => mutation.delete_directory(parse(args)?),
        _ => unreachable!("read tools dispatch before mutation"),
    }
}

struct Mutation<'a, 'h> {
    root: &'a Directory,
    hook: Option<&'h mut dyn PreMutationHook>,
}

impl Mutation<'_, '_> {
    fn capture(
        &mut self,
        source: Option<&ProjectPath>,
        target: &ProjectPath,
        create_parents: bool,
    ) -> Result<()> {
        let Some(hook) = self.hook.as_deref_mut() else {
            return Ok(());
        };
        let mut paths = Vec::new();
        if let Some(source) = source {
            paths.push(source.logical.clone());
        }
        if !is_scratch_project_path(&target.logical) {
            if create_parents {
                paths.extend(target.missing_parents().map(str::to_owned));
            }
            if !paths.contains(&target.logical) {
                paths.push(target.logical.clone());
            }
        }
        paths.retain(|path| !is_scratch_project_path(path));
        if !paths.is_empty() {
            hook.before_mutate(&paths)?;
        }
        Ok(())
    }

    fn write(&mut self, args: TextArgs, overwrite: bool) -> Result<ToolExecutionResult> {
        let target = ProjectPath::write(self.root, &args.path)?;
        if !overwrite && target.info.is_some() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        if overwrite
            && target
                .info
                .as_ref()
                .is_some_and(|info| info.kind == Kind::Directory)
        {
            return Err(io::Error::from(io::ErrorKind::IsADirectory).into());
        }
        require_regular_target(&target)?;
        self.capture(None, &target, true)?;
        let bytes = args.content.as_bytes();
        let mut stage = Stage::new(target.ensure_parent()?)?;
        stage.file.write_all(bytes)?;
        stage.publish(&target, overwrite, target.info.as_ref())?;
        let (verb, operation) = if overwrite {
            ("Wrote", "write")
        } else {
            ("Created", "create")
        };
        Ok(ToolExecutionResult::success(
            format!("{verb} {}", target.logical),
            operation,
            true,
            text_event(&target.logical, bytes),
        ))
    }

    fn replace(&mut self, args: ReplaceArgs) -> Result<ToolExecutionResult> {
        let target = ProjectPath::write(self.root, &args.path)?;
        let mut bytes = Vec::new();
        target.open_file()?.read_to_end(&mut bytes)?;
        let original = String::from_utf8_lossy(&bytes);
        if args.old_text.is_empty() {
            return Err("oldText must not be empty.".into());
        }
        let mut match_lines = Vec::new();
        let mut line = 1;
        let mut scanned = 0;
        for (offset, _) in original.match_indices(&args.old_text) {
            line += original.as_bytes()[scanned..offset]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count();
            match_lines.push(line);
            scanned = offset;
        }
        let count = match_lines.len();
        if count == 0 {
            return Err("oldText was not found.".into());
        }
        if !args.replace_all && count != 1 {
            return Err(format!("oldText matched {count} times. Set replaceAll=true or provide a more specific oldText.").into());
        }
        self.capture(None, &target, false)?;
        let next = original.replace(&args.old_text, &args.new_text);
        let mut stage = Stage::new(target.parent()?.clone())?;
        stage.file.write_all(next.as_bytes())?;
        stage.publish(&target, true, target.info.as_ref())?;
        let mut event = text_event(&target.logical, next.as_bytes());
        event["occurrences"] = json!(count);
        event["matchLines"] = json!(match_lines);
        Ok(ToolExecutionResult::success(
            format!("Replaced {count} occurrence(s) in {}", target.logical),
            "replace",
            true,
            event,
        ))
    }

    fn append(&mut self, args: AppendArgs) -> Result<ToolExecutionResult> {
        let target = ProjectPath::write(self.root, &args.path)?;
        if !args.create_if_missing {
            target.file()?;
        }
        require_regular_target(&target)?;
        self.capture(None, &target, args.create_if_missing)?;
        let parent = if args.create_if_missing {
            target.ensure_parent()?
        } else {
            target.parent()?.clone()
        };
        let mut file = parent.open_file(
            target.name(),
            FileAccess::Append {
                create: args.create_if_missing,
            },
            &target.logical,
        )?;
        file.write_all(args.content.as_bytes())?;
        file.sync_all()?;
        parent.sync()?;
        // Hash a single observed prefix so concurrent appends cannot extend the read.
        let size = file.metadata()?.len();
        file.rewind()?;
        let mut digest = Sha256::new();
        let mut buffer = [0; 16 * 1024];
        let mut remaining = file.take(size);
        while remaining.limit() != 0 {
            let count = remaining.read(&mut buffer)?;
            if count == 0 {
                return Err("File was truncated while verifying the append.".into());
            }
            digest.update(&buffer[..count]);
        }
        Ok(ToolExecutionResult::success(
            format!(
                "Appended {} char(s) to {}",
                args.content.encode_utf16().count(),
                target.logical
            ),
            "append",
            true,
            json!({"path": target.logical, "bytes": size, "sha256": hex(&digest.finalize()), "deltaBytes": args.content.len()}),
        ))
    }

    fn delete_file(&mut self, args: PathArgs) -> Result<ToolExecutionResult> {
        let target = ProjectPath::write(self.root, &args.path)?;
        let bytes = target.file()?.bytes;
        self.capture(None, &target, false)?;
        let parent = target.parent()?;
        verify_kind(parent, &target, Kind::File)?;
        parent.remove(target.name(), false)?;
        Ok(ToolExecutionResult::success(
            format!("Deleted {}", target.logical),
            "delete",
            true,
            json!({"path": target.logical, "bytes": bytes}),
        ))
    }

    fn copy(&mut self, assets: &AssetStack<'_>, args: TransferArgs) -> Result<ToolExecutionResult> {
        let source = ReadPath::resolve(self.root, &args.source_path)?;
        let target = ProjectPath::write(self.root, &args.target_path)?;
        let (source_path, size, mode_source, mut reader): (_, _, _, Box<dyn Read>) = match &source {
            ReadPath::Project(source) => {
                let info = source.file()?;
                transfer_target(&target, args.overwrite)?;
                distinct(source, &target)?;
                (
                    &source.logical,
                    info.bytes,
                    Some(info),
                    Box::new(source.open_file()?),
                )
            }
            ReadPath::Asset(path) => {
                let asset = assets.read(path).map_err(|code| asset_error(path, code))?;
                transfer_target(&target, args.overwrite)?;
                (
                    path,
                    asset.content.len() as u64,
                    None,
                    Box::new(io::Cursor::new(asset.content)),
                )
            }
            ReadPath::Skill(_) => return Err(SKILL_WRITE.into()),
        };
        self.capture(None, &target, true)?;
        let mut stage = Stage::new(target.ensure_parent()?)?;
        let copied = io::copy(&mut reader, &mut stage.file)?;
        if copied != size {
            return Err("Source file changed during copy.".into());
        }
        stage.publish(&target, args.overwrite, mode_source)?;
        Ok(transferred(
            "Copied",
            "copy",
            source_path,
            &target.logical,
            Some(copied),
        ))
    }

    fn move_file(&mut self, args: TransferArgs) -> Result<ToolExecutionResult> {
        let source = ProjectPath::write(self.root, &args.source_path)?;
        let target = ProjectPath::write(self.root, &args.target_path)?;
        let bytes = source.file()?.bytes;
        transfer_target(&target, args.overwrite)?;
        distinct(&source, &target)?;
        self.capture(Some(&source), &target, true)?;
        let from = source.parent()?;
        let to = target.ensure_parent()?;
        verify_kind(from, &source, Kind::File)?;
        if args.overwrite {
            check_destination(&to, &target)?;
            from.rename(source.name(), &to, target.name(), true)?;
        } else {
            from.link(source.name(), &to, target.name())
                .map_err(|error| {
                    conflict(
                        error,
                        "Target file already exists. Set overwrite=true to replace it.",
                    )
                })?;
            if let Err(error) = from.remove(source.name(), false) {
                return Err(format!(
                    "Target was linked but the source could not be removed: {error}"
                )
                .into());
            }
        }
        Ok(transferred(
            "Moved",
            "move",
            &source.logical,
            &target.logical,
            Some(bytes),
        ))
    }

    fn create_directory(&mut self, args: DirectoryArgs) -> Result<ToolExecutionResult> {
        let target = ProjectPath::write(self.root, &args.path)?;
        require_missing(&target, "Directory already exists.")?;
        let recursive = args.recursive.unwrap_or(true);
        self.capture(None, &target, recursive)?;
        let parent = if recursive {
            target.ensure_parent()?
        } else {
            target.parent()?.clone()
        };
        parent.create(target.name())?;
        Ok(directory_event(
            "Created",
            "create_directory",
            &target.logical,
        ))
    }

    fn move_directory(&mut self, args: TransferArgs) -> Result<ToolExecutionResult> {
        let source = ProjectPath::write(self.root, &args.source_path)?;
        let target = ProjectPath::write(self.root, &args.target_path)?;
        let from = source.parent()?;
        verify_kind(from, &source, Kind::Directory)?;
        require_missing(&target, "Target path already exists.")?;
        let to = target.parent()?;
        self.capture(Some(&source), &target, false)?;
        verify_kind(from, &source, Kind::Directory)?;
        from.rename(source.name(), to, target.name(), false)
            .map_err(|error| conflict(error, "Target path already exists."))?;
        Ok(transferred(
            "Moved directory",
            "move_directory",
            &source.logical,
            &target.logical,
            None,
        ))
    }

    fn delete_directory(&mut self, args: PathArgs) -> Result<ToolExecutionResult> {
        let target = ProjectPath::write(self.root, &args.path)?;
        if !target.directory()?.names()?.is_empty() {
            return Err("Directory is not empty. Delete its contents first.".into());
        }
        self.capture(None, &target, false)?;
        let parent = target.parent()?;
        verify_kind(parent, &target, Kind::Directory)?;
        parent.remove(target.name(), true)?;
        Ok(directory_event(
            "Deleted",
            "delete_directory",
            &target.logical,
        ))
    }
}

pub struct Stage {
    parent: Directory,
    name: Option<String>,
    file: File,
}

impl Stage {
    fn new(parent: Directory) -> Result<Self> {
        Self::with_create_mode(parent, 0o600)
    }

    fn with_create_mode(parent: Directory, mode: u32) -> Result<Self> {
        let nonce = getrandom::u64().map_err(|_| "Could not generate a staging filename.")?;
        let name = format!(".vesicle-stage-{nonce:016x}");
        let file = parent.open_file(&name, FileAccess::Stage(mode), &name)?;
        Ok(Self {
            parent,
            name: Some(name),
            file,
        })
    }

    fn publish(
        self,
        target: &ProjectPath,
        overwrite: bool,
        mode_source: Option<&EntryInfo>,
    ) -> Result<()> {
        self.set_mode(mode_source.and_then(EntryInfo::mode))?;
        self.file.sync_all()?;
        let name = self.name.as_deref().expect("unpublished stage");
        if overwrite {
            check_destination(&self.parent, target)?;
            self.parent
                .rename(name, &self.parent, target.name(), true)?;
        } else {
            self.link_new(target.name())?;
            self.unlink_stage()?;
        }
        self.finish()
    }

    fn link_new(&self, target: &str) -> io::Result<()> {
        self.parent.link(
            self.name.as_deref().expect("unpublished stage"),
            &self.parent,
            target,
        )
    }

    fn unlink_stage(&self) -> Result<()> {
        self.parent
            .remove(self.name.as_deref().expect("unpublished stage"), false)
            .map_err(|error| {
                format!("Target was published but the staging file could not be removed: {error}")
                    .into()
            })
    }

    fn set_mode(&self, mode: Option<u32>) -> Result<()> {
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt;
            self.file
                .set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.name = None;
        self.parent.sync().map_err(|error| {
            format!("Target was published but the parent directory could not be synced: {error}")
                .into()
        })
    }
}

#[cfg(unix)]
pub(crate) fn publish_checkpoint_backup(parent: Directory, name: &str, bytes: &[u8]) -> Result<()> {
    let mut stage = Stage::new(parent)?;
    stage.file.write_all(bytes)?;
    stage.file.sync_all()?;
    match stage.link_new(name) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    stage.unlink_stage()?;
    stage.finish()
}

pub(crate) fn publish_new_regular(
    parent: Directory,
    name: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<()> {
    let mut stage = Stage::with_create_mode(parent, mode)?;
    stage.file.write_all(bytes)?;
    stage.file.sync_all()?;
    stage.link_new(name)?;
    stage.unlink_stage()?;
    stage.finish()
}

pub(crate) fn replace_regular(
    parent: Directory,
    name: &str,
    bytes: &[u8],
    mode: Option<u32>,
    expected: Option<&EntryInfo>,
) -> Result<()> {
    Stage::prepared(parent, bytes, mode)?.replace(name, mode, expected)
}

impl Stage {
    pub(crate) fn prepared(parent: Directory, bytes: &[u8], mode: Option<u32>) -> Result<Self> {
        // Legacy entries have no mode and use the normal file creation mask.
        let mut stage = Self::with_create_mode(parent, if mode.is_some() { 0o600 } else { 0o666 })?;
        stage.file.write_all(bytes)?;
        stage.set_mode(mode)?;
        stage.file.sync_all()?;
        Ok(stage)
    }

    /// Promote a staged host backup relative to its verified parent directory.
    pub fn promote(self, name: &str) -> std::result::Result<(), String> {
        self.replace(name, None, None).map_err(|err| err.0)
    }

    fn replace(self, name: &str, mode: Option<u32>, expected: Option<&EntryInfo>) -> Result<()> {
        #[cfg(not(windows))]
        let _ = mode;
        let current = self.parent.info(name)?;
        if let Some(expected) = expected
            && current.as_ref() != Some(expected)
        {
            return Err(format!("{name} changed while preparing its replacement.").into());
        }
        if current.is_some_and(|info| info.kind != Kind::File) {
            return Err("Checkpoint target exists and is not a regular file.".into());
        }
        #[cfg(windows)]
        self.parent.make_file_writable(name)?;
        self.parent.rename(
            self.name.as_deref().expect("unpublished stage"),
            &self.parent,
            name,
            true,
        )?;
        #[cfg(windows)]
        if let Some(mode) = mode {
            crate::path_policy::directory::set_file_readonly(&self.file, mode & 0o200 == 0)?;
            self.file.sync_all()?;
        }
        self.finish()
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(name) = &self.name {
            let _ = self.parent.remove(name, false);
        }
    }
}

fn conflict(error: io::Error, message: &str) -> crate::Error {
    if error.kind() == io::ErrorKind::AlreadyExists {
        message.into()
    } else {
        error.into()
    }
}

fn verify_kind(parent: &Directory, target: &ProjectPath, kind: Kind) -> Result<()> {
    match parent.info(target.name())?.map(|info| info.kind) {
        Some(found) if found == kind => Ok(()),
        Some(Kind::Symlink) => Err(link_error(&target.logical)),
        Some(_) => Err(format!("Path must be a {}.", kind.label()).into()),
        None => Err(io::Error::from(io::ErrorKind::NotFound).into()),
    }
}

fn check_destination(parent: &Directory, target: &ProjectPath) -> Result<()> {
    match parent.info(target.name())?.map(|info| info.kind) {
        Some(Kind::Symlink) => Err(link_error(&target.logical)),
        Some(Kind::Directory) => Err(io::Error::from(io::ErrorKind::IsADirectory).into()),
        Some(Kind::Other) => Err("Target path exists and is not a file.".into()),
        _ => Ok(()),
    }
}

fn require_missing(target: &ProjectPath, message: &str) -> Result<()> {
    if target.info.is_some() {
        return Err(message.into());
    }
    Ok(())
}

fn require_regular_target(target: &ProjectPath) -> Result<()> {
    if target
        .info
        .as_ref()
        .is_some_and(|info| info.kind != Kind::File)
    {
        return Err("Path must be a file.".into());
    }
    Ok(())
}

fn transfer_target(target: &ProjectPath, overwrite: bool) -> Result<()> {
    if let Some(info) = &target.info {
        if info.kind != Kind::File {
            return Err("Target path exists and is not a file.".into());
        }
        if !overwrite {
            return Err("Target file already exists. Set overwrite=true to replace it.".into());
        }
    }
    Ok(())
}

fn distinct(source: &ProjectPath, target: &ProjectPath) -> Result<()> {
    if source.logical == target.logical
        || (target.info.is_some()
            && source
                .parent()?
                .same_entry(source.name(), target.parent()?, target.name())?)
    {
        return Err("Source and target must be different paths.".into());
    }
    Ok(())
}

fn transferred(
    verb: &str,
    operation: &str,
    source: &str,
    target: &str,
    bytes: Option<u64>,
) -> ToolExecutionResult {
    let mut event = json!({"sourcePath": source, "targetPath": target});
    if let Some(bytes) = bytes {
        event["bytes"] = json!(bytes);
    }
    ToolExecutionResult::success(
        format!("{verb} {source} to {target}"),
        operation,
        true,
        event,
    )
}

fn directory_event(verb: &str, operation: &str, path: &str) -> ToolExecutionResult {
    ToolExecutionResult::success(
        format!("{verb} directory {path}"),
        operation,
        true,
        json!({"path": path}),
    )
}

fn text_event(path: &str, bytes: &[u8]) -> Value {
    json!({"path": path, "bytes": bytes.len(), "sha256": hex(&Sha256::digest(bytes))})
}

fn hex(hash: &[u8]) -> String {
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}
