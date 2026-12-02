use std::{ffi::OsStr, path::Path};

use serde_json::json;
use vesicle_harness::{Layout, SourceState, verify_inventory};
use vesicle_session::InspectError;

pub(super) fn verify(root: &OsStr, bundled: bool) -> Result<String, InspectError> {
    let layout = if bundled {
        Layout::Bundled
    } else {
        Layout::Managed
    };
    let inventory = verify_inventory(Path::new(root), layout)
        .map_err(|code| InspectError { code, line: None })?;
    let manifest = inventory.manifest();
    Ok(json!({
        "id": manifest.id,
        "version": manifest.version,
        "sourceCommit": manifest.source_commit,
        "sourceState": match manifest.source_state { SourceState::Clean => "clean", SourceState::Dirty => "dirty" },
        "adapterId": manifest.driver.adapter_id,
        "adapterVersion": manifest.driver.adapter_version,
        "adapterHash": manifest.driver.adapter_hash,
        "manifestSha256": inventory.manifest_sha256(),
        "assetCount": manifest.assets.len()
    }).to_string() + "\n")
}
