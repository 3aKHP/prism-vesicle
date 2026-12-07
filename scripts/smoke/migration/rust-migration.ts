import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { appendFile, chmod, cp, mkdir, mkdtemp, open, readFile, readdir, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { type MigrationPreflightFinding, runSessionMigrationPreflight } from "../../../src/core/agent-loop/session-migration-preflight";
import { resolveProjectHarnessRuntime } from "../../../src/core/harness/activation";
import { appendSessionArchiveTag, appendSessionMigrationRecord, archiveSessionBeforeMigration } from "../../../src/core/session/session-migration";
import { createSessionStore, loadSessionRecords, loadSessionSnapshot } from "../../../src/core/session/store";
import { isolatedConfig, treeManifest } from "./harness";

const root = resolve(import.meta.dir, "../../..");
const windows = process.platform === "win32";
const executable = windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const builtBinary = resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", executable);
const corpus = join(root, "tests/fixtures/migration/corpus");
const originalCorpus = await treeManifest(corpus);
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-migration-"));
const distribution = join(sandbox, "bundle");
const binary = join(distribution, executable);
const id = "fixture";
const sessionPath = ".vesicle/sessions/fixture.jsonl";
const archiveDirectory = ".vesicle/sessions/archive";
const firstArchive = `${archiveDirectory}/fixture.jsonl`;
const secondArchive = `${archiveDirectory}/fixture.migrated-2.jsonl`;

let requests = 0;
const provider = Bun.serve({
  hostname: "127.0.0.1", port: 0,
  fetch() {
    requests += 1;
    return new Response("Offline migration must never call the provider", { status: 500 });
  },
});
let env: NodeJS.ProcessEnv;
let missingConfig: string;

async function run(args: string[], environment = env, cwd = root) {
  const child = Bun.spawn([binary, ...args], { cwd, env: environment, stdout: "pipe", stderr: "pipe" });
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; child.kill(); }, 15_000);
  try {
    const [exit, stdout, stderr] = await Promise.all([
      child.exited, new Response(child.stdout).text(), new Response(child.stderr).text(),
    ]);
    assert(!timedOut, `Rust command timed out: ${args.slice(0, 2).join(" ")}`);
    return { exit, stdout, stderr };
  } finally {
    clearTimeout(timer);
  }
}

function passed(result: Awaited<ReturnType<typeof run>>) {
  assert.equal(result.exit, 0, result.stderr);
  assert.equal(result.stderr, "");
  return JSON.parse(result.stdout);
}

function rejected(result: Awaited<ReturnType<typeof run>>, code: string, phase: string) {
  assert.equal(result.exit, 1, result.stdout || result.stderr);
  assert.equal(result.stdout, "");
  const diagnostic = JSON.parse(result.stderr);
  assert.equal(diagnostic.error, code, result.stderr);
  assert.equal(diagnostic.phase, phase, result.stderr);
  assert(diagnostic.message.length > 0);
  return diagnostic;
}

function command(action: string, project: string, ...flags: string[]) {
  return run(["session", action, project, id, ...flags]);
}

async function copy(caseId: string, label = caseId) {
  const project = join(sandbox, label);
  await cp(join(corpus, caseId, "project"), project, { recursive: true });
  return project;
}

function find(report: { findings: { severity: string; layer: string; message: string }[] }, severity: string, layer: string, pattern: RegExp) {
  assert(report.findings.some((finding) => finding.severity === severity && finding.layer === layer && pattern.test(finding.message)),
    `Missing ${layer} ${severity} ${pattern} in ${JSON.stringify(report.findings)}`);
}

async function preflightParity(project: string, environment = env) {
  const actual = passed(await run(["session", "migrate-preflight", project, id], environment));
  const baseline = await resolveProjectHarnessRuntime(project, { env: environment });
  assert(baseline);
  const oracle = await runSessionMigrationPreflight({ rootDir: project, sessionId: id, projectHarness: baseline, env: environment });
  const layers = (findings: MigrationPreflightFinding[]) => findings.map(({ severity, layer }) => `${severity}:${layer}`).sort();
  assert.equal(actual.verdict, oracle.verdict, project);
  assert.deepEqual(layers(actual.findings), layers(oracle.findings), project);
  return { actual, oracle };
}

