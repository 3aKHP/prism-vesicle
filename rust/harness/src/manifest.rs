use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    marker::PhantomData,
    ops::Deref,
};

use serde::{Deserialize, Deserializer, de};

type Check = Result<(), &'static str>;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    schema: Schema,
    pub id: String,
    pub version: String,
    pub source_repository: String,
    pub source_commit: String,
    pub source_state: SourceState,
    harness_config_hash: String,
    compiler_hash: String,
    pub required_capabilities: Vec<String>,
    pub external_host_assets: Vec<String>,
    pub driver: Driver,
    pub rule_modules: Vec<RuleModule>,
    pub profile_bindings: UniqueMap<String>,
    pub agent_profile_bindings: UniqueMap<String>,
    pub prompt_bindings: UniqueMap<Vec<String>>,
    pub agent_prompt_bindings: UniqueMap<Vec<String>>,
    pub quality_bindings: UniqueMap<UniqueMap<QualityMode>>,
    pub agent_quality_bindings: UniqueMap<UniqueMap<QualityMode>>,
    pub assets: UniqueMap<String>,
}

#[derive(Deserialize)]
enum Schema {
    #[serde(rename = "prism-harness-pack/v1")]
    V1,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SourceState {
    Clean,
    Dirty,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Driver {
    pub contract: String,
    pub contract_hash: String,
    pub contract_source_hash: String,
    pub adapter: String,
    pub adapter_hash: String,
    pub adapter_source_hash: String,
    pub adapter_id: String,
    pub adapter_version: String,
    pub target_host: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleModule {
    pub id: String,
    pub manifest: String,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QualityMode {
    Off,
    Observe,
    Rewrite,
    Strict,
    Analyze,
}

/// A manifest is an identity document. Duplicate JSON keys must never
/// silently replace an earlier asset hash or binding.
pub struct UniqueMap<V>(BTreeMap<String, V>);

impl<V> Deref for UniqueMap<V> {
    type Target = BTreeMap<String, V>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for UniqueMap<V> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct MapVisitor<V>(PhantomData<V>);
        impl<'de, V: Deserialize<'de>> de::Visitor<'de> for MapVisitor<V> {
            type Value = UniqueMap<V>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an object with unique keys")
            }
            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut input: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = BTreeMap::new();
                while let Some((key, value)) = input.next_entry()? {
                    if values.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate manifest key"));
                    }
                }
                Ok(UniqueMap(values))
            }
        }
        input.deserialize_map(MapVisitor(PhantomData))
    }
}

pub(super) fn parse(source: &[u8]) -> Result<Manifest, &'static str> {
    check_json_shapes(source)?;
    let manifest: Manifest =
        serde_json::from_slice(source).map_err(|_| "harness.invalid_manifest")?;
    let Schema::V1 = manifest.schema;
    let driver = &manifest.driver;
    if !identifier(&manifest.id)
        || !version(&manifest.version)
        || !version(&driver.adapter_version)
        || [
            &manifest.harness_config_hash,
            &manifest.compiler_hash,
            &driver.contract_hash,
            &driver.contract_source_hash,
            &driver.adapter_hash,
            &driver.adapter_source_hash,
        ]
        .into_iter()
        .any(|value| !hash(value))
        || [
            &manifest.source_repository,
            &manifest.source_commit,
            &driver.adapter_id,
            &driver.target_host,
        ]
        .into_iter()
        .any(String::is_empty)
        || !unique_nonempty(manifest.required_capabilities.iter().map(String::as_str))
        || !unique_nonempty(
            manifest
                .rule_modules
                .iter()
                .map(|module| module.id.as_str()),
        )
    {
        return Err("harness.invalid_manifest");
    }
    check_references(&manifest)?;
    Ok(manifest)
}

