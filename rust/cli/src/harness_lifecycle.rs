use std::{
    env,
    ffi::OsStr,
    fmt::Write,
    path::{Path, PathBuf},
};

use vesicle_config::user_directory;
use vesicle_harness::{
    AssetStack, Layout, activate_pack, bundled_root, install_pack, load_selection, rollback_pack,
    verify_pack,
};
use vesicle_session::InspectError;

pub(super) fn verify(source: &OsStr) -> Result<String, InspectError> {
    let pack = verify_pack(Path::new(source), Layout::Managed).map_err(error)?;
    let manifest = pack.inventory().manifest();
    Ok(format!(
        "Verified Harness {}@{}: {} assets; compatible=true\n",
        manifest.id,
        manifest.version,
        manifest.assets.len()
    ))
}

pub(super) fn install(source: &OsStr) -> Result<String, InspectError> {
    let directory = user_directory().map_err(error)?;
    let path = Path::new(source);
    let (installed, count) = install_pack(path, Path::new(&directory)).map_err(error)?;
    Ok(format!(
        "Installed Harness {}@{} ({count} assets).\n",
        installed.pack_id, installed.pack_version
    ))
}

pub(super) fn activate(reference: &OsStr) -> Result<String, InspectError> {
    let (id, version) = reference
        .to_str()
        .and_then(|value| value.split_once('@'))
        .ok_or_else(|| error("harness.invalid_pack_reference"))?;
    let directory = user_directory().map_err(error)?;
    let identity = activate_pack(&project()?, Path::new(&directory), id, version).map_err(error)?;
    Ok(format!(
        "Activated managed Harness {}@{} for this project.\n",
        identity.pack_id, identity.pack_version
    ))
}

pub(super) fn rollback() -> Result<String, InspectError> {
    let previous = rollback_pack(&project()?).map_err(error)?;
    Ok(format!(
        "Rolled back {}@{}; bundled V10 baseline is active.\n",
        previous.pack_id, previous.pack_version
    ))
}

pub(super) fn status() -> Result<String, InspectError> {
    let directory = user_directory().map_err(error)?;
    let configuration = Path::new(&directory);
    let bundle = bundled_root().map_err(error)?;
    let project = project()?;
    let selected = load_selection(&project, configuration, &bundle).map_err(error)?;
    let assets = AssetStack::new(&selected, &project, configuration, &bundle);
    let selection = if selected.managed {
        "managed"
    } else {
        "bundled"
    };
    let mut report = "Prism Vesicle Assets\n".to_owned();
    for layer in assets.layers().map_err(error)? {
        let label = layer.source.label();
        let name = label[..1].to_uppercase() + &label[1..];
        let count = layer
            .files
            .map_or_else(|| "missing".to_owned(), |n| format!("{n} files"));
        let _ = writeln!(report, "{name}: {count} ({})", layer.directory.display());
    }
    let _ = write!(
        report,
        "Active baseline: {selection} {}@{}\nHarness manifest SHA-256: {}\n",
        selected.identity.pack_id,
        selected.identity.pack_version,
        selected.identity.manifest_sha256
    );
    Ok(report)
}

pub(super) fn status_json() -> Result<String, InspectError> {
    let directory = user_directory().map_err(error)?;
    let configuration = Path::new(&directory);
    let bundle = bundled_root().map_err(error)?;
    let project = project()?;
    let selected = load_selection(&project, configuration, &bundle).map_err(error)?;
    let assets = AssetStack::new(&selected, &project, configuration, &bundle);
    let selection = if selected.managed {
        "managed"
    } else {
        "bundled"
    };
    let layers: Vec<serde_json::Value> = assets
        .layers()
        .map_err(error)?
        .into_iter()
        .map(|layer| {
            serde_json::json!({
                "source": layer.source.label(),
                "directory": layer.directory.display().to_string(),
                "present": layer.files.is_some(),
                "fileCount": layer.files.unwrap_or(0),
            })
        })
        .collect();
    let payload = serde_json::json!({
        "bundledRoot": bundle.display().to_string(),
        "layers": layers,
        "activeBaseline": {
            "selection": selection,
            "packId": selected.identity.pack_id,
            "packVersion": selected.identity.pack_version,
            "manifestSha256": selected.identity.manifest_sha256,
        }
    });
    serde_json::to_string_pretty(&payload)
        .map(|json| format!("{json}\n"))
        .map_err(|_| error("harness.output_failed"))
}

pub(super) fn materialize(path: &OsStr, global: bool) -> Result<String, InspectError> {
    let logical = path.to_str().ok_or_else(|| error("harness.invalid_path"))?;
    let directory = user_directory().map_err(error)?;
    let configuration = Path::new(&directory);
    let bundle = bundled_root().map_err(error)?;
    let project = project()?;
    let selected = load_selection(&project, configuration, &bundle).map_err(error)?;
    let stack = AssetStack::new(&selected, &project, configuration, &bundle);
    let target = stack.materialize(logical, global).map_err(error)?;
    let scope = if global { "user" } else { "project" };
    Ok(format!(
        "Initialized {scope} asset override: {}\n",
        target.display()
    ))
}

fn project() -> Result<PathBuf, InspectError> {
    env::current_dir().map_err(|_| error("harness.project_unavailable"))
}

fn error(code: &'static str) -> InspectError {
    InspectError { code, line: None }
}