async function assertTag(project: string, path: string, original: Buffer, beforeHead: string | null | undefined, migrated: ReturnType<typeof passed>) {
  const contents = await readFile(join(project, path));
  assert.deepEqual(contents.subarray(0, original.length), original);
  const tag = JSON.parse(contents.subarray(original.length).toString());
  assert.equal(tag.role, "system");
  assert.equal(tag.sessionId, id);
  assert.equal(tag.parentUuid, beforeHead ?? null);
  assert.equal(tag.metadata.kind, "session-archive");
  assert.equal(tag.ts, tag.metadata.archive.archivedAt);
  assert.deepEqual(tag.metadata.archive, {
    archivedAt: migrated.record.metadata.migration.migratedAt,
    from: migrated.record.metadata.migration.from,
    to: migrated.record.metadata.migration.to,
    reason: "harness-migration",
  });
  return contents;
}

async function verifyMigration(project: string, archivePath: string) {
  const live = join(project, sessionPath);
  const before = await loadSessionSnapshot(project, id);
  const original = await readFile(live);
  const preflightTree = await treeManifest(project);
  const { actual: preflight, oracle } = await preflightParity(project);
  assert.deepEqual(preflight.from, before.harness);
  assert.deepEqual(preflight.to, oracle.to);
  assert.deepEqual(preflight.skillRefreeze, oracle.skillRefreeze);
  assert.deepEqual(await treeManifest(project), preflightTree, "preflight changed the project");

  const migrated = passed(await command("migrate", project, "--confirm"));
  assert.equal(migrated.archivePath, archivePath);
  assert.equal(migrated.archiveTagDegraded, false);
  const after = await loadSessionSnapshot(project, id);
  const record = migrated.record;
  assert.deepEqual(after.records.at(-1), record);
  assert.equal(record.role, "system");
  assert.equal(record.parentUuid, before.headUuid);
  assert.equal(record.metadata.kind, "session-migration");
  assert.equal(record.metadata.archiveSha256, createHash("sha256").update(original).digest("hex"));
  assert.deepEqual(record.metadata.harness, preflight.to);
  assert.deepEqual(record.metadata.skills, oracle.skillRefreeze?.snapshot);
  assert.deepEqual(after.harness, preflight.to);
  assert.deepEqual(after.lastMigration, {
    migratedAt: record.metadata.migration.migratedAt,
    from: before.harness ?? null, to: preflight.to, archivePath,
    preflight: {
      verdict: preflight.verdict,
      warningCount: preflight.findings.length,
      layers: [...new Set(preflight.findings.map((finding: { layer: string }) => finding.layer))],
    },
  });
  assert.deepEqual(after.skillCatalogSnapshot, oracle.skillRefreeze?.snapshot);
  assert.deepEqual(after.messages, before.messages);
  assert.deepEqual((await readFile(live)).subarray(0, original.length), original);
  return assertTag(project, archivePath, original, before.headUuid, migrated);
}

async function interoperability() {
  const legacy = await copy("legacy-linear");
  const legacyTree = await treeManifest(legacy);
  const unavailable = passed(await run(["session", "migrate-preflight", legacy, id], { ...env, VESICLE_PROVIDERS_FILE: missingConfig }));
  assert.equal(unavailable.verdict, "warning");
  find(unavailable, "warning", "serializer", /configuration is unavailable/);
  rejected(await command("migrate", legacy), "migration.confirmation_required", "confirmation");
  assert.deepEqual(await treeManifest(legacy), legacyTree);

  const mismatch = await copy("migration-skill-host-state");
  // The stale Skill remains live on this branch before the migration re-freezes it.
  const session = await createSessionStore(mismatch, id);
  const before = await loadSessionSnapshot(mismatch, id);
  const hash = before.skillCatalogSnapshot?.entries[0]?.bodySha256;
  assert(hash);
  await session.append({ role: "user", content: "Synthetic activation", metadata: {
    kind: "skill-activation", name: "fixture-skill", contentHash: hash,
  } });
  await appendFile(join(mismatch, ".agents/skills/fixture-skill/SKILL.md"), "\nUpdated local Skill body.\n");
  await mkdir(join(mismatch, ".vesicle/disabled-skills"));
  const drift = passed(await command("migrate-preflight", mismatch));
  find(drift, "warning", "resume", /fixture-skill must be activated again/);
  assert(drift.skillRefreeze.reactivate.includes("fixture-skill"));
  const initialArchive = await verifyMigration(mismatch, firstArchive);
  await verifyMigration(legacy, firstArchive);

  const settled = await treeManifest(mismatch);
  rejected(await command("migrate", mismatch, "--confirm"), "migration.not_needed", "preflight");
  assert.deepEqual(await treeManifest(mismatch), settled);

  const pack = join(sandbox, "next-pack");
  await mkdir(pack);
  const manifest = JSON.parse(await readFile(join(root, "harness-manifest.json"), "utf8"));
  manifest.version = "999.0.0";
  await cp(join(root, "assets"), join(pack, "assets"), { recursive: true });
  await writeFile(join(pack, "manifest.json"), JSON.stringify(manifest));
  for (const args of [["install", pack], ["use", `${manifest.id}@${manifest.version}`]]) {
    const result = await run(["assets", ...args], env, mismatch);
    assert.equal(result.exit, 0, result.stderr);
  }
  await verifyMigration(mismatch, secondArchive);
  assert.deepEqual(await readFile(join(mismatch, firstArchive)), initialArchive);
  console.log("Legacy and mismatched Harness migration, Skill drift, TS projection and re-migration match");
}

