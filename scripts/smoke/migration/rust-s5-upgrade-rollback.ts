/**
 * Cross-platform (Linux + native Windows) S5 upgrade and rollback preservation drill.
 *
 * Stages an isolated portable Rust `prism-vesicle` runtime (binary + `assets/` +
 * `host-assets/` + `harness-manifest.json` + `LICENSE`) against an isolated
 * TypeScript-origin user config and project tree, then verifies six end-to-end
 * upgrade, fault-injection, interoperability, and rollback preservation contracts
 * without making any external network requests.
 *
 * Usage:
 *   bun scripts/smoke/migration/rust-s5-upgrade-rollback.ts [--binary <path>]
 */

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  chmod,
  copyFile,
  cp,
  mkdir,
  mkdtemp,
  readFile,
  rm,
  stat,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { loadSessionSnapshot } from "../../../src/core/session/store";

const REPO_ROOT = resolve(import.meta.dir, "../../..");
const IS_WINDOWS = process.platform === "win32";
const EXECUTABLE_NAME = IS_WINDOWS ? "prism-vesicle.exe" : "prism-vesicle";
const CORPUS_DIR = join(REPO_ROOT, "tests", "fixtures", "migration", "corpus");
const PRIMARY_SESSION_ID = "fixture";
const SECONDARY_SESSION_ID = "ts-branched";
const NEW_RUST_SESSION_ID = "session-rust-new";
const NEW_RUST_ARTIFACT_REL = "workspace/characters/rust-new-card.md";

interface CommandResult {
  exit: number;
  stdout: string;
  stderr: string;
}

interface MigrationRecord {
  uuid: string;
  parentUuid: string | null;
  role: string;
  content: string;
  metadata: {
    kind: string;
    archiveSha256?: string;
    harness?: Record<string, unknown>;
    migration: {
      migratedAt: string;
      from: Record<string, unknown> | null;
      to: Record<string, unknown>;
      archivePath: string;
      preflight: {
        verdict: string;
        warningCount: number;
        layers: string[];
      };
    };
  };
}

interface MigrationCommitOutput {
  archivePath: string;
  archiveTagDegraded: boolean;
  record: MigrationRecord;
}

interface RollbackOutput {
  restored: boolean;
}

interface SessionSummary {
  sessionId: string;
}

interface SnapshotOutput {
  sessionId: string;
  headUuid: string | null;
  messages: Array<{ role: string; content: string; images?: Array<{ sha256: string }> }>;
  materializedHashes?: string[];
}

interface PreflightOutput {
  sessionId: string;
  verdict: string;
  findings: Array<{ severity: string; layer: string; message: string }>;
}

interface ErrorDiagnostic {
  error: string;
  phase: string;
  message: string;
}

interface DrillContext {
  sandbox: string;
  portableDir: string;
  binary: string;
  configDir: string;
  projectDir: string;
  env: NodeJS.ProcessEnv;
  baselines: {
    providersYaml: string;
    dotenv: string;
    permissionsYaml: string;
    primarySession: string;
    primarySessionBytes: Buffer;
    secondarySession: string;
    attachmentBlob: string;
    legacyHero: string;
    worldNotes: string;
  };
}

function sha256Bytes(bytes: Buffer): string {
  return createHash("sha256").update(bytes).digest("hex");
}

async function sha256File(path: string): Promise<string> {
  return sha256Bytes(await readFile(path));
}

async function fileExists(path: string): Promise<boolean> {
  try {
    return (await stat(path)).isFile();
  } catch {
    return false;
  }
}

function parseBinaryOverride(argv: string[]): string | null {
  let binaryOverride: string | null = null;
  for (let i = 0; i < argv.length; i += 1) {
    const token = argv[i];
    if (token === "--binary") {
      const next = argv[i + 1];
      if (!next) {
        throw new Error("Missing value for --binary <path>.");
      }
      binaryOverride = resolve(next);
      i += 1;
    } else if (token?.startsWith("--binary=")) {
      const value = token.slice("--binary=".length);
      if (!value) {
        throw new Error("Missing value for --binary=<path>.");
      }
      binaryOverride = resolve(value);
    } else {
      throw new Error(`Unknown argument: ${token}`);
    }
  }
  return binaryOverride;
}

