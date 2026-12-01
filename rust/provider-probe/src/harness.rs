use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const ROOT_MANIFEST: &[u8] = include_bytes!("../../../harness-manifest.json");
const PROFILE: &str = "assets/engines/etl.profile.yaml";
const SOURCES: &[(&str, &[u8])] = &[
    (
        PROFILE,
        include_bytes!("../../../assets/engines/etl.profile.yaml"),
    ),
    (
        "assets/prompts/host/authoring.md",
        include_bytes!("../../../assets/prompts/host/authoring.md"),
    ),
    (
        "assets/prompts/engines/etl.md",
        include_bytes!("../../../assets/prompts/engines/etl.md"),
    ),
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema: String,
    id: String,
    version: String,
    source_state: String,
    profile_bindings: BTreeMap<String, String>,
    prompt_bindings: BTreeMap<String, Vec<String>>,
    assets: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    id: String,
    system_prompt: Vec<String>,
    default_tools: Vec<String>,
    stop_gates: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Identity {
    id: String,
    version: String,
    manifest_sha256: String,
    engine: String,
}

pub(super) struct Harness {
    pub identity: Identity,
    pub system_prompt: String,
    pub write_file: bool,
    pub stop_gates: Vec<String>,
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn asset<'a>(
    manifest: &Manifest,
    sources: &[(&str, &'a [u8])],
    path: &str,
) -> Result<&'a str, &'static str> {
    let (_, bytes) = sources
        .iter()
        .find(|(name, _)| *name == path)
        .ok_or("harness.asset_unavailable")?;
    if manifest.assets.get(path) != Some(&digest(bytes)) {
        return Err("harness.asset_hash_mismatch");
    }
    std::str::from_utf8(bytes).map_err(|_| "harness.asset_not_utf8")
}

fn load(manifest_bytes: &[u8], sources: &[(&str, &[u8])]) -> Result<Harness, &'static str> {
    let manifest: Manifest =
        serde_json::from_slice(manifest_bytes).map_err(|_| "harness.invalid_manifest")?;
    if manifest.schema != "prism-harness-pack/v1"
        || manifest.id != "prism-engine-v10"
        || manifest.source_state != "clean"
        || manifest.profile_bindings.get("etl").map(String::as_str) != Some(PROFILE)
    {
        return Err("harness.unsupported_manifest");
    }
    let profile_src = asset(&manifest, sources, PROFILE)?;
    let profile: Profile =
        serde_saphyr::from_str(profile_src).map_err(|_| "harness.invalid_profile")?;
    if profile.id != "etl"
        || manifest.prompt_bindings.get(&profile.id) != Some(&profile.system_prompt)
        || profile.system_prompt.is_empty()
    {
        return Err("harness.invalid_profile_binding");
    }
    let system_prompt = profile
        .system_prompt
        .iter()
        .map(|path| asset(&manifest, sources, path).map(str::trim))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n\n");
    Ok(Harness {
        identity: Identity {
            id: manifest.id,
            version: manifest.version,
            manifest_sha256: digest(manifest_bytes),
            engine: profile.id,
        },
        system_prompt,
        write_file: profile
            .default_tools
            .iter()
            .any(|name| name == "write_file"),
        stop_gates: profile.stop_gates,
    })
}

pub(super) fn bundled() -> Result<Harness, &'static str> {
    load(ROOT_MANIFEST, SOURCES)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn altered_prompt_cannot_be_loaded_against_bundled_manifest() {
        let mut sources = SOURCES.to_vec();
        sources[1].1 = b"modified";
        assert!(matches!(
            load(ROOT_MANIFEST, &sources),
            Err("harness.asset_hash_mismatch")
        ));
    }
}