async function rollbackTypeScriptArchive() {
  const project = await copy("legacy-linear", "ts-legacy-rollback");
  const file = join(project, sessionPath);
  const original = await readFile(file);
  const baseline = await resolveProjectHarnessRuntime(project, { env });
  const to = baseline?.harness.identity;
  assert(to);
  const archivePath = await archiveSessionBeforeMigration(project, id);
  const archivedAt = new Date().toISOString();
  const migration = await appendSessionMigrationRecord(await createSessionStore(project, id), {
    migratedAt: archivedAt, from: null, to, archivePath,
    preflight: { verdict: "clean", warningCount: 0, layers: [] },
  });
  await appendSessionArchiveTag(project, archivePath, id, { archivedAt, from: null, to, reason: "harness-migration" });

  const archived = join(project, archivePath);
  const archive = await readFile(archived);
  assert.match(migration.parentUuid ?? "", /^fixture:legacy:/);
  assert.equal(JSON.parse(archive.subarray(original.length).toString()).parentUuid, null);
  assert.equal(passed(await command("migrate-rollback", project, archivePath)).restored, true);
  assert.deepEqual(await readFile(file), original);
  assert.deepEqual(await readFile(archived), archive);
}

async function interruptAndRollback() {
  const project = await copy("attachment", "interrupt");
  const file = join(project, sessionPath);
  const original = (await readFile(file, "utf8")).trimEnd();
  await writeFile(file, original); // Include the legacy final line without a newline.
  const afterFault = rejected(await command("migrate", project, "--confirm", "--fault-after-archive"), "migration.fault_injected", "after-archive");
  assert.match(afterFault.message, /before committing/);
  assert.equal(await readFile(file, "utf8"), original);
  const interruptedArchive = await readFile(join(project, firstArchive));
  assert.equal(interruptedArchive.toString(), original);
  console.log("SC-MIGRATION-FAULT-INTERRUPT");

  const artifact = "workspace/new-note.md";
  await mkdir(join(project, "workspace"));
  await writeFile(join(project, artifact), "Preserve this new user draft.\n");
  const withArtifact = await treeManifest(project);
  rejected(await command("migrate-rollback", project, firstArchive, "--protect-path", artifact), "migration.rollback_conflict", "rollback");
  assert.deepEqual(await treeManifest(project), withArtifact);

  const retried = passed(await command("migrate", project, "--confirm"));
  assert.equal(retried.archivePath, secondArchive);
  const archive = await assertTag(project, secondArchive, Buffer.from(original), (await loadSessionRecords(project, id)).at(-2)?.uuid, retried);
  assert.deepEqual(await readFile(join(project, firstArchive)), interruptedArchive);
  const committedArchive = join(project, secondArchive);
  const committedLive = await readFile(file);
  await writeFile(committedArchive, archive.toString().replace("prompt", "tampered prompt"));
  const corruptArchive = await treeManifest(project);
  rejected(await command("migrate-rollback", project, secondArchive), "migration.rollback_conflict", "rollback");
  assert.deepEqual(await treeManifest(project), corruptArchive);
  const tag = JSON.parse(archive.subarray(Buffer.byteLength(original)).toString());
  tag.parentUuid = null;
  await writeFile(committedArchive, `${original}\n${JSON.stringify(tag)}\n`);
  rejected(await command("migrate-rollback", project, secondArchive), "migration.rollback_conflict", "rollback");
  assert.deepEqual(await readFile(file), committedLive);
  await writeFile(committedArchive, archive);

  const outside = join(sandbox, "outside-protected-path");
  const redirect = join(project, "workspace", "redirect");
  await mkdir(outside);
  await symlink(outside, redirect, windows ? "junction" : "dir");
  try {
    const diagnostic = rejected(await command("migrate-rollback", project, secondArchive, "--protect-path", "workspace/redirect/missing.md"),
      "migration.rollback_conflict", "rollback");
    assert.match(diagnostic.message, /symlink or reparse point/);
    assert.deepEqual(await readFile(file), committedLive);
    assert.deepEqual(await readFile(committedArchive), archive);
  } finally {
    await rm(redirect, { recursive: true });
  }
  assert.equal(passed(await command("migrate-rollback", project, secondArchive, "--protect-path", "workspace/absent.md")).restored, true);
  assert.equal(await readFile(file, "utf8"), original);
  assert.deepEqual(await readFile(join(project, secondArchive)), archive);

  const again = passed(await command("migrate", project, "--confirm"));
  await (await createSessionStore(project, id)).append({ role: "user", content: "A newer record" });
  const withRecord = await treeManifest(project);
  rejected(await command("migrate-rollback", project, again.archivePath), "migration.rollback_conflict", "rollback");
  assert.deepEqual(await treeManifest(project), withRecord);
  console.log("SC-MIGRATION-FAULT-ROLLBACK-NEW-ARTIFACT");
}