fn check_json_shapes(source: &[u8]) -> Check {
    use serde_json::value::RawValue;

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Shapes<'a> {
        #[serde(borrow)]
        schema: &'a RawValue,
        #[serde(borrow)]
        source_state: &'a RawValue,
        #[serde(borrow)]
        driver: &'a RawValue,
        #[serde(borrow)]
        rule_modules: Vec<&'a RawValue>,
        #[serde(borrow)]
        quality_bindings: UniqueMap<UniqueMap<&'a RawValue>>,
        #[serde(borrow)]
        agent_quality_bindings: UniqueMap<UniqueMap<&'a RawValue>>,
    }

    if !source.trim_ascii_start().starts_with(b"{") {
        return Err("harness.invalid_manifest");
    }
    let shape: Shapes<'_> =
        serde_json::from_slice(source).map_err(|_| "harness.invalid_manifest")?;
    if !shape.schema.get().starts_with('"')
        || !shape.source_state.get().starts_with('"')
        || !shape.driver.get().starts_with('{')
        || !shape
            .rule_modules
            .iter()
            .all(|entry| entry.get().starts_with('{'))
    {
        return Err("harness.invalid_manifest");
    }
    for owners in [&shape.quality_bindings, &shape.agent_quality_bindings] {
        if owners
            .values()
            .any(|bindings| bindings.values().any(|mode| !mode.get().starts_with('"')))
        {
            return Err("harness.invalid_manifest");
        }
    }
    // Deserialize the original bytes afterwards so duplicate keys are
    // rejected by both struct fields and the unique maps.
    Ok(())
}

fn check_references(manifest: &Manifest) -> Check {
    let assets = &manifest.assets;
    if assets.is_empty()
        || assets
            .iter()
            .any(|(path, value)| !logical_path(path) || !hash(value))
    {
        return Err("harness.invalid_asset_inventory");
    }
    let external: BTreeSet<&str> = manifest
        .external_host_assets
        .iter()
        .map(String::as_str)
        .collect();
    if external.len() != manifest.external_host_assets.len()
        || external
            .iter()
            .any(|&path| !logical_path(path) || assets.contains_key(path))
    {
        return Err("harness.invalid_external_assets");
    }
    let driver = &manifest.driver;
    if assets.get(&driver.contract) != Some(&driver.contract_hash)
        || assets.get(&driver.adapter) != Some(&driver.adapter_hash)
    {
        return Err("harness.invalid_driver_reference");
    }
    let rule_ids: BTreeSet<&str> = manifest
        .rule_modules
        .iter()
        .map(|module| module.id.as_str())
        .collect();
    if manifest
        .rule_modules
        .iter()
        .any(|module| !assets.contains_key(&module.manifest))
    {
        return Err("harness.invalid_rule_reference");
    }
    for (profiles, prompts, quality) in [
        (
            &manifest.profile_bindings,
            &manifest.prompt_bindings,
            &manifest.quality_bindings,
        ),
        (
            &manifest.agent_profile_bindings,
            &manifest.agent_prompt_bindings,
            &manifest.agent_quality_bindings,
        ),
    ] {
        if !profiles.keys().eq(prompts.keys())
            || !profiles.keys().eq(quality.keys())
            || profiles.values().any(|path| !assets.contains_key(path))
            || prompts.values().any(|paths| {
                !unique_nonempty(paths.iter().map(String::as_str))
                    || paths
                        .iter()
                        .any(|path| !assets.contains_key(path) && !external.contains(path.as_str()))
            })
        {
            return Err("harness.invalid_manifest_binding");
        }
        if quality.values().any(|bindings| {
            bindings
                .keys()
                .any(|module| !rule_ids.contains(module.as_str()))
        }) {
            return Err("harness.invalid_quality_binding");
        }
    }
    Ok(())
}

fn unique_nonempty<'a>(values: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    values
        .into_iter()
        .all(|value| !value.is_empty() && seen.insert(value))
}

fn logical_path(path: &str) -> bool {
    path.starts_with("assets/")
        && !path.contains(['\\', '\0'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub(super) fn identifier(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

pub(super) fn version(value: &str) -> bool {
    let (main, suffix) = value
        .split_once(['-', '+'])
        .map_or((value, None), |(main, suffix)| (main, Some(suffix)));
    let mut parts = main.split('.');
    let numbers_valid = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    });
    numbers_valid
        && parts.next().is_none()
        && suffix.is_none_or(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
        })
}

pub(super) fn hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