async function runProcess(
  command: string[],
  options: { cwd: string; env: NodeJS.ProcessEnv; timeoutMs?: number },
): Promise<CommandResult> {
  const timeoutMs = options.timeoutMs ?? 20_000;
  const child = Bun.spawn(command, {
    cwd: options.cwd,
    env: options.env,
    stdout: "pipe",
    stderr: "pipe",
  });
  let timedOut = false;
  const timer = setTimeout(() => {
    timedOut = true;
    child.kill();
  }, timeoutMs);
  try {
    const [exit, stdout, stderr] = await Promise.all([
      child.exited,
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
    ]);
    assert.equal(timedOut, false, `Command timed out after ${timeoutMs}ms: ${command.join(" ")}`);
    return { exit, stdout, stderr };
  } finally {
    clearTimeout(timer);
  }
}

async function readRustToolchainChannel(): Promise<string | null> {
  try {
    const raw = await readFile(join(REPO_ROOT, "rust-toolchain.toml"), "utf8");
    const parsed = Bun.TOML.parse(raw) as { toolchain?: { channel?: unknown } };
    return typeof parsed.toolchain?.channel === "string" && parsed.toolchain.channel.trim().length > 0
      ? parsed.toolchain.channel.trim()
      : null;
  } catch {
    return null;
  }
}

async function resolveOrBuildProductBinary(binaryOverride: string | null): Promise<string> {
  if (binaryOverride) {
    assert(await fileExists(binaryOverride), `Explicit --binary path does not exist: ${binaryOverride}`);
    return binaryOverride;
  }

  const targetDir = process.env.CARGO_TARGET_DIR
    ? resolve(REPO_ROOT, process.env.CARGO_TARGET_DIR)
    : resolve(REPO_ROOT, "target");
  const buildTarget = process.env.CARGO_BUILD_TARGET?.trim();
  const candidate = buildTarget
    ? join(targetDir, buildTarget, "debug", EXECUTABLE_NAME)
    : join(targetDir, "debug", EXECUTABLE_NAME);
  if (await fileExists(candidate)) {
    return candidate;
  }

  const buildEnv: NodeJS.ProcessEnv = {
    ...process.env,
    CARGO_TARGET_DIR: targetDir,
    CARGO_PROFILE_DEV_DEBUG: process.env.CARGO_PROFILE_DEV_DEBUG ?? "line-tables-only",
  };

  // Prefer pinned toolchain from rust-toolchain.toml via rustup when available, falling back to plain cargo.
  const channel = await readRustToolchainChannel();
  const probe = channel
    ? await runProcess(["rustup", "which", "--toolchain", channel, "cargo"], {
        cwd: REPO_ROOT,
        env: buildEnv,
        timeoutMs: 10_000,
      }).catch(() => ({ exit: 1, stdout: "", stderr: "" }))
    : { exit: 1, stdout: "", stderr: "" };

  const buildCmd = channel && probe.exit === 0
    ? ["rustup", "run", channel, "cargo", "build", "--bin", "prism-vesicle", "--locked"]
    : ["cargo", "build", "--bin", "prism-vesicle", "--locked"];

  const built = await runProcess(buildCmd, {
    cwd: REPO_ROOT,
    env: buildEnv,
    timeoutMs: 300_000,
  });
  assert.equal(built.exit, 0, `Failed to build prism-vesicle debug binary:\n${built.stderr}`);
  assert(await fileExists(candidate), `Built prism-vesicle binary missing at ${candidate}`);
  return candidate;
}

async function stagePortableRustRuntime(sandbox: string, sourceBinary: string): Promise<{ portableDir: string; binary: string }> {
  const portableDir = join(sandbox, "portable-rust-rc");
  await mkdir(portableDir, { recursive: true });
  const stagedBinary = join(portableDir, EXECUTABLE_NAME);
  await copyFile(sourceBinary, stagedBinary);
  if (!IS_WINDOWS) {
    await chmod(stagedBinary, 0o755);
  }
  await cp(join(REPO_ROOT, "assets"), join(portableDir, "assets"), { recursive: true });
  await cp(join(REPO_ROOT, "host-assets"), join(portableDir, "host-assets"), { recursive: true });
  await copyFile(join(REPO_ROOT, "harness-manifest.json"), join(portableDir, "harness-manifest.json"));
  await copyFile(join(REPO_ROOT, "LICENSE"), join(portableDir, "LICENSE"));
  return { portableDir, binary: stagedBinary };
}