async function lockConflict() {
  for (const lockName of ["fixture.migration.lock", "fixture.jsonl.lock"]) {
    const project = await copy("attachment", lockName);
    await mkdir(join(project, archiveDirectory));
    const original = await treeManifest(project);
    const lock = join(project, ".vesicle/sessions", lockName);
    const holder = Bun.spawn([process.execPath, "-e", `
      import { open, unlink } from "node:fs/promises";
      const path = process.argv.at(-1);
      const file = await open(path, "wx");
      try {
        await file.writeFile("held by a second process");
        process.stdout.write("ready");
        await new Response(Bun.stdin.stream()).text();
      } finally {
        await file.close();
        await unlink(path);
      }
    `, lock], { stdin: "pipe", stdout: "pipe", stderr: "inherit" });
    const ready = holder.stdout.getReader();
    try {
      const result = await Promise.race([ready.read(), Bun.sleep(5_000).then(() => null)]);
      assert.equal(new TextDecoder().decode(result?.value), "ready");
      const start = performance.now();
      rejected(await command("migrate", project, "--confirm"), "session.lock_timeout", lockName.endsWith(".jsonl.lock") ? "commit" : "lock");
      assert(performance.now() - start < 12_000, "lock contention exceeded the bounded wait");
      assert.equal(await readFile(lock, "utf8"), "held by a second process");
    } finally {
      holder.stdin.end();
      ready.releaseLock();
      assert.equal(await holder.exited, 0);
    }
    assert.deepEqual(await treeManifest(project), original);
  }
  console.log("SC-MIGRATION-FAULT-LOCK-CONFLICT");
}

async function diskFailure() {
  const project = await copy("attachment", "disk-failure");
  const archive = join(project, archiveDirectory);
  await writeFile(archive, "archive directory blocked by a file");
  const blocked = await treeManifest(project);
  rejected(await command("migrate", project, "--confirm"), "session.unsafe_path", "archive");
  assert.deepEqual(await treeManifest(project), blocked);
  await rm(archive);

  if (!windows && process.getuid?.() !== 0) {
    await mkdir(archive, { mode: 0o555 });
    try {
      const before = await treeManifest(project);
      const diagnostic = rejected(await command("migrate", project, "--confirm"), "session.io_failed", "archive");
      assert.match(diagnostic.message, /permission denied/i);
      assert.deepEqual(await treeManifest(project), before);
    } finally {
      await chmod(archive, 0o755);
      await rm(archive, { recursive: true });
    }
  } else {
    console.log("SKIP: read-only archive staging requires an unprivileged Unix process.");
  }

  const outside = join(sandbox, "outside-archive");
  await mkdir(outside);
  await writeFile(join(outside, "sentinel"), "Outside this project.");
  const original = await treeManifest(project);
  const outsideOriginal = await treeManifest(outside);
  for (const redirect of [archive, join(project, firstArchive)]) {
    if (redirect !== archive) await mkdir(archive);
    const previous = await readFile(join(project, sessionPath));
    await symlink(outside, redirect, windows ? "junction" : "dir");
    try {
      rejected(await command("migrate", project, "--confirm"), "session.unsafe_path", "archive");
      assert.deepEqual(await readFile(join(project, sessionPath)), previous);
      assert.deepEqual(await treeManifest(outside), outsideOriginal);
    } finally {
      await rm(redirect, { recursive: true });
    }
    if (redirect !== archive) await rm(archive, { recursive: true });
    assert.deepEqual(await treeManifest(project), original);
  }
  console.log("SC-MIGRATION-FAULT-DISK-WRITE-FAILURE");
}

