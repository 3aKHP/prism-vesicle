import assert from "node:assert/strict";
import { cp, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { sha256 } from "../../check/migration/check";
import { treeManifest } from "./harness";

const windows = process.platform === "win32";
const binary = resolve("target/debug", windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev");
const reference = resolve(process.argv[2] ?? ".", "src/cli/main.ts");
const root = resolve(".");
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-harness-lifecycle-"));
const environment: NodeJS.ProcessEnv = {};
for (const key of ["PATH", "SystemRoot", "SYSTEMROOT", "TEMP", "TMP", "TMPDIR"]) {
  if (process.env[key]) environment[key] = process.env[key];
}

async function run(prefix: string[], project: string, configuration: string, args: string[]) {
  const child = Bun.spawn([...prefix, "assets", ...args], {
    cwd: project, env: { ...environment, VESICLE_CONFIG_DIR: configuration }, stdout: "pipe", stderr: "pipe",
  });
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; child.kill(); }, 12_000);
  try {
    const [exit, stdout, stderr] = await Promise.all([
      child.exited, new Response(child.stdout).text(), new Response(child.stderr).text(),
    ]);
    assert.equal(timedOut, false);
    return { exit, stdout, stderr };
  } finally { clearTimeout(timer); }
}

try {
  const nativeProject = join(sandbox, "native-project");
  const nativeConfig = join(sandbox, "native-config");
  const tsProject = join(sandbox, "ts-project");
  const tsConfig = join(sandbox, "ts-config");
  const source = join(sandbox, "pack");
  await Promise.all([nativeProject, nativeConfig, tsProject, tsConfig, source].map(path => mkdir(path)));
  const originalManifest = await readFile(join(root, "harness-manifest.json"));
  const manifest = JSON.parse(originalManifest.toString());
  const manifestPath = join(source, "manifest.json");
  await writeFile(manifestPath, originalManifest);
  await cp(join(root, "assets"), join(source, "assets"), { recursive: true });
  const original = await treeManifest(source);
  const ref = manifest.id + "@" + manifest.version;
  const native = (...args: string[]) => run([binary], nativeProject, nativeConfig, args);
  const ts = (...args: string[]) => run([process.execPath, "--no-install", "--no-env-file", reference], tsProject, tsConfig, args);
  async function compare(...args: string[]) {
    const [left, right] = await Promise.all([native(...args), ts(...args)]);
    assert.equal(left.exit, 0, left.stderr);
    assert.equal(right.exit, 0, right.stderr);
    assert.equal(left.stdout, right.stdout);
  }
  function passed(result: Awaited<ReturnType<typeof native>>) {
    assert.equal(result.exit, 0, result.stderr);
    return result.stdout;
  }
  function failed(result: Awaited<ReturnType<typeof native>>, error: string) {
    assert.equal(result.exit, 1, result.stderr);
    assert.equal(result.stdout, "");
    assert.equal(JSON.parse(result.stderr).error, error);
  }
  await compare("verify", source);
  await compare("install", source);
  assert.deepEqual(await treeManifest(source), original);
  const installed = join(nativeConfig, "asset-packs", manifest.id, manifest.version);
  assert.deepEqual(await treeManifest(installed), original);
  failed(await native("install", source), "harness.already_installed");
  await compare("use", ref);
  const lock = join(nativeProject, ".vesicle/assets.lock.json");
  assert.deepEqual(JSON.parse(await readFile(lock, "utf8")), JSON.parse(await readFile(join(tsProject, ".vesicle/assets.lock.json"), "utf8")));
  assert(passed(await native("status")).includes("Active baseline: managed " + ref));
  const profile = manifest.profileBindings.etl;
  const installedProfile = join(installed, profile);
  const savedProfile = await readFile(installedProfile);
  await writeFile(installedProfile, "changed");
  failed(await native("status"), "harness.asset_hash_mismatch");
  await writeFile(installedProfile, savedProfile);

  const prompt = manifest.promptBindings.etl[1];
  passed(await native("materialize", prompt, "--global"));
  const fromUser = join(nativeConfig, prompt);
  assert.deepEqual(await readFile(fromUser), await readFile(join(source, prompt)));
  await writeFile(fromUser, "# Local user override\n");
  passed(await native("materialize", prompt));
  assert.equal(await readFile(join(nativeProject, prompt), "utf8"), "# Local user override\n");
  failed(await native("materialize", prompt), "harness.override_exists");
  assert(passed(await native("status")).includes("Project: 1 files"));
  const emptyOverride = join(nativeConfig, "assets", "empty-override");
  const unrelated = join(nativeConfig, "assets", "elsewhere");
  await mkdir(emptyOverride);
  await symlink(source, unrelated, windows ? "junction" : "dir");
  passed(await native("materialize", "assets/empty-override"));
  assert.deepEqual(await treeManifest(join(nativeProject, "assets", "empty-override")), {});
  await rm(unrelated, { recursive: true });
  await compare("rollback");
  assert.equal(await Bun.file(lock).exists(), false);
  assert(passed(await native("status")).includes("Active baseline: bundled " + ref));
  assert.deepEqual(await treeManifest(installed), original);
  await rm(join(nativeProject, "assets"), { recursive: true });
  passed(await native("init"));
  assert.equal(await readFile(join(nativeProject, prompt), "utf8"), "# Local user override\n");
  assert.equal(await Bun.file(join(nativeProject, "assets/prompts/shared/vesicle-base.md")).exists(), true);

  const changed = Buffer.from(savedProfile.toString().replace("id: etl", "id: runtime"));
  assert.notDeepEqual(changed, savedProfile);
  await writeFile(join(source, profile), changed);
  manifest.assets[profile] = sha256(changed);
  await writeFile(manifestPath, JSON.stringify(manifest));
  failed(await native("verify", source), "harness.invalid_engine_profile");
  failed(await native("install", source), "harness.invalid_engine_profile");
  await writeFile(join(source, profile), savedProfile);
  manifest.assets[profile] = sha256(savedProfile);
  const ledgerPath = "assets/prompt-context-ledger.json";
  const ledger = JSON.parse(await readFile(join(source, ledgerPath), "utf8"));
  ledger.engines.stage.sections[0].characters += 1;
  const invalidLedger = JSON.stringify(ledger);
  await writeFile(join(source, ledgerPath), invalidLedger);
  manifest.assets[ledgerPath] = sha256(invalidLedger);
  await writeFile(manifestPath, JSON.stringify(manifest));
  failed(await native("verify", source), "harness.invalid_prompt_ledger");
  assert.equal((await ts("verify", source)).exit, 1);
  const originalLedger = await readFile(join(installed, ledgerPath));
  await writeFile(join(source, ledgerPath), originalLedger);
  manifest.assets[ledgerPath] = sha256(originalLedger);
  const quality = "assets/quality/anti-ai-flavor/manifest.json";
  const qualityOriginal = await readFile(join(source, quality));
  const invalidQuality = JSON.parse(qualityOriginal.toString());
  invalidQuality.preprocessing.line_endings = "CRLF";
  const badPreprocessing = JSON.stringify(invalidQuality);
  await writeFile(join(source, quality), badPreprocessing);
  manifest.assets[quality] = sha256(badPreprocessing);
  await writeFile(manifestPath, JSON.stringify(manifest));
  failed(await native("verify", source), "harness.invalid_quality_contract");
  failed(await native("install", source), "harness.invalid_quality_contract");
  assert.equal((await ts("verify", source)).exit, 1);
  invalidQuality.preprocessing.line_endings = "LF";
  const detectorProjection = "detector-rules.en-US.json";
  invalidQuality.artifacts[detectorProjection] = "0".repeat(64);
  const badNestedHash = JSON.stringify(invalidQuality);
  await writeFile(join(source, quality), badNestedHash);
  manifest.assets[quality] = sha256(badNestedHash);
  await writeFile(manifestPath, JSON.stringify(manifest));
  failed(await native("verify", source), "harness.quality_artifact_hash_mismatch");
  const detectorPath = "assets/quality/anti-ai-flavor/" + detectorProjection;
  const invalidMatcher = JSON.parse(await readFile(join(source, detectorPath), "utf8"));
  invalidMatcher.rules[0].matcher.kind = "unrecognized";
  const detectorSource = JSON.stringify(invalidMatcher);
  manifest.assets[detectorPath] = sha256(detectorSource);
  invalidQuality.artifacts[detectorProjection] = manifest.assets[detectorPath];
  const adjustedQuality = JSON.stringify(invalidQuality);
  manifest.assets[quality] = sha256(adjustedQuality);
  await writeFile(join(source, detectorPath), detectorSource);
  await writeFile(join(source, quality), adjustedQuality);
  await writeFile(manifestPath, JSON.stringify(manifest));
  failed(await native("verify", source), "harness.invalid_quality_contract");
  assert.equal((await ts("verify", source)).exit, 1);
  const replaceArtifact = async (name: string, mutate: (document: Record<string, unknown>) => void) => {
    const relative = "assets/quality/anti-ai-flavor/" + name;
    const originalArtifact = await readFile(join(installed, relative));
    const changedArtifact = JSON.parse(originalArtifact.toString());
    mutate(changedArtifact);
    const content = JSON.stringify(changedArtifact);
    await writeFile(join(source, relative), content);
    manifest.assets[relative] = sha256(content);
    const marker = JSON.parse(qualityOriginal.toString());
    marker.artifacts[name] = manifest.assets[relative];
    const updatedMarker = JSON.stringify(marker);
    manifest.assets[quality] = sha256(updatedMarker);
    await writeFile(join(source, quality), updatedMarker);
    await writeFile(manifestPath, JSON.stringify(manifest));
    failed(await native("verify", source), "harness.invalid_quality_contract");
    assert.equal((await ts("verify", source)).exit, 1);
    await writeFile(join(source, relative), originalArtifact);
    manifest.assets[relative] = sha256(originalArtifact);
  };
  await writeFile(join(source, detectorPath), await readFile(join(installed, detectorPath)));
  manifest.assets[detectorPath] = sha256(await readFile(join(installed, detectorPath)));
  await replaceArtifact("schemas/judge-result.schema.json", (document) => { document.required = []; });
  await replaceArtifact("detector-rules.zh-CN.json", (document) => {
    const rules = document.rules as Array<{ matcher: { metric?: { patterns?: Array<{ value: string }> } } }>;
    const pattern = rules.find(rule => rule.matcher.metric?.patterns?.length)?.matcher.metric?.patterns?.[0];
    assert(pattern);
    pattern.value = "(?=a)";
  });
  assert.deepEqual(await treeManifest(installed), original);
  console.log(JSON.stringify({ compatibleVerification: "passed", transactionalInstall: "passed", exactIdentityLock: "passed", immutableManagedPack: "passed", sparseOverlays: "passed" }));
} finally {
  await rm(sandbox, { recursive: true, force: true });
}
