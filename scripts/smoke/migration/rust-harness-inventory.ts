import assert from "node:assert/strict";
import { cp, mkdir, mkdtemp, readFile, rename, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { sha256 } from "../../check/migration/check";
import { executeProbe } from "./rust-probe-command";
import { treeManifest } from "./harness";

const source = resolve(".");
const windows = process.platform === "win32";
const binary = resolve("target/debug", windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev");
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-harness-inventory-"));

async function verify(path: string, options: { bundled?: boolean; error?: string } = {}) {
  const run = await executeProbe(binary, ["assets", "verify-inventory", path, ...(options.bundled ? ["--bundled"] : [])]);
  assert.equal(run.timedOut, false);
  assert.equal(run.exit, options.error ? 1 : 0, run.stderr);
  if (options.error) {
    assert.equal(run.stdout, "");
    assert.equal(JSON.parse(run.stderr).error, options.error);
    return;
  }
  assert.equal(run.stderr, "");
  return JSON.parse(run.stdout);
}

try {
  const packed = join(sandbox, "pack");
  await mkdir(packed);
  const assets = join(source, "assets");
  const original = await treeManifest(assets);
  const manifestBytes = await readFile(join(source, "harness-manifest.json"));
  const manifest = JSON.parse(manifestBytes.toString());
  await cp(assets, join(packed, "assets"), { recursive: true });
  const manifestPath = join(packed, "manifest.json");
  await writeFile(manifestPath, manifestBytes);
  assert.equal(Object.keys(manifest.assets).length, Object.keys(original).filter(path => !path.endsWith("/")).length);
  const expected = {
    id: manifest.id, version: manifest.version, sourceCommit: manifest.sourceCommit,
    sourceState: manifest.sourceState, adapterId: manifest.driver.adapterId,
    adapterVersion: manifest.driver.adapterVersion, adapterHash: manifest.driver.adapterHash,
    manifestSha256: sha256(manifestBytes), assetCount: Object.keys(manifest.assets).length,
  };
  assert.deepEqual(await verify(source, { bundled: true }), expected);
  const packBefore = await treeManifest(packed);
  assert.deepEqual(await verify(packed), expected);
  assert.deepEqual(await treeManifest(packed), packBefore);

  const asset = join(packed, manifest.profileBindings.etl);
  const bytes = await readFile(asset);
  await writeFile(asset, Buffer.concat([bytes, Buffer.from("\n# changed\n")]));
  await verify(packed, { error: "harness.asset_hash_mismatch" });
  await rm(asset);
  await verify(packed, { error: "harness.missing_assets" });
  await writeFile(asset, bytes);
  const extra = join(packed, "surprise.txt");
  await writeFile(extra, "unlisted");
  await verify(packed, { error: "harness.unlisted_assets" });
  await rm(extra);

  const binding = structuredClone(manifest);
  binding.promptBindings.etl.push("assets/unowned.md");
  await writeFile(manifestPath, JSON.stringify(binding));
  await verify(packed, { error: "harness.invalid_manifest_binding" });
  const quality = structuredClone(manifest);
  quality.qualityBindings.etl["undeclared-rule"] = "off";
  await writeFile(manifestPath, JSON.stringify(quality));
  await verify(packed, { error: "harness.invalid_quality_binding" });
  const literalKey = structuredClone(manifest);
  const moduleId = "$serde_json::private::Number";
  literalKey.ruleModules.push({ id: moduleId, manifest: manifest.ruleModules[0].manifest });
  literalKey.qualityBindings.etl = { [moduleId]: "off" };
  await writeFile(manifestPath, JSON.stringify(literalKey));
  assert.equal((await verify(packed)).assetCount, expected.assetCount);
  for (const nonSchema of [
    { ...manifest, sourceState: { clean: null } },
    { ...manifest, driver: Object.values(manifest.driver) },
    Object.values(manifest),
  ]) {
    await writeFile(manifestPath, JSON.stringify(nonSchema));
    await verify(packed, { error: "harness.invalid_manifest" });
  }
  const escaped = structuredClone(manifest);
  escaped.assets["assets/../manifest.json"] = expected.manifestSha256;
  await writeFile(manifestPath, JSON.stringify(escaped));
  await verify(packed, { error: "harness.invalid_asset_inventory" });
  const duplicate = '"assets": {' + JSON.stringify(manifest.profileBindings.etl) + ':"' + "0".repeat(64) + '",';
  const duplicateManifest = manifestBytes.toString().replace('"assets": {', duplicate);
  assert.notEqual(duplicateManifest, manifestBytes.toString());
  await writeFile(manifestPath, duplicateManifest);
  await verify(packed, { error: "harness.invalid_manifest" });
  await writeFile(manifestPath, manifestBytes);

  const external = join(sandbox, "external-assets");
  await rename(join(packed, "assets"), external);
  await symlink(external, join(packed, "assets"), windows ? "junction" : "dir");
  await verify(packed, { error: "harness.redirected_entry" });
  await rm(join(packed, "assets"), { recursive: true });
  await rename(external, join(packed, "assets"));
  const packedAlias = join(sandbox, "managed-alias");
  const bundledAlias = join(sandbox, "bundled-alias");
  await symlink(packed, packedAlias, windows ? "junction" : "dir");
  await symlink(source, bundledAlias, windows ? "junction" : "dir");
  for (const suffix of ["", "/", "/."]) {
    await verify(packedAlias + suffix, { error: "harness.redirected_entry" });
    await verify(bundledAlias + suffix, { bundled: true, error: "harness.redirected_entry" });
  }
  await rm(packedAlias, { recursive: true });
  await rm(bundledAlias, { recursive: true });
  assert.deepEqual(await treeManifest(packed), packBefore);
  assert.deepEqual(await treeManifest(assets), original);
  console.log(JSON.stringify({ ...expected, rejected: ["hash", "missing", "unlisted", "unowned-binding", "traversal", "duplicate-key", windows ? "junction" : "symlink"] }));
} finally {
  await rm(sandbox, { recursive: true, force: true });
}