async function oldProcess() {
  const project = await copy("attachment", "old-process");
  const store = await createSessionStore(project, id);
  const expected = store.headUuid();
  assert(expected);
  const oldRecord = await store.append({ role: "user", content: "Appended by the existing TypeScript process" });
  let before = await treeManifest(project);
  rejected(await command("migrate", project, "--confirm", "--expected-head", expected), "session.head_changed", "commit");
  assert.deepEqual(await treeManifest(project), before);

  // Hold the shared append lock until Rust has published its archive. Write the
  // next TS-generated record as the lock owner to deterministically hit live CAS.
  const replica = join(sandbox, "old-process-replica");
  await cp(project, replica, { recursive: true });
  const next = await (await createSessionStore(replica, id)).append({ role: "assistant", content: "Arrived during archive staging" });
  await mkdir(join(project, archiveDirectory));
  before = await treeManifest(project);
  const lock = `${store.sessionPath}.lock`;
  const holder = await open(lock, "wx");
  const running = command("migrate", project, "--confirm", "--expected-head", oldRecord.uuid);
  try {
    const deadline = performance.now() + 4_500;
    while (!(await Bun.file(join(project, firstArchive)).exists())) {
      assert(performance.now() < deadline, "migration did not stage under append lock contention");
      await Bun.sleep(10);
    }
    await appendFile(store.sessionPath, `${JSON.stringify(next)}\n`);
  } finally {
    await holder.close();
    await rm(lock);
  }
  rejected(await running, "session.head_changed", "commit");
  assert.deepEqual(await readFile(store.sessionPath), await readFile(join(replica, sessionPath)));
  assert.deepEqual(await readdir(join(project, archiveDirectory)), []);
  const after = await treeManifest(project);
  delete before[sessionPath];
  delete after[sessionPath];
  assert.deepEqual(after, before);
  console.log("SC-MIGRATION-FAULT-OLD-PROCESS-CONCURRENT");
}

async function blockedPreflight() {
  const project = await copy("attachment", "missing-attachment");
  const attachments = join(project, ".vesicle/attachments");
  const [attachment] = await readdir(attachments);
  assert(attachment);
  await rm(join(attachments, attachment));
  const before = await treeManifest(project);
  const missing = passed(await command("migrate-preflight", project));
  assert.equal(missing.verdict, "blocking");
  find(missing, "blocking", "resume", /attachment.read_failed/);
  rejected(await command("migrate", project, "--confirm"), "migration.preflight_blocked", "preflight");
  assert.deepEqual(await treeManifest(project), before);
  console.log("SC-MIGRATION-FAULT-MISSING-ATTACHMENT");

  const child = await copy("legacy-linear", "subagent");
  const file = join(child, sessionPath);
  const records = await loadSessionRecords(child, id);
  const header = records[0];
  assert(header);
  header.metadata = { kind: "subagent-session" };
  await writeFile(file, `${records.map((record) => JSON.stringify(record)).join("\n")}\n`);
  const childTree = await treeManifest(child);
  const report = passed(await command("migrate-preflight", child));
  assert.equal(report.verdict, "blocking");
  find(report, "blocking", "resume", /SubAgent child sessions/);
  rejected(await command("migrate", child, "--confirm"), "migration.preflight_blocked", "preflight");
  assert.deepEqual(await treeManifest(child), childTree);
}