function buildIsolatedEnv(configDir: string): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {};
  const preservedKeys = [
    "PATH",
    "Path",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "SystemRoot",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "TERM",
  ];
  const seenLower = new Set<string>();
  for (const key of preservedKeys) {
    const value = process.env[key];
    if (!value) continue;
    if (IS_WINDOWS) {
      const lower = key.toLowerCase();
      if (seenLower.has(lower)) continue;
      seenLower.add(lower);
    }
    env[key] = value;
  }
  // Explicitly omit VESICLE_BUNDLE_DIR and VESICLE_HOST_ASSETS_DIR so the staged
  // portable binary proves sibling bundle resolution from its own directory.
  env.VESICLE_CONFIG_DIR = configDir;
  env.VESICLE_PROVIDERS_FILE = join(configDir, "providers.yaml");
  env.VESICLE_PERMISSIONS_FILE = join(configDir, "permissions.yaml");
  env.VESICLE_SETTINGS_FILE = join(configDir, "settings.yaml");
  env.VESICLE_MCP_FILE = join(configDir, "absent-mcp.yaml");
  env.VESICLE_QUALITY_FILE = join(configDir, "absent-quality.yaml");
  env.VESICLE_LANG = "en";
  return env;
}

async function seedDrillState(sandbox: string, sourceBinary: string, endpoint: string): Promise<DrillContext> {
  const { portableDir, binary } = await stagePortableRustRuntime(sandbox, sourceBinary);
  const configDir = join(sandbox, "user-config");
  const projectDir = join(sandbox, "project");
  await mkdir(configDir, { recursive: true });

  // Seed realistic TS-origin user config with preserved user comments and secrets.
  const providersPath = join(configDir, "providers.yaml");
  const dotenvPath = join(configDir, ".env");
  const permissionsPath = join(configDir, "permissions.yaml");
  const settingsPath = join(configDir, "settings.yaml");

  await writeFile(
    providersPath,
    [
      "# TS-origin user provider registry — comments must survive upgrade and rollback",
      "default:",
      "  provider: local-drill",
      "  model: drill-model",
      "providers:",
      "  # Keep local test profile intact",
      "  local-drill:",
      "    protocol: openai-chat-compatible",
      `    baseUrl: ${endpoint}/v1`,
      "    apiKeyEnv: UPGRADE_DRILL_API_KEY",
      "    models:",
      "      - drill-model",
      "      - drill-alt",
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(
    dotenvPath,
    "# User secret file — must remain byte-for-byte identical\nUPGRADE_DRILL_API_KEY=sk-upgrade-drill-dummy-not-real\n",
    "utf8",
  );
  await writeFile(
    permissionsPath,
    [
      "# User permission defaults — preserve comments across upgrade/rollback",
      "version: 1",
      "defaultMode: MOMENTUM",
      "shellExec: false",
      "shellInterpreter: auto",
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(settingsPath, "version: 1\nsessionTitle: off\n", "utf8");

  // Seed primary TS 1.x session verbatim from the attachment corpus fixture.
  await cp(join(CORPUS_DIR, "attachment", "project"), projectDir, { recursive: true });

  // Seed secondary TS 1.x branched session derived from nested-candidates corpus fixture.
  const nestedLines = (
    await readFile(join(CORPUS_DIR, "nested-candidates", "project", ".vesicle", "sessions", "fixture.jsonl"), "utf8")
  )
    .split(/\r?\n/)
    .filter((line) => line.length > 0)
    .map((line) => {
      const parsed = JSON.parse(line) as Record<string, unknown>;
      parsed.sessionId = SECONDARY_SESSION_ID;
      return JSON.stringify(parsed);
    });
  const secondaryPath = join(projectDir, ".vesicle", "sessions", `${SECONDARY_SESSION_ID}.jsonl`);
  await writeFile(secondaryPath, `${nestedLines.join("\n")}\n`, "utf8");

  // Seed pre-existing TS-origin project artifacts.
  const legacyHeroPath = join(projectDir, "workspace", "characters", "legacy-hero.md");
  const worldNotesPath = join(projectDir, "source_materials", "world-notes.md");
  await mkdir(dirname(legacyHeroPath), { recursive: true });
  await mkdir(dirname(worldNotesPath), { recursive: true });
  await writeFile(legacyHeroPath, "# Legacy Hero\n\nAuthored under TS 1.x before Rust upgrade.\n", "utf8");
  await writeFile(worldNotesPath, "# World Notes\n\nPre-existing source material.\n", "utf8");

  const primarySessionPath = join(projectDir, ".vesicle", "sessions", `${PRIMARY_SESSION_ID}.jsonl`);
  const primarySessionBytes = await readFile(primarySessionPath);
  const attachmentBlobPath = join(
    projectDir,
    ".vesicle",
    "attachments",
    "637f66e34e99be0b59ed7f800503edc085a03ac8d65b7ca30a7187d3d7ce0f42.png",
  );

  return {
    sandbox,
    portableDir,
    binary,
    configDir,
    projectDir,
    env: buildIsolatedEnv(configDir),
    baselines: {
      providersYaml: await sha256File(providersPath),
      dotenv: await sha256File(dotenvPath),
      permissionsYaml: await sha256File(permissionsPath),
      primarySession: sha256Bytes(primarySessionBytes),
      primarySessionBytes,
      secondarySession: await sha256File(secondaryPath),
      attachmentBlob: await sha256File(attachmentBlobPath),
      legacyHero: await sha256File(legacyHeroPath),
      worldNotes: await sha256File(worldNotesPath),
    },
  };
}

async function runRust(ctx: DrillContext, args: string[]): Promise<CommandResult> {
  return runProcess([ctx.binary, ...args], { cwd: ctx.projectDir, env: ctx.env });
}

function expectJsonOk<T>(result: CommandResult, label: string): T {
  assert.equal(result.exit, 0, `${label} failed (exit=${result.exit}): ${result.stderr || result.stdout}`);
  assert.equal(result.stderr, "", `${label} wrote unexpected stderr: ${result.stderr}`);
  return JSON.parse(result.stdout) as T;
}

function expectJsonError(result: CommandResult, expectedCode: string, expectedPhase: string, label: string): ErrorDiagnostic {
  assert.equal(result.exit, 1, `${label} expected exit 1, got ${result.exit}: stdout=${result.stdout} stderr=${result.stderr}`);
  assert.equal(result.stdout, "", `${label} expected empty stdout, got: ${result.stdout}`);
  const diagnostic = JSON.parse(result.stderr) as ErrorDiagnostic;
  assert.equal(diagnostic.error, expectedCode, `${label} unexpected error code: ${result.stderr}`);
  assert.equal(diagnostic.phase, expectedPhase, `${label} unexpected phase: ${result.stderr}`);
  assert(diagnostic.message.length > 0, `${label} missing diagnostic message`);
  return diagnostic;
}

async function assertConfigUnchanged(ctx: DrillContext, contextLabel: string): Promise<void> {
  assert.equal(
    await sha256File(join(ctx.configDir, "providers.yaml")),
    ctx.baselines.providersYaml,
    `providers.yaml changed during ${contextLabel}`,
  );
  assert.equal(
    await sha256File(join(ctx.configDir, ".env")),
    ctx.baselines.dotenv,
    `.env changed during ${contextLabel}`,
  );
  assert.equal(
    await sha256File(join(ctx.configDir, "permissions.yaml")),
    ctx.baselines.permissionsYaml,
    `permissions.yaml changed during ${contextLabel}`,
  );
}

async function assertPreExistingProjectAssetsUnchanged(ctx: DrillContext, contextLabel: string): Promise<void> {
  assert.equal(
    await sha256File(join(ctx.projectDir, "workspace", "characters", "legacy-hero.md")),
    ctx.baselines.legacyHero,
    `legacy-hero.md changed during ${contextLabel}`,
  );
  assert.equal(
    await sha256File(join(ctx.projectDir, "source_materials", "world-notes.md")),
    ctx.baselines.worldNotes,
    `world-notes.md changed during ${contextLabel}`,
  );
  assert.equal(
    await sha256File(
      join(
        ctx.projectDir,
        ".vesicle",
        "attachments",
        "637f66e34e99be0b59ed7f800503edc085a03ac8d65b7ca30a7187d3d7ce0f42.png",
      ),
    ),
    ctx.baselines.attachmentBlob,
    `attachment blob changed during ${contextLabel}`,
  );
}

async function scenario1ReadOnlyInspection(ctx: DrillContext): Promise<void> {
  const doctor = await runRust(ctx, ["doctor"]);
  assert.equal(doctor.exit, 0, `doctor failed: ${doctor.stderr || doctor.stdout}`);
  assert.match(doctor.stdout, /local-drill/, "doctor did not load TS-origin provider config");

  const assets = await runRust(ctx, ["assets", "status"]);
  assert.equal(assets.exit, 0, `assets status failed: ${assets.stderr || assets.stdout}`);
  assert.match(assets.stdout, /prism-engine-v10@10\.3\.3/, "assets status missing bundled V10 Harness");
  assert(
    assets.stdout.includes("portable-rust-rc"),
    `assets status did not resolve sibling portable bundle dir (${ctx.portableDir}):\n${assets.stdout}`,
  );

  const skills = await runRust(ctx, ["skills", "list"]);
  assert.equal(skills.exit, 0, `skills list failed: ${skills.stderr || skills.stdout}`);
  assert.match(skills.stdout, /vesicle-docs/, "skills list missing bundled first-party skill");

  const sessions = expectJsonOk<SessionSummary[]>(
    await runRust(ctx, ["session", "list", ctx.projectDir]),
    "session list",
  );
  const sessionIds = new Set(sessions.map((entry) => entry.sessionId));
  assert(sessionIds.has(PRIMARY_SESSION_ID), "session list missing primary TS session");
  assert(sessionIds.has(SECONDARY_SESSION_ID), "session list missing secondary TS branched session");

  const primarySnap = expectJsonOk<SnapshotOutput>(
    await runRust(ctx, ["session", "snapshot", ctx.projectDir, PRIMARY_SESSION_ID, "--materialize-images"]),
    "session snapshot primary",
  );
  assert.equal(primarySnap.messages.length, 1);
  assert.equal(primarySnap.messages[0]?.content, "inspect image");
  assert.deepEqual(primarySnap.materializedHashes, [
    "637f66e34e99be0b59ed7f800503edc085a03ac8d65b7ca30a7187d3d7ce0f42",
  ]);

  const secondarySnap = expectJsonOk<SnapshotOutput>(
    await runRust(ctx, ["session", "snapshot", ctx.projectDir, SECONDARY_SESSION_ID]),
    "session snapshot secondary",
  );
  assert.equal(secondarySnap.messages.length, 4);

  const preflight = expectJsonOk<PreflightOutput>(
    await runRust(ctx, ["session", "migrate-preflight", ctx.projectDir, PRIMARY_SESSION_ID]),
    "session migrate-preflight",
  );
  assert.notEqual(preflight.verdict, "blocking", `Unexpected blocking preflight: ${JSON.stringify(preflight)}`);

  await assertConfigUnchanged(ctx, "Scenario 1 (read-only inspection)");
  await assertPreExistingProjectAssetsUnchanged(ctx, "Scenario 1 (read-only inspection)");
  assert.equal(
    await sha256File(join(ctx.projectDir, ".vesicle", "sessions", `${PRIMARY_SESSION_ID}.jsonl`)),
    ctx.baselines.primarySession,
    "Primary TS session JSONL modified during read-only inspection",
  );
  assert.equal(
    await sha256File(join(ctx.projectDir, ".vesicle", "sessions", `${SECONDARY_SESSION_ID}.jsonl`)),
    ctx.baselines.secondarySession,
    "Secondary TS session JSONL modified during read-only inspection",
  );
  console.log("[PASS] Scenario 1: Read-only TS inspection & byte-exact config/session preservation");
}

async function scenario2FaultInjectedMigration(ctx: DrillContext): Promise<void> {
  const result = await runRust(ctx, [
    "session",
    "migrate",
    ctx.projectDir,
    PRIMARY_SESSION_ID,
    "--confirm",
    "--fault-after-archive",
  ]);
  const diagnostic = expectJsonError(
    result,
    "migration.fault_injected",
    "after-archive",
    "fault-injected migration",
  );
  assert.match(diagnostic.message, /before committing/i);

  const faultArchivePath = join(ctx.projectDir, ".vesicle", "sessions", "archive", `${PRIMARY_SESSION_ID}.jsonl`);
  assert(await fileExists(faultArchivePath), "Fault-injected archive file was not created");
  assert.equal(
    await sha256File(faultArchivePath),
    ctx.baselines.primarySession,
    "Fault-injected archive does not match original TS session bytes",
  );
  assert.equal(
    await sha256File(join(ctx.projectDir, ".vesicle", "sessions", `${PRIMARY_SESSION_ID}.jsonl`)),
    ctx.baselines.primarySession,
    "Live TS session JSONL was modified despite --fault-after-archive",
  );
  console.log("[PASS] Scenario 2: Fault-injected migration (--fault-after-archive) preserves live TS session byte-for-byte");
}

async function scenario3ConfirmedMigrationAndTsRead(ctx: DrillContext): Promise<string> {
  const migrated = expectJsonOk<MigrationCommitOutput>(
    await runRust(ctx, ["session", "migrate", ctx.projectDir, PRIMARY_SESSION_ID, "--confirm"]),
    "confirmed migration",
  );
  assert.equal(
    migrated.archivePath,
    `.vesicle/sessions/archive/${PRIMARY_SESSION_ID}.migrated-2.jsonl`,
    "Expected retry migration to allocate the .migrated-2 archive slot",
  );
  assert.equal(migrated.archiveTagDegraded, false);
  assert.equal(migrated.record.metadata.kind, "session-migration");
  assert.equal(migrated.record.metadata.archiveSha256, ctx.baselines.primarySession);

  // Scenario 2's fault-injected archive must remain intact alongside the new archive.
  assert.equal(
    await sha256File(join(ctx.projectDir, ".vesicle", "sessions", "archive", `${PRIMARY_SESSION_ID}.jsonl`)),
    ctx.baselines.primarySession,
    "Fault-injected archive from Scenario 2 was altered by confirmed retry migration",
  );

  const archiveFullPath = join(ctx.projectDir, migrated.archivePath);
  const archiveBytes = await readFile(archiveFullPath);
  assert.deepEqual(
    archiveBytes.subarray(0, ctx.baselines.primarySessionBytes.length),
    ctx.baselines.primarySessionBytes,
    "Archive prefix does not match original pre-migration TS session bytes",
  );
  const archiveTag = JSON.parse(archiveBytes.subarray(ctx.baselines.primarySessionBytes.length).toString("utf8")) as {
    role: string;
    metadata: { kind: string };
  };
  assert.equal(archiveTag.role, "system");
  assert.equal(archiveTag.metadata.kind, "session-archive");

  const liveBytes = await readFile(join(ctx.projectDir, ".vesicle", "sessions", `${PRIMARY_SESSION_ID}.jsonl`));
  assert.deepEqual(
    liveBytes.subarray(0, ctx.baselines.primarySessionBytes.length),
    ctx.baselines.primarySessionBytes,
    "Live migrated session altered pre-migration prefix",
  );

  // Verify TypeScript loadSessionSnapshot reads the Rust-migrated session cleanly.
  const tsSnapshot = await loadSessionSnapshot(ctx.projectDir, PRIMARY_SESSION_ID);
  assert.equal(tsSnapshot.lastMigration?.archivePath, migrated.archivePath);
  assert.equal(tsSnapshot.harness?.packId, "prism-engine-v10");
  assert.equal(tsSnapshot.harness?.packVersion, "10.3.3");
  assert.equal(tsSnapshot.messages.length, 1);
  assert.equal(tsSnapshot.messages[0]?.content, "inspect image");
  assert.equal(tsSnapshot.messages[0]?.images?.[0]?.sha256, "637f66e34e99be0b59ed7f800503edc085a03ac8d65b7ca30a7187d3d7ce0f42");

  console.log(`[PASS] Scenario 3: Confirmed migration (${migrated.archivePath}) & TS loadSessionSnapshot parity`);
  return migrated.archivePath;
}

async function scenario4RollbackWithNewRustArtifactPreservation(
  ctx: DrillContext,
  committedArchivePath: string,
): Promise<void> {
  // Author a new Rust-era artifact and a separate new Rust session.
  const newArtifactPath = join(ctx.projectDir, NEW_RUST_ARTIFACT_REL);
  await writeFile(
    newArtifactPath,
    "# Rust New Character Card\n\nAuthored after upgrading to Rust v2.0.0; must never be silently lost.\n",
    "utf8",
  );
  const newArtifactSha = await sha256File(newArtifactPath);

  expectJsonOk(
    await runRust(ctx, [
      "session",
      "append",
      ctx.projectDir,
      NEW_RUST_SESSION_ID,
      "--json",
      JSON.stringify({ role: "user", content: "New Rust session prompt" }),
    ]),
    "append new Rust session user turn",
  );
  expectJsonOk(
    await runRust(ctx, [
      "session",
      "append",
      ctx.projectDir,
      NEW_RUST_SESSION_ID,
      "--json",
      JSON.stringify({ role: "assistant", content: "New Rust session reply" }),
    ]),
    "append new Rust session assistant turn",
  );
  const newRustSessionPath = join(ctx.projectDir, ".vesicle", "sessions", `${NEW_RUST_SESSION_ID}.jsonl`);
  const newRustSessionSha = await sha256File(newRustSessionPath);

  const migratedLiveSha = await sha256File(join(ctx.projectDir, ".vesicle", "sessions", `${PRIMARY_SESSION_ID}.jsonl`));

  // 4a: Rollback MUST refuse when --protect-path points at an existing post-upgrade artifact.
  expectJsonError(
    await runRust(ctx, [
      "session",
      "migrate-rollback",
      ctx.projectDir,
      PRIMARY_SESSION_ID,
      committedArchivePath,
      "--protect-path",
      NEW_RUST_ARTIFACT_REL,
    ]),
    "migration.rollback_conflict",
    "rollback",
    "rollback refusal on protected Rust artifact",
  );
  assert.equal(await sha256File(newArtifactPath), newArtifactSha, "Protected Rust artifact modified on refusal");
  assert.equal(await sha256File(newRustSessionPath), newRustSessionSha, "Separate Rust session modified on refusal");
  assert.equal(
    await sha256File(join(ctx.projectDir, ".vesicle", "sessions", `${PRIMARY_SESSION_ID}.jsonl`)),
    migratedLiveSha,
    "Live migrated session modified on rollback refusal",
  );

  // 4b: Keep the new Rust artifact IN-PLACE inside projectDir and execute clean rollback
  // with an absent --protect-path guard, proving rollback restores the TS session JSONL
  // byte-for-byte without touching the in-place Rust artifact or separate Rust session.
  const rollback = expectJsonOk<RollbackOutput>(
    await runRust(ctx, [
      "session",
      "migrate-rollback",
      ctx.projectDir,
      PRIMARY_SESSION_ID,
      committedArchivePath,
      "--protect-path",
      "workspace/characters/absent-guard.md",
    ]),
    "clean migration rollback",
  );
  assert.equal(rollback.restored, true);

  // Pre-migration TS session MUST be byte-for-byte restored.
  assert.equal(
    await sha256File(join(ctx.projectDir, ".vesicle", "sessions", `${PRIMARY_SESSION_ID}.jsonl`)),
    ctx.baselines.primarySession,
    "Rolled-back TS session is not byte-for-byte identical to pre-migration SHA-256",
  );
  const tsRolledBack = await loadSessionSnapshot(ctx.projectDir, PRIMARY_SESSION_ID);
  assert.equal(tsRolledBack.lastMigration, undefined);
  assert.equal(tsRolledBack.messages.length, 1);
  assert.equal(tsRolledBack.messages[0]?.content, "inspect image");

  // New Rust artifact in-place AND separate new Rust session MUST remain byte-for-byte intact.
  assert(await fileExists(newArtifactPath), "In-place Rust artifact was deleted during rollback");
  assert.equal(await sha256File(newArtifactPath), newArtifactSha, "In-place Rust artifact was altered during rollback");
  assert.equal(await sha256File(newRustSessionPath), newRustSessionSha, "Separate new Rust session was altered during rollback");
  const tsNewSession = await loadSessionSnapshot(ctx.projectDir, NEW_RUST_SESSION_ID);
  assert.equal(tsNewSession.messages.length, 2);

  await assertPreExistingProjectAssetsUnchanged(ctx, "Scenario 4 (rollback preservation)");
  console.log("[PASS] Scenario 4: Rollback refuses protected artifact, restores TS session byte-for-byte, and preserves in-place Rust artifact + new Rust session");
}

async function scenario5NewerRecordRollbackGuard(ctx: DrillContext): Promise<void> {
  const migrated = expectJsonOk<MigrationCommitOutput>(
    await runRust(ctx, ["session", "migrate", ctx.projectDir, SECONDARY_SESSION_ID, "--confirm"]),
    "migrate secondary session",
  );

  expectJsonOk(
    await runRust(ctx, [
      "session",
      "append",
      ctx.projectDir,
      SECONDARY_SESSION_ID,
      "--json",
      JSON.stringify({ role: "user", content: "Post-migration Rust continuation turn" }),
    ]),
    "append post-migration record",
  );

  const secondaryPath = join(ctx.projectDir, ".vesicle", "sessions", `${SECONDARY_SESSION_ID}.jsonl`);
  const withNewerRecordSha = await sha256File(secondaryPath);

  expectJsonError(
    await runRust(ctx, [
      "session",
      "migrate-rollback",
      ctx.projectDir,
      SECONDARY_SESSION_ID,
      migrated.archivePath,
    ]),
    "migration.rollback_conflict",
    "rollback",
    "newer-record rollback guard",
  );

  assert.equal(
    await sha256File(secondaryPath),
    withNewerRecordSha,
    "Rollback destroyed newer post-migration session history",
  );
  const tsSnapshot = await loadSessionSnapshot(ctx.projectDir, SECONDARY_SESSION_ID);
  assert.equal(tsSnapshot.messages.at(-1)?.content, "Post-migration Rust continuation turn");
  console.log("[PASS] Scenario 5: Newer-record rollback guard refuses to destroy post-migration history");
}

async function scenario6ConfigCommentAndSecretPreservation(ctx: DrillContext): Promise<void> {
  await assertConfigUnchanged(ctx, "Scenario 6 (final config check)");
  const providersText = await readFile(join(ctx.configDir, "providers.yaml"), "utf8");
  const permissionsText = await readFile(join(ctx.configDir, "permissions.yaml"), "utf8");
  const dotenvText = await readFile(join(ctx.configDir, ".env"), "utf8");
  assert.match(providersText, /# TS-origin user provider registry/);
  assert.match(permissionsText, /# User permission defaults/);
  assert.match(dotenvText, /UPGRADE_DRILL_API_KEY=sk-upgrade-drill-dummy-not-real/);
  console.log("[PASS] Scenario 6: User config comments and .env secret bytes remained byte-for-byte intact");
}

async function main(): Promise<void> {
  const binaryOverride = parseBinaryOverride(process.argv.slice(2));
  const sourceBinary = await resolveOrBuildProductBinary(binaryOverride);
  const sandbox = await mkdtemp(join(tmpdir(), "vesicle-s5-upgrade-rollback-"));

  let providerRequests = 0;
  const loopbackServer = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch() {
      providerRequests += 1;
      return new Response("Offline upgrade/rollback drill must never contact the provider", { status: 500 });
    },
  });

  try {
    const endpoint = `http://127.0.0.1:${loopbackServer.port}`;
    const ctx = await seedDrillState(sandbox, sourceBinary, endpoint);

    await scenario1ReadOnlyInspection(ctx);
    await scenario2FaultInjectedMigration(ctx);
    const committedArchivePath = await scenario3ConfirmedMigrationAndTsRead(ctx);
    await scenario4RollbackWithNewRustArtifactPreservation(ctx, committedArchivePath);
    await scenario5NewerRecordRollbackGuard(ctx);
    await scenario6ConfigCommentAndSecretPreservation(ctx);

    assert.equal(providerRequests, 0, `Expected 0 provider HTTP requests, observed ${providerRequests}`);
    console.log("S5 upgrade/rollback preservation drill passed (all 6 scenarios verified, 0 provider requests).");
  } finally {
    loopbackServer.stop(true);
    await rm(sandbox, {
      recursive: true,
      force: true,
      maxRetries: IS_WINDOWS ? 5 : 0,
      retryDelay: 100,
    });
  }
}

await main();
