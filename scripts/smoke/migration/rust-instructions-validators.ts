import assert from "node:assert/strict";
import { cp, mkdir, mkdtemp, readFile, rm, stat, symlink, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { runPrompt } from "../../../src/core/agent-loop/run";
import { resolveBuiltInTools } from "../../../src/core/agent-loop/tool-surface";
import { loadArtifactPreview, scanArtifacts } from "../../../src/core/artifacts/workbench";
import { loadEngineProfile } from "../../../src/core/engine/profile";
import { scanProject } from "../../../src/core/init/scanner";
import { generateProjectInstructions } from "../../../src/core/init/service";
import { composeInstructionBlocks, resolveEffectiveSelection, selectionToRecord } from "../../../src/core/instructions/compose";
import { executeReadInstructionsTool, executeUpdateInstructionsTool } from "../../../src/core/instructions/tools";
import { listRewindPoints, rewindCode } from "../../../src/core/rewind/service";
import { loadSessionSnapshot } from "../../../src/core/session/store";
import { validateContent } from "../../../src/core/validators/registry";
import { symlinkCapable } from "../../../tests/support/symlink-capability";
import { executeProbe } from "./rust-probe-command";

const repo = resolve(import.meta.dir, "../../..");
const temporary = await mkdtemp(join(tmpdir(), "vesicle-rust-instructions-"));
const bundle = join(temporary, "bundle");
const executable = process.platform === "win32" ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const config = join(temporary, "config");
const draftFile = join(temporary, "draft.md");
const validators = ["character-card", "scenario-card", "runtime-packet", "evaluate-report"];
const toolNames = ["read_instructions", "update_instructions"];
const originalFetch = globalThis.fetch;
const originalEnv = { ...process.env };
let stub: (body: ProviderBody) => Promise<Response> | Response;

type ProviderBody = {
  messages: { role: string; content: string }[];
  tools?: { function: { name: string } }[];
};
type Snapshot = Awaited<ReturnType<typeof loadSessionSnapshot>>;

const projectTarget = { scope: "project", engine: "all" } as const;
const userTarget = { scope: "user", engine: "all" } as const;
const budget = 32 * 1024;
const stringify = (value: unknown) => JSON.stringify(value);
const instructionPath = (root: string) => join(root, "VESICLE.md");
const fenced = ["```markdown", "# Project guide", "Keep the opening terse.", "```"].join("\n");
const content = "---\narchetype: pilot\n---\n她不是急着出发而是在等待消息。";

async function native(cwd: string, args: string[], expectedError?: string, input?: string) {
  const result = await executeProbe(join(bundle, executable), args, input, process.env, cwd);
  assert(!result.timedOut, args.slice(0, 2).join(" "));
  assert.equal(result.exit, expectedError ? 1 : 0, result.stderr);
  if (expectedError) {
    const error = JSON.parse(result.stderr);
    assert.equal(error.error, expectedError);
    return error.message;
  }
  return JSON.parse(result.stdout);
}

async function project(name: string) {
  const dir = join(temporary, name);
  await mkdir(dir);
  return dir;
}

const updateArgs = (args: object) => ({ summary: "Apply an explicit user request.", ...args });
const instruction = (root: string, action: "read" | "update", args: object) =>
  native(root, ["instructions", action, "--json", "-", "--active-engine", "etl"], undefined, stringify(args));
const activeSelection = (project: string, engine = "etl") =>
  native(project, ["instructions", "resolve", "--engine", engine]);
const call = (name: string, args: object) => ({ id: name, name, arguments: stringify(args) });
const wireCall = (name: string, args: object) => ({
  id: name, type: "function", function: { name, arguments: stringify(args) },
});
const provider = (text: string, calls?: ReturnType<typeof wireCall>[]) => Response.json({
  id: "scripted",
  choices: [{ finish_reason: calls ? "tool_calls" : "stop", message: { content: text, tool_calls: calls } }],
});

function toolResult({ ok, content, instructionEvent }: Awaited<ReturnType<typeof executeUpdateInstructionsTool>>) {
  return { ok, content, ...(instructionEvent ? { instructionEvent } : {}) };
}

async function instructionLane() {
  const rust = await project("instructions-rust");
  const ts = await project("instructions-ts");
  const compare = async (action: "read" | "update", args: object) => {
    const reference = action === "read" ? executeReadInstructionsTool : executeUpdateInstructionsTool;
    const expected = await reference(call(`${action}_instructions`, args), { rootDir: ts, activeEngine: "etl" });
    const actual = await instruction(rust, action, args);
    assert.deepEqual(actual, toolResult(expected));
    return expected;
  };
  assert.equal((await compare("read", projectTarget)).instructionEvent?.beforeSha256, null);
  const created = await compare("update", updateArgs({
    ...projectTarget, action: "write", content: "first\r\n\n", ifMatchSha256: "absent",
  }));
  assert(created.ok);
  const hash = created.instructionEvent?.afterSha256;
  assert(hash);
  assert.equal((await compare("read", projectTarget)).instructionEvent?.beforeSha256, hash);
  for (const expected of ["absent", "0".repeat(64)]) {
    const result = await compare("update", updateArgs({ ...projectTarget, action: "write", content: "stale", ifMatchSha256: expected }));
    assert.match(result.content, /cas_mismatch/);
  }
  assert.equal((await compare("update", updateArgs({
    ...projectTarget, action: "write", content: "second", ifMatchSha256: hash,
  }))).ok, true);
  const backup = ".vesicle/instruction-backups/project-VESICLE.md.previous";
  assert.equal(await readFile(join(rust, backup), "utf8"), "first\n");
  assert.deepEqual(await Bun.file(join(rust, `${backup}.json`)).json(), await Bun.file(join(ts, `${backup}.json`)).json());
  assert.equal((await Bun.file(join(rust, `${backup}.json`)).json()).sha256, hash);

  await writeFile(instructionPath(config), "\uFEFFUser defaults\n");
  for (const root of [rust, ts]) await writeFile(join(root, "VESICLE.stage.md"), "");
  for (const engine of ["etl", "stage"] as const) {
    assert.deepEqual(await activeSelection(rust, engine), await resolveEffectiveSelection(engine, ts));
  }

  // A project write must check the user-scope candidate across engines, even
  // when the caller is currently using a different engine.
  await writeFile(join(config, "VESICLE.runtime.md"), "x".repeat(20_000));
  const over = await compare("update", updateArgs({ ...projectTarget, action: "write", content: "界".repeat(5_000) }));
  assert.match(over.content, /oversized.*runtime/);
  for (const root of [rust, ts]) await writeFile(instructionPath(root), "x".repeat(20_000));
  assert.deepEqual(await activeSelection(rust, "runtime"), await resolveEffectiveSelection("runtime", ts));
  for (const root of [rust, ts]) await writeFile(join(root, "VESICLE.runtime.md"), "short override");
  assert.match((await compare("update", updateArgs({
    scope: "project", engine: "runtime", action: "delete",
  }))).content, /oversized.*runtime/);
  assert.equal(await readFile(join(rust, "VESICLE.runtime.md"), "utf8"), "short override");
  await rm(join(config, "VESICLE.runtime.md"));

  await compare("update", updateArgs({ ...projectTarget, action: "delete" }));
  assert.equal(await readFile(join(rust, backup), "utf8"), "x".repeat(20_000));
  assert.deepEqual(await Bun.file(join(rust, `${backup}.json`)).json(), await Bun.file(join(ts, `${backup}.json`)).json());
  const edge = "x".repeat(budget - "User defaults\n".length - 1);
  assert.equal((await compare("update", updateArgs({ ...projectTarget, action: "write", content: edge }))).ok, true);
  assert.equal((await activeSelection(rust)).combinedBytes, budget);
  assert.match((await compare("update", updateArgs({
    ...projectTarget, action: "write", content: edge + "x",
  }))).content, /oversized/);
  assert.equal((await compare("update", updateArgs({ ...projectTarget, action: "delete" }))).ok, true);
  const userWrite = await instruction(rust, "update", updateArgs({ ...userTarget, action: "write", content: "user rule" }));
  assert(userWrite.ok);
  const userBackup = join(config, "instruction-backups", "user-VESICLE.md.previous");
  assert.equal(await readFile(userBackup, "utf8"), "\uFEFFUser defaults\n");
  if (process.platform !== "win32") {
    for (const path of [instructionPath(config), userBackup, `${userBackup}.json`]) {
      assert.equal((await stat(path)).mode & 0o777, 0o600);
    }
    assert.equal((await stat(join(config, "instruction-backups"))).mode & 0o777, 0o700);
  }

  const create = (text: string) => instruction(rust, "update", updateArgs({
    ...projectTarget, action: "write", content: text, ifMatchSha256: "absent",
  }));
  const contenders = await Promise.all([create("one"), create("two")]);
  assert.equal(contenders.filter(entry => entry.ok).length, 1);
  assert.match(contenders.find(entry => !entry.ok).content, /cas_mismatch/);

  if (symlinkCapable) {
    const outside = join(temporary, "outside.md");
    await writeFile(outside, "untouched");
    for (const root of [rust, ts]) await symlink(outside, join(root, "VESICLE.etl.md"), "file");
    assert.deepEqual(await activeSelection(rust), await resolveEffectiveSelection("etl", ts));
    const linked = { scope: "project", engine: "etl" };
    assert.match((await compare("read", linked)).content, /linked-project-target/);
    assert.match((await compare("update", updateArgs({ ...linked, action: "delete" }))).content, /symbolic link/);
    assert.equal(await readFile(outside, "utf8"), "untouched");
  } else {
    console.log("File symlink comparison skipped because this host cannot create file symlinks.");
  }
  if (process.platform === "win32") {
    const directory = await project("outside-directory");
    await symlink(directory, join(rust, "VESICLE.evaluate.md"), "junction");
    assert.equal((await activeSelection(rust, "evaluate")).diagnostics[0]?.kind, "linked-project-target");
  }
  await rm(instructionPath(config));
}

async function initLane() {
  const rust = await project("init-rust");
  const ts = await project("init-ts");
  for (const root of [rust, ts]) {
    for (const sub of ["source_materials", "workspace", "tmp"]) await mkdir(join(root, sub));
    await writeFile(join(root, "source_materials", "seed.md"), "# Seed\r\n  Café\tsetting");
    await writeFile(join(root, "workspace", "hero.txt"), "Hero\n");
    await writeFile(join(root, "tmp", "ignored.txt"), "private scratch");
    await writeFile(join(root, "VESICLE.stage.md"), "");
  }
  const scan = await scanProject(ts);
  assert.deepEqual(await native(rust, ["instructions", "init", "--scan"]), scan);
  assert(!scan.includes("scratch"));
  const notes = "Prefer focused guidance.";
  let requestCount = 0;
  let providerText = fenced;
  let expectedInput = `${scan}\n\nAdditional notes from the user:\n${notes}`;
  stub = body => {
    requestCount += 1;
    assert.deepEqual(body.tools ?? [], []);
    assert.equal(body.messages.find(message => message.role === "user")?.content, expectedInput);
    return provider(providerText);
  };
  await writeFile(draftFile, fenced);
  const run = (force = false, error?: string) => native(rust, [
    "instructions", "init", ...(force ? ["--force"] : []), notes, "--draft-file", draftFile,
  ], error);
  const first = await generateProjectInstructions({ rootDir: ts, notes });
  assert.deepEqual(await run(), first);
  assert.deepEqual(first.maskedByEngineOverrides, ["stage"]);
  assert.equal(await readFile(instructionPath(rust), "utf8"), "# Project guide\nKeep the opening terse.\n");
  await assert.rejects(generateProjectInstructions({ rootDir: ts, notes }), /already exists/);
  assert.match(await run(false, "instructions.init_failed"), /already exists/);
  assert.equal(requestCount, 1);
  expectedInput = `${await scanProject(ts)}\n\nAdditional notes from the user:\n${notes}`;
  providerText = "x".repeat(budget);
  await writeFile(draftFile, providerText);
  await assert.rejects(generateProjectInstructions({ rootDir: ts, force: true, notes }), /budget/);
  assert.match(await run(true, "instructions.init_failed"), /budget/);
  providerText = ["```markdown", "   ```"].join("\n");
  await writeFile(draftFile, providerText);
  await assert.rejects(generateProjectInstructions({ rootDir: ts, force: true, notes }), /empty/);
  assert.match(await run(true, "instructions.init_failed"), /empty/);
  providerText = "# Revised";
  await writeFile(draftFile, providerText);
  const forced = await generateProjectInstructions({ rootDir: ts, force: true, notes });
  assert.deepEqual(await run(true), forced);
  assert(forced.backupPath);
  assert.equal(await readFile(join(rust, forced.backupPath), "utf8"), await readFile(join(ts, forced.backupPath), "utf8"));
  assert.equal(await readFile(instructionPath(rust), "utf8"), await readFile(instructionPath(ts), "utf8"));
  for (const root of [rust, ts]) {
    await rm(instructionPath(root));
    await mkdir(instructionPath(root));
  }
  await assert.rejects(generateProjectInstructions({ rootDir: ts, force: true, notes }), /not a regular file/);
  assert.match(await run(true, "instructions.init_failed"), /not a regular file/);
  if (symlinkCapable) {
    await rm(instructionPath(rust), { recursive: true });
    await symlink(join(rust, "missing.md"), join(rust, "VESICLE.runtime.md"), "file");
    const generated = await run();
    assert.deepEqual(generated.maskedByEngineOverrides, ["runtime", "stage"]);
  }
}

const runtime = [
  "<!--", "[!Neural Chain]", "Perception: rain", "Instinct: wait", "State: alert", "Decision: listen", "-->",
  "[Beat] First", "[Tension] 20", "[Char] Pilot", "[Scene] Hangar", "[Turn] 1", "Rain taps the roof.",
].join("\n");
const stage = runtime.replace("Decision:", "Strategy:").replace(
  "[Beat] First\n[Tension] 20\n[Char] Pilot\n[Scene] Hangar\n[Turn] 1",
  "【Status】\n[Space-Time] Night\n[Physical] Standing\n[Psychology] Alert\n[Beat] First\n[Impression] Still",
);
const report = [
  "Neuro-Integrity Report", "**Overall Verdict:** PASS", "## 1. Executive Summary", "Sound.",
  "## 2. Dimension Scores", "80.", "## 3. Detailed Findings", "Consistent.",
  "## 4. Issue List", "None.", "## 5. Optimization Recommendations", "Keep pacing.",
].join("\n");
const scenario = [
  "---", "scenario_name: Arrival", "tags: [quiet]", "world_state: Rain",
  "beat_map:", ...[20, 47, 32].flatMap((tension, index) => [
    `  - label: Beat ${index}`, `    tension_target: ${tension}`, "    variant_config: Clear", "    pivot_condition: Arrival",
  ]), "---", "The landing lights flicker.", "<!--", "## Scene Premise", "Docking.",
  "## Neural State", "Alert.", "## User Role", "Pilot.", "-->",
].join("\n");
const character = [
  "---", "name: Mara", "archetype: pilot", "age_gender: adult", "inventory: lamp", "---",
  "## Visual Cortex", "Orange coat.", "## Biography", "She trained inland.",
  "## Cognitive Stack", "Alert.", "## Instinct Protocol", "Wait.", "## Persona Topology",
  "### Invariant Axes", "- Keeps watch", "- Checks instruments",
  "### Variant Axes", "- Tone", "- Focus", "- Posture", "### Boundary Conditions", "- Hard limit: no night launch",
  "## Narrative Engine", "Dawn.", "## World Context", "Hangar.",
].join("\n");

async function validatorLane() {
  const root = await project("validator");
  const validationFile = join(root, "document.txt");
  for (const [sample, expected] of [
    [character, true], [scenario, true], [runtime, true], [stage, true], [report, true],
    [content, false], [scenario.replace("label: Beat 1", "extra: Beat 1"), false],
    [scenario.replace("tension_target: 20", "tension_target: 0b10"), false],
    [scenario.replace("tension_target: 20", "tension_target: 1_0"), false],
    [scenario.replace("tension_target: 20", "tension_target: .nan"), false],
    [scenario.replace("tension_target: 20", "tension_target: !!int 0b10"), false],
    [scenario.replace("tension_target: 20", "tension_target: 0x14"), true],
    [runtime.replace("[Turn] 1\n", ""), false], [stage + "\n[Turn] 2", false],
    [report.replace("## 4. Issue List", "## 4. Concerns"), false],
    ["---\nname: Mara\n## Biography\nUnclosed.", false],
    ["Ready for the next beat.", undefined], ["---\n# Standalone report\nA summary.", undefined],
  ] as const) {
    await writeFile(validationFile, sample);
    const reference = validateContent(validators, sample);
    assert.equal(reference?.ok, expected);
    assert.deepEqual(await native(root, ["validate", "--validators", validators.join(","), "--file", validationFile]), reference ?? null);
  }
  assert.match(validateContent(validators, content)?.results[0]?.result.warnings[0] ?? "", /zh-f1-not-x-but-y/);
}

function validationRecords(snapshot: Snapshot) {
  return snapshot.records.filter(record => record.metadata?.kind === "validation").map(record => ({
    content: record.content, metadata: record.metadata,
  }));
}

async function loopLane() {
  const rust = await project("loop-rust");
  const ts = await project("loop-ts");
  for (const root of [rust, ts]) await writeFile(instructionPath(root), "OLD_MARKER\n");
  const edit = updateArgs({ ...projectTarget, action: "write", content: "NEW_MARKER" });
  const read = call("read_instructions", projectTarget);
  const editCall = call("update_instructions", edit);
  const wireRead = wireCall(read.name, projectTarget);
  const wireEdit = wireCall(editCall.name, edit);
  const requestSystems: string[] = [];
  stub = body => {
    requestSystems.push(body.messages.find(message => message.role === "system")?.content ?? "");
    for (const name of toolNames) assert(body.tools?.some(tool => tool.function.name === name));
    return requestSystems.length === 1 ? provider("", [wireRead, wireEdit]) : provider(content);
  };

  const before = composeInstructionBlocks(await resolveEffectiveSelection("etl", ts));
  const referenceEvents: boolean[] = [];
  const reference = await runPrompt({
    rootDir: ts, engine: "etl", input: "Update my project instructions.", permission: { mode: "MOMENTUM" },
    onEvent: event => { if (event.type === "validation") referenceEvents.push(event.ok); },
  });
  assert.equal(reference.kind, "complete");
  assert.deepEqual(referenceEvents, [false]);
  const after = composeInstructionBlocks(await resolveEffectiveSelection("etl", ts));
  assert(requestSystems[0]?.includes(before));
  assert(requestSystems[1]?.includes(after));
  for (const marker of ["<skill_catalog ", "<project_state>"]) {
    assert(requestSystems[0]?.includes(marker));
    assert.equal(requestSystems[1]?.split(marker)[1], requestSystems[0]?.split(marker)[1]);
  }

  const checkpoints = { includes: ["<skill_catalog ", "<project_state>"], presentTools: toolNames };
  const script = join(temporary, "loop.json");
  await writeFile(script, stringify({
    rounds: [
      { response: { id: "first", content: "", toolCalls: [read, editCall, call("write_file", { path: "workspace/generated.txt", content: "temporary content" })] } },
      { response: { id: "second", content } },
    ],
    expectedRequests: [
      { ...checkpoints, includes: [...checkpoints.includes, before], excludes: ["NEW_MARKER"] },
      { ...checkpoints, includes: [...checkpoints.includes, after, "- workspace: empty (0 files)"], excludes: ["OLD_MARKER"] },
    ],
  }));
  const completed = await native(rust, ["loop", "run", rust, "--script", script, "--engine", "etl", "--prompt", "Update my project instructions.", "--session", "fixture"]);
  assert.equal(completed.result.kind, "complete");
  assert.deepEqual(completed.result.validation, reference.kind === "complete" ? reference.validation : undefined);
  assert.deepEqual(completed.events.filter((event: { type: string }) => event.type === "validation"), [{ type: "validation", ok: false }]);
  const snapshot = await loadSessionSnapshot(rust, "fixture");
  const expected = await loadSessionSnapshot(ts, reference.sessionId);
  assert.deepEqual(validationRecords(snapshot), validationRecords(expected));
  const toolRecords = (value: Snapshot) => value.records.filter(record => record.metadata?.instructionEvent)
    .map(record => record.metadata?.instructionEvent);
  assert.deepEqual(toolRecords(snapshot), toolRecords(expected));
  assert.equal(toolRecords(snapshot).length, 2);
  const checkpointPaths = snapshot.records.filter(record => record.metadata?.kind === "file-history-snapshot")
    .flatMap(record => Object.keys((record.metadata?.snapshot as { files: object } | undefined)?.files ?? {}));
  assert.deepEqual(checkpointPaths, ["workspace/generated.txt"]);
  const [rustPoint] = await listRewindPoints(rust, "fixture");
  const [tsPoint] = await listRewindPoints(ts, reference.sessionId);
  assert(rustPoint && tsPoint);
  assert.deepEqual(await native(rust, ["session", "rewind", rust, "fixture", rustPoint.uuid, "--mode", "code"]), ["workspace/generated.txt"]);
  assert.deepEqual(await rewindCode(ts, reference.sessionId, tsPoint), []);
  for (const root of [rust, ts]) assert.equal(await readFile(instructionPath(root), "utf8"), "NEW_MARKER\n");

  const approvalEdit = call("update_instructions", { ...edit, content: "APPROVED_MARKER" });
  await writeFile(script, stringify({
    rounds: [{ response: { id: "pause", content: "", toolCalls: [read, approvalEdit] } }],
  }));
  const paused = await native(rust, [
    "loop", "run", rust, "--script", script, "--engine", "etl", "--prompt", "Update after approval.",
    "--session", "approval", "--permission-mode", "INERTIA",
  ]);
  assert.equal(paused.result.kind, "needs_permission");
  assert.equal(paused.result.request.toolName, "update_instructions");
  assert.equal(paused.events.find((event: { type: string }) => event.type === "tool_result")?.name, "read_instructions");
  assert.equal(await readFile(instructionPath(rust), "utf8"), "NEW_MARKER\n");
  await writeFile(script, stringify({
    rounds: [{ response: { id: "approved", content: "Done." } }],
    expectedRequests: [{ includes: ["APPROVED_MARKER", "<skill_catalog ", "<project_state>"], excludes: ["NEW_MARKER"] }],
  }));
  const resumed = await native(rust, [
    "loop", "resolve-permission", rust, "approval", "--script", script,
    "--request-id", paused.result.request.id, "--decision", "allow_once",
  ]);
  assert.equal(resumed.result.kind, "complete");
  assert.equal(await readFile(instructionPath(rust), "utf8"), "APPROVED_MARKER\n");

  async function skill(name: string, description: string, body: string) {
    const directory = join(rust, ".agents", "skills", name);
    await mkdir(directory, { recursive: true });
    await writeFile(join(directory, "SKILL.md"), `---\nname: ${name}\ndescription: ${description}\n---\n${body}\n`);
  }
  await skill("kept-skill", "Retained skill", "Original body");
  await skill("changing-skill", "Original skill", "Original body");
  await writeFile(script, stringify({
    rounds: [{ response: { id: "skills-start", content: "Ready." } }],
    expectedRequests: [{ includes: ["- kept-skill [project]: Retained skill", "- changing-skill [project]: Original skill"] }],
  }));
  const skillPrompt = ["loop", "run", rust, "--script", script, "--engine", "etl", "--prompt", "Check the Skill catalog.", "--session", "skills"];
  await native(rust, skillPrompt);
  const [header] = (await loadSessionSnapshot(rust, "skills")).records;
  assert.deepEqual(header?.metadata?.instructions, selectionToRecord(await resolveEffectiveSelection("etl", rust)));
  assert(header?.content.includes("APPROVED_MARKER"));
  assert(!header?.content.includes("<project_state>"));

  await skill("changing-skill", "Revised skill", "Revised body");
  await skill("new-skill", "Added after header", "New body");
  await writeFile(script, stringify({
    rounds: [{ response: { id: "skills-resume", content: "Ready." } }],
    expectedRequests: [{ includes: ["- kept-skill [project]: Retained skill"], excludes: ["changing-skill", "new-skill"] }],
  }));
  assert.equal((await native(rust, skillPrompt)).result.kind, "complete");

  const stageProfile = await loadEngineProfile("stage");
  assert.deepEqual(resolveBuiltInTools(stageProfile, false), []);
  await writeFile(join(rust, "VESICLE.stage.md"), "STAGE_MARKER\n");
  await writeFile(script, stringify({
    rounds: [
      { response: { id: "unavailable", content: "", toolCalls: [call(editCall.name, { ...edit, content: "STAGE_FORBIDDEN" })] } },
      { response: { id: "end", content: stage } },
    ],
    expectedRequests: Array.from({ length: 2 }, () => ({
      includes: ["STAGE_MARKER"], absentTools: toolNames, excludes: ["APPROVED_MARKER", "STAGE_FORBIDDEN"],
    })),
  }));
  const stageRun = await native(rust, ["loop", "run", rust, "--script", script, "--engine", "stage", "--prompt", "Enter.", "--session", "stage"]);
  assert.equal(stageRun.result.kind, "complete");
  assert.equal(stageRun.events.find((event: { type: string }) => event.type === "tool_result")?.ok, false);
  assert.deepEqual(stageRun.result.validation, validateContent(stageProfile.validators, stage));
  const characterContext = "FROZEN_STAGE_CHARACTER";
  await native(rust, ["session", "append", rust, "stage", "--json", stringify({
    role: "system", content: "", metadata: { stageBootstrap: {
      schema: "prism-stage-bootstrap/v1", contextVersion: "stage-context/v2",
      character: { path: "workspace/character.md", sha256: "a".repeat(64) },
      scenario: { path: "workspace/scenario.md", sha256: "b".repeat(64) },
      renderedCharacterContext: characterContext, renderedOpening: "The lights came on.",
    } },
  })]);
  assert.equal((await loadSessionSnapshot(rust, "stage")).stageBootstrap?.renderedCharacterContext, characterContext);
  await writeFile(script, stringify({
    rounds: [{ response: { id: "stage-resumed", content: stage } }],
    expectedRequests: [{ includes: ["STAGE_MARKER", characterContext], absentTools: toolNames }],
  }));
  assert.equal((await native(rust, ["loop", "run", rust, "--script", script, "--engine", "stage", "--prompt", "Enter again.", "--session", "stage"])).result.kind, "complete");
  assert.equal(await readFile(instructionPath(rust), "utf8"), "APPROVED_MARKER\n");
}

async function artifactLane() {
  const root = await project("artifacts");
  const files = {
    "workspace/first.md": character,
    "workspace/line.txt": Array.from({ length: 82 }, (_, index) => `line ${index}`).join("\r\n"),
    "workspace/long.txt": "界".repeat(6001),
    "workspace/blank.txt": " \r\n ",
    "novels/chapter.md": scenario,
    "reports/audit.md": report,
    "test_runs/result.md": stage,
    "tmp/private.md": "excluded",
    "source_materials/reference.md": "excluded",
    "reports/.gitkeep": "",
    ...Object.fromEntries(Array.from({ length: 9 }, (_, index) => [`test_runs/sample-${index}.md`, "fixture"])),
  };
  const paths = Object.keys(files);
  for (const [index, [path, text]] of Object.entries(files).entries()) {
    const file = join(root, path);
    await mkdir(join(root, path.split("/")[0]!), { recursive: true });
    await writeFile(file, text);
    const mtime = new Date(Date.UTC(2026, 0, 1, 0, 0, index < 2 ? 2 : index));
    await utimes(file, mtime, mtime);
  }
  if (symlinkCapable) await symlink(join(root, paths[0]!), join(root, "workspace", "linked.md"), "file");
  const reference = await scanArtifacts(root);
  assert.equal(reference.length, 12);
  assert.deepEqual(await native(root, ["artifact", "list"]), reference);
  for (const entry of reference.slice(0, 7)) {
    const expected = await loadArtifactPreview(root, entry, { validate: true });
    assert.deepEqual(await native(root, ["artifact", "preview", entry.path, "--validate"]), expected);
    assert.deepEqual(await native(root, ["artifact", "validate", entry.path]), expected.validation ?? null);
  }
  for (const path of ["tmp/private.md", "source_materials/reference.md"]) {
    assert.match(await native(root, ["artifact", "preview", path], "artifact.preview_failed"), /workbench root/);
  }
}

try {
  await mkdir(config);
  await mkdir(bundle);
  await Promise.all([
    cp(resolve(repo, process.env.CARGO_TARGET_DIR ?? "target", "debug", executable), join(bundle, executable)),
    ...["assets", "host-assets", "harness-manifest.json"].map(name => cp(join(repo, name), join(bundle, name), { recursive: true })),
  ]);
  await writeFile(join(config, "providers.yaml"), [
    "default:", "  provider: fixture", "  model: offline", "providers:", "  fixture:",
    "    protocol: openai-chat-compatible", "    baseUrl: https://provider.test/v1",
    "    apiKeyEnv: SMOKE_PROVIDER_KEY", "    models:", "      - offline",
  ].join("\n"));
  await writeFile(join(config, ".env"), "SMOKE_PROVIDER_KEY=fixture-only\n");
  Object.assign(process.env, {
    VESICLE_CONFIG_DIR: config,
    VESICLE_PROVIDERS_FILE: join(config, "providers.yaml"),
    VESICLE_MCP_FILE: join(config, "mcp.yaml"),
    VESICLE_HOST_ASSETS_DIR: join(repo, "host-assets"),
    VESICLE_DISABLE_FILE_CHECKPOINTING: "0",
  });
  globalThis.fetch = (async (_input: unknown, init?: RequestInit) => {
    assert.equal(typeof init?.body, "string");
    return stub(JSON.parse(init?.body as string));
  }) as typeof fetch;

  await instructionLane();
  await initLane();
  await validatorLane();
  await loopLane();
  await artifactLane();
  console.log("Rust instruction tools, init, Agent Loop validation, and artifact workbench match the TypeScript fixtures.");
} finally {
  globalThis.fetch = originalFetch;
  process.env = originalEnv;
  await rm(temporary, { recursive: true, force: true });
}