async function preflightContracts() {
  const project = await copy("legacy-linear", "provider-history");
  const store = await createSessionStore(project, id);
  for (const prompt of ["First tool round", "Second tool round"]) {
    await store.appendMany([
      { role: "user", content: prompt },
      { role: "assistant", content: "", metadata: { toolCalls: [{ id: "reused-id", name: "list_directory", arguments: "{}" }] } },
      { role: "tool", content: "Tool result", metadata: { toolCallId: "reused-id", ok: true } },
    ]);
  }
  const providersFile = env.VESICLE_PROVIDERS_FILE;
  assert(providersFile);
  const config = await readFile(providersFile, "utf8");
  const cleanTree = await treeManifest(project);
  async function checkProtocol(protocol: string, blocked: boolean) {
    const providerConfig = join(sandbox, `${protocol}.yaml`);
    await writeFile(providerConfig, config.replace("protocol: openai-chat-compatible", `protocol: ${protocol}${
      protocol === "openai-responses" ? "\n    responsesProfile: openai-public" : ""
    }`));
    const { actual } = await preflightParity(project, { ...env, VESICLE_PROVIDERS_FILE: providerConfig });
    if (blocked) {
      const layer = protocol === "openai-responses" ? "serializer" : "invariant";
      find(actual, "blocking", layer, /call_id|unanswered call/);
    } else {
      assert.equal(actual.verdict, "clean", protocol);
    }
  }
  const protocols = ["openai-chat-compatible", "anthropic-messages", "gemini-generate-content", "openai-responses"];
  for (const protocol of protocols) await checkProtocol(protocol, protocol === "openai-responses");
  assert.deepEqual(await treeManifest(project), cleanTree);
  await store.append({ role: "tool", content: "Unmatched result", metadata: { toolCallId: "missing" } });
  const brokenTree = await treeManifest(project);
  for (const protocol of protocols) await checkProtocol(protocol, true);
  assert.deepEqual(await treeManifest(project), brokenTree);

  const images = await copy("attachment", "non-vision");
  const imageTree = await treeManifest(images);
  const { actual: nonVision, oracle: imageOracle } = await preflightParity(images);
  find(nonVision, "warning", "serializer", /does not declare capabilities\.vision/);
  assert.deepEqual(nonVision.findings, imageOracle.findings);
  assert.deepEqual(await treeManifest(images), imageTree);

  const permission = await copy("pending-permission");
  const permissionTree = await treeManifest(permission);
  const { actual: missingTool, oracle: permissionOracle } = await preflightParity(permission);
  find(missingTool, "warning", "resume", /permission request for "shell_exec" is not part of the resolved tool surface/);
  assert.deepEqual(missingTool.findings, permissionOracle.findings);
  assert.deepEqual(await treeManifest(permission), permissionTree);
  const permissionFile = join(permission, sessionPath);
  await writeFile(permissionFile, (await readFile(permissionFile, "utf8")).replaceAll("shell_exec", "list_agents"));
  const { actual: agentTool } = await preflightParity(permission);
  assert.equal(agentTool.verdict, "clean");

  const budgetPath = join(sandbox, "small-model.yaml");
  await writeFile(budgetPath, config.replace("      - oracle-model", `      - id: oracle-model
        limits:
          contextWindow: 256
          autoCompact:
            threshold: 0.75
            reserveOutputTokens: 64`));
  const budget = passed(await run(["session", "migrate-preflight", await copy("legacy-linear", "budget"), id], {
    ...env, VESICLE_PROVIDERS_FILE: budgetPath,
  }));
  assert.equal(budget.verdict, "warning");
  find(budget, "warning", "budget", /hard ceiling/);

  const gate = await copy("pending-gate");
  const gateFile = join(gate, sessionPath);
  await writeFile(gateFile, (await readFile(gateFile, "utf8")).replace("blueprint-confirmation", "retired-gate"));
  const pending = passed(await command("migrate-preflight", gate));
  assert.equal(pending.verdict, "blocking");
  find(pending, "blocking", "resume", /retired-gate/);
  const quality = passed(await command("migrate-preflight", await copy("pending-quality")));
  assert.equal(quality.verdict, "warning");
  find(quality, "warning", "resume", /quality retry will be forfeited/);
  console.log("Protocol preflight matches TS, with budget, gate and quality-drift checks");
}

try {
  await mkdir(distribution);
  await Promise.all([
    cp(builtBinary, binary),
    cp(join(root, "harness-manifest.json"), join(distribution, "harness-manifest.json")),
    cp(join(root, "assets"), join(distribution, "assets"), { recursive: true }),
  ]);
  env = { ...await isolatedConfig(sandbox, `http://127.0.0.1:${provider.port}`), VESICLE_HOST_ASSETS_DIR: join(root, "host-assets") };
  missingConfig = join(sandbox, "no-provider.yaml");
  await interoperability();
  await rollbackTypeScriptArchive();
  await interruptAndRollback();
  await lockConflict();
  await diskFailure();
  await oldProcess();
  await blockedPreflight();
  await preflightContracts();
} finally {
  provider.stop(true);
  await rm(sandbox, { recursive: true, force: true });
  assert.deepEqual(await treeManifest(corpus), originalCorpus, "checked-in fixture manifest changed");
  assert.equal(requests, 0);
}
