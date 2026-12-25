import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { cp, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
  type BudgetInputs,
  estimateRequestTokens,
  evaluateBudgetCheck,
  projectOccupancy,
  resolveAutoCompactActivation,
} from "../../../src/core/compact/context-budget";
import { selectReplacement } from "../../../src/core/compact/replacement-builder";
import { formatCompactSummary } from "../../../src/core/compact/summary-generator";
import { parseCompactCheckpoint } from "../../../src/core/session/compact-checkpoint";
import { segmentSession } from "../../../src/core/session/segmentation";
import { createSessionStore, loadSessionRecords, loadSessionSnapshot, projectSessionHistory } from "../../../src/core/session/store";
import { projectSessionTitle, projectSessionTitleGeneration, projectSessionTitleUsage, sanitizeSessionTitle } from "../../../src/core/session/title-projection";
import { deriveSessionActivations } from "../../../src/core/skills/activation-derivation";
import { latestTurnUsage, sumSessionUsage } from "../../../src/tui/telemetry";
import { executeProbe } from "./rust-probe-command";

const root = resolve(import.meta.dir, "../../..");
const temporary = await mkdtemp(join(tmpdir(), "vesicle-rust-compaction-"));
const executable = process.platform === "win32" ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const binary = join(temporary, "bundle", executable);
const env = { ...process.env, VESICLE_CONFIG_DIR: join(temporary, "config"), VESICLE_DISABLE_FILE_CHECKPOINTING: "1" };
const id = "fixture";
const prompt = "Draft the next beat.";
const summaryText = "<ANALYSIS>Internal scratch.</ANALYSIS>\n <SUMMARY>Carry forward the outline.</SUMMARY>";
const summary = formatCompactSummary(summaryText);
let scriptCount = 0;

type Snapshot = Awaited<ReturnType<typeof loadSessionSnapshot>>;
type Record = Snapshot["records"][number];
type LoopEvent = { type: string; phase?: string; result?: string; reason?: string; errorMessage?: string };

async function native(args: string[], expectedError?: string) {
  const result = await executeProbe(binary, args, undefined, env, root);
  assert(!result.timedOut, args.slice(0, 3).join(" "));
  assert.equal(result.exit, expectedError ? 1 : 0, result.stderr);
  if (expectedError) {
    assert.equal(result.stdout, "");
    const diagnostic = JSON.parse(result.stderr);
    assert.equal(diagnostic.error, expectedError);
    return diagnostic;
  }
  assert.equal(result.stderr, "");
  return JSON.parse(result.stdout);
}

const session = (command: string, project: string, args: string[] = [], error?: string) =>
  native(["session", command, project, id, ...args], error);

async function project(name: string) {
  const path = join(temporary, name);
  await mkdir(path);
  return path;
}

const kind = (record: Record) => record.metadata?.kind;
const checkpointRecord = (snapshot: Snapshot) => snapshot.records.filter(record => kind(record) === "compact-checkpoint-v1").at(-1);
const jsonShape = <T>(value: T): T => JSON.parse(JSON.stringify(value));

async function parity(path: string) {
  const snapshot = await loadSessionSnapshot(path, id, { synthesizeDanglingToolResults: false });
  assert.deepEqual(await session("snapshot", path), jsonShape(snapshot));
  return snapshot;
}

async function seed(path: string, turns: number, stamped: boolean) {
  const store = await createSessionStore(path, id);
  await store.append({ role: "system", content: "Fixture", metadata: { engine: "etl", providerId: "scripted", model: "fixture" } });
  const identity = (turn: number, round: number) => stamped ? { logicalTurnId: `t${turn}`, providerRoundId: `t${turn}-r${round}` } : {};
  for (let turn = 1; turn <= turns; turn++) {
    await store.append({ role: "user", content: `Prompt ${turn}`, metadata: identity(turn, 1) });
    if (turn === 1) {
      const toolCalls = [{ id: "call", name: "read_file", arguments: "{}" }];
      await store.append({ role: "assistant", content: "Reading.", metadata: { ...identity(turn, 1), toolCalls } });
      await store.append({ role: "tool", content: "Result.", metadata: { ...identity(turn, 1), toolCallId: "call", ok: true } });
    }
    await store.append({ role: "assistant", content: `Reply ${turn}`, metadata: identity(turn, turn === 1 ? 2 : 1) });
  }
  return store;
}

async function assertReplacement(path: string, before: Snapshot, nativeState?: object) {
  const selected = selectReplacement(before.records);
  assert(selected);
  const result = await session("compact", path, [
    "--engine", "etl", "--summary-text", summaryText,
    ...(nativeState ? ["--native-state-json", JSON.stringify(nativeState)] : []),
  ]);
  const updated = await parity(path);
  assert.deepEqual(result.snapshot, jsonShape(updated));
  assert.equal(result.summary, summary);
  const record = checkpointRecord(updated);
  assert(record);
  const checkpoint = parseCompactCheckpoint(record.metadata?.checkpoint);
  assert.equal(record.parentUuid, before.headUuid);
  assert.equal(checkpoint.sourceHeadUuid, selected.sourceHeadUuid);
  assert.deepEqual(checkpoint.summary, {
    text: summary, evictedLogicalTurnIds: selected.evictedLogicalTurnIds, evictedProviderRoundIds: selected.evictedProviderRoundIds,
  });
  assert.deepEqual(checkpoint.retained, {
    logicalTurnIds: selected.retainedLogicalTurnIds, providerRoundIds: selected.retainedProviderRoundIds,
  });
  assert.deepEqual(checkpoint.replacementMessages, jsonShape([
    { role: "user", kind: "compact-summary", content: `[conversation summary]\n${summary}` },
    ...projectSessionHistory(selected.retainedRecords).messages,
  ]));
  return { checkpoint, updated };
}

async function manualLane() {
  const path = await project("explicit");
  const store = await seed(path, 3, true);
  const frontier = await store.append({
    role: "user", content: "Active prompt", metadata: { logicalTurnId: "frontier", providerRoundId: "frontier-1" },
  });
  const open = await store.append({
    role: "assistant", content: "", metadata: { logicalTurnId: "frontier", providerRoundId: "frontier-1", toolCalls: [
      { id: "answered", name: "read_file", arguments: "{}" }, { id: "open", name: "read_file", arguments: "{}" },
    ] },
  });
  const oneAnswer = await store.append({
    role: "tool", content: "Only the first result.", metadata: { logicalTurnId: "frontier", providerRoundId: "frontier-1", toolCallId: "answered" },
  });
  const before = await parity(path);
  assert.deepEqual(await session("segment", path), jsonShape(segmentSession(before.records)));
  assert.equal(segmentSession(before.records).frontier?.rounds[0]?.complete, false);
  const prefix = await loadSessionSnapshot(path, id, { headUuid: frontier.parentUuid });
  assert(prefix.headUuid);
  assert.deepEqual(await session("segment", path, ["--head", prefix.headUuid]), jsonShape(segmentSession(prefix.records)));
  const nativeState = {
    version: 1, protocol: "openai-responses", providerId: "scripted", model: "fixture",
    endpointFingerprint: "offline-fixture", payload: { items: [{ type: "compaction", encrypted_content: "opaque" }] },
  };
  const first = await assertReplacement(path, before, nativeState);
  assert.deepEqual(first.checkpoint.nativeProjection, { sourceHeadUuid: before.headUuid, state: nativeState });
  assert(first.updated.messages.some(message => message.kind === "provider-native-checkpoint"));
  assert(first.checkpoint.replacementMessages.some(message => message.recordUuid === open.uuid));
  assert(first.checkpoint.replacementMessages.some(message => message.recordUuid === oneAnswer.uuid));
  await session("append", path, ["--expected-head", before.headUuid!, "--json", '{"role":"system","content":"stale"}'], "session.head_changed");
  assert.equal((await parity(path)).headUuid, first.updated.headUuid);

  await store.append({
    role: "tool", content: "Remaining result.", metadata: { logicalTurnId: "frontier", providerRoundId: "frontier-1", toolCallId: "open" },
  });
  await store.append({
    role: "assistant", content: "Finished.", metadata: { logicalTurnId: "frontier", providerRoundId: "frontier-2" },
  });
  const preMerge = await parity(path);
  const secondSelection = selectReplacement(preMerge.records);
  assert.equal(secondSelection?.previousSummary, summary);
  const second = await assertReplacement(path, preMerge, { version: 2 });
  assert.equal(second.checkpoint.nativeProjection, undefined);
  assert.equal(second.updated.messages.filter(message => message.kind === "compact-summary").length, 1);
  assert.equal(second.updated.messages.find(message => message.toolCallId === "answered")?.content, "Only the first result.");
  const point = second.updated.records.find(record => record.uuid === frontier.uuid);
  assert(point);
  const partial = await session("compact-from-point", path, [point.uuid, "--engine", "etl", "--summary-text", summaryText]);
  const branched = await parity(path);
  assert.equal(partial.prompt, point.content);
  assert.equal(partial.summary, summary);
  assert.equal(branched.records.at(-2)?.parentUuid, point.parentUuid);
  assert.deepEqual(branched.records.slice(-2).map(kind), ["compact-boundary", "compact-summary"]);
  assert(!branched.records.some(record => record.uuid === point.uuid));

  const legacy = await project("legacy-single-turn");
  await seed(legacy, 1, false);
  const legacyBefore = await parity(legacy);
  assert.deepEqual(await session("segment", legacy), jsonShape(segmentSession(legacyBefore.records)));
  const fallback = await assertReplacement(legacy, legacyBefore);
  assert.deepEqual(fallback.updated.messages.map(message => message.content), [`[conversation summary]\n${summary}`, "Reply 1"]);
  const unchanged = fallback.updated.headUuid;
  await session("compact", legacy, ["--engine", "etl", "--summary-text", summaryText], "compact.nothing_to_compact");
  assert.equal((await parity(legacy)).headUuid, unchanged);
}

async function ambiguousRoundsLane() {
  const path = await project("mixed-rounds");
  const store = await createSessionStore(path, id);
  const toolCalls = [{ id: "open", name: "read_file", arguments: "{}" }];
  await store.append({ role: "user", content: "Old prompt", metadata: { logicalTurnId: "t", providerRoundId: "r" } });
  await store.append({ role: "assistant", content: "Complete round.", metadata: { logicalTurnId: "t", providerRoundId: "r" } });
  await store.append({ role: "assistant", content: "Stamped assistant with unanswered call.", metadata: { logicalTurnId: "t", providerRoundId: "r", toolCalls } });
  const shared = await session("segment", path);
  assert.deepEqual(shared.frontier.rounds.map((round: { complete: boolean }) => round.complete), [false]);
  await store.append({ role: "tool", content: "Result.", metadata: { logicalTurnId: "t", providerRoundId: "r", toolCallId: "open" } });
  await store.append({ role: "assistant", content: "Unstamped assistant.", metadata: { logicalTurnId: "t", toolCalls: [{ ...toolCalls[0], id: "legacy" }] } });
  await store.append({ role: "user", content: "New frontier", metadata: { logicalTurnId: "frontier" } });
  const segmented = await session("segment", path);
  assert.deepEqual(segmented.turns[0].rounds.map((round: { complete: boolean }) => round.complete), [true, false]);
  assert.equal(segmented.frontier.records[0].content, "New frontier");
  await session("compact", path, ["--engine", "etl", "--summary-text", summaryText], "compact.nothing_to_compact");

  const cross = await project("cross-boundary-result");
  const other = await seed(cross, 2, true);
  await other.append({ role: "tool", content: "Later result for earlier call.", metadata: {
    logicalTurnId: "t2", providerRoundId: "t2-r1", toolCallId: "call",
  } });
  const before = await parity(cross);
  assert(selectReplacement(before.records), "the reference cut demonstrates the legacy ambiguity");
  await session("compact", cross, ["--engine", "etl", "--summary-text", summaryText], "compact.nothing_to_compact");
  assert.equal((await parity(cross)).headUuid, before.headUuid);
}

async function skillReattachLane() {
  const compactFlags = ["--engine", "etl", "--summary-text", summaryText];

  // 1. Real project Skill activates, compacts cleanly, and reattaches verbatim.
  const livePath = await project("active-skills-reattach");
  const skillBody = "Follow the live smoke procedure.\n";
  const liveHash = createHash("sha256").update(skillBody).digest("hex");
  await mkdir(join(livePath, ".agents", "skills", "live-skill"), { recursive: true });
  await writeFile(
    join(livePath, ".agents", "skills", "live-skill", "SKILL.md"),
    `---\nname: live-skill\ndescription: Smoke skill for compaction reattach.\n---\n${skillBody}`,
  );
  const liveStore = await seed(livePath, 2, true);
  await liveStore.append({
    role: "user",
    content: `[skill_activation name="live-skill" scope="project" hash="${liveHash}" status="activated"]\n${skillBody}[/skill_activation]`,
    metadata: { kind: "skill-activation", name: "live-skill", scope: "project", contentHash: liveHash },
  });
  await liveStore.append({ role: "user", content: "Prompt 3", metadata: { logicalTurnId: "t3", providerRoundId: "t3-r1" } });
  await liveStore.append({ role: "assistant", content: "Reply 3", metadata: { logicalTurnId: "t3", providerRoundId: "t3-r1" } });
  const liveBefore = await parity(livePath);
  assert.deepEqual(deriveSessionActivations(liveBefore.records), [{ name: "live-skill", contentHash: liveHash }]);

  const reattached = await session("compact", livePath, compactFlags);
  assert.equal(reattached.skillContextLoss, undefined);
  const liveAfter = await parity(livePath);
  const liveCheckpoint = parseCompactCheckpoint(checkpointRecord(liveAfter)?.metadata?.checkpoint);
  const reattachMessage = liveCheckpoint.replacementMessages.find(message => message.kind === "skill-activation-reattach");
  assert(reattachMessage, "compact checkpoint should embed skill-activation-reattach");
  assert.match(reattachMessage.content, new RegExp(`\\[skill_activation name="live-skill" scope="project" hash="${liveHash}" status="reattached"\\]`));
  assert(reattachMessage.content.includes("Follow the live smoke procedure."));
  assert.deepEqual(deriveSessionActivations(liveAfter.records), [{ name: "live-skill", contentHash: liveHash }]);

  // 2. Unresolvable active Skills report skill-context-lost and clear from TS derivation.
  const path = await project("active-skills-lost");
  const store = await seed(path, 3, true);
  const first = await assertReplacement(path, await parity(path));
  const hash = "a".repeat(64);
  const reattach = { role: "user", kind: "skill-activation-reattach",
    content: `[skill_activation name="retained" scope="project" hash="${hash}" status="reattached"]
Procedure.` };
  const sourceHeadUuid = first.updated.headUuid!;
  const checkpoint = parseCompactCheckpoint({
    ...first.checkpoint, sourceHeadUuid,
    replacementMessages: [first.checkpoint.replacementMessages[0], reattach, ...first.checkpoint.replacementMessages.slice(1)],
  });
  await store.appendIfHead(sourceHeadUuid, { role: "system", content: "", metadata: { kind: "compact-checkpoint-v1", checkpoint } });
  await store.append({ role: "user", content: "Activate.", metadata: { kind: "skill-activation", name: "user-skill", contentHash: hash } });
  await store.append({ role: "user", content: "Prompt 4", metadata: { logicalTurnId: "t4", providerRoundId: "t4-r1" } });
  await store.append({ role: "assistant", content: "", metadata: {
    logicalTurnId: "t4", providerRoundId: "t4-r1",
    toolCalls: [{ id: "act-call", name: "activate_skill", arguments: '{"name":"tool-skill"}' }],
  } });
  await store.append({ role: "tool", content: "Activated.", metadata: {
    logicalTurnId: "t4", providerRoundId: "t4-r1", toolCallId: "act-call", ok: true,
    skillEvent: { kind: "skill_activation", name: "tool-skill", contentHash: hash },
  } });
  await store.append({ role: "assistant", content: "Reply 4", metadata: { logicalTurnId: "t4", providerRoundId: "t4-r2" } });
  await store.append({ role: "user", content: "Prompt 5", metadata: { logicalTurnId: "t5", providerRoundId: "t5-r1" } });
  await store.append({ role: "assistant", content: "Reply 5", metadata: { logicalTurnId: "t5", providerRoundId: "t5-r1" } });
  const before = await parity(path);
  assert.deepEqual(deriveSessionActivations(before.records).map(entry => entry.name), ["retained", "user-skill", "tool-skill"]);

  const lostResult = await session("compact", path, compactFlags);
  assert.deepEqual(
    lostResult.skillContextLoss?.map((entry: { name: string }) => entry.name),
    ["retained", "user-skill", "tool-skill"],
  );
  const after = await parity(path);
  assert.equal(kind(after.records.at(-1)!), "skill-context-lost");
  assert.equal(deriveSessionActivations(after.records).length, 0);
  const pivot = await store.append({ role: "user", content: "New prompt" });
  await session("compact-from-point", path, [pivot.uuid, ...compactFlags]);
}

async function budgetLane() {
  const active: BudgetInputs = { config: { threshold: 0.75 }, limits: { contextWindow: 100, maxOutputTokens: 10 }, generation: { maxTokens: 20 } };
  const cases: BudgetInputs[] = [
    { config: undefined, limits: undefined, generation: undefined }, { ...active, config: {} }, { ...active, config: { enabled: false } }, { ...active, config: { threshold: 1 } },
    { ...active, limits: { contextWindow: 100.5 } }, { ...active, config: { threshold: 0.75, reserveOutputTokens: -1 } },
    { ...active, turnMaxTokens: 100 }, active, { ...active, turnMaxTokens: 35, estimatedNextRequestTokens: 65 },
    { ...active, turnMaxTokens: 35, estimatedNextRequestTokens: 66 },
    { ...active, turnMaxTokens: 35, config: { threshold: 0.75, reserveOutputTokens: 40 }, estimatedNextRequestTokens: 59 },
    { ...active, generation: undefined, estimatedNextRequestTokens: 75 }, { ...active, generation: undefined, limits: { contextWindow: 100 } },
    { ...active, lastContextInputTokens: 78, estimatedNextRequestTokens: 77 },
    { ...active, lastContextInputTokens: 78, estimatedNextRequestTokens: 79 },
    { ...active, lastContextInputTokens: 33, lastRequestObservation: { contextInputTokens: 70, estimatedRequestTokens: 650 }, estimatedNextRequestTokens: 661 },
    { ...active, lastRequestObservation: { contextInputTokens: 70, estimatedRequestTokens: 650 }, estimatedNextRequestTokens: 500 },
    { ...active, lastRequestObservation: { contextInputTokens: 70, estimatedRequestTokens: 650 } },
    { ...active, lastContextInputTokens: 74, lastRequestObservation: { contextInputTokens: 70, estimatedRequestTokens: -1 } },
  ];
  const systemPrompt = "System 中文";
  const tools = [{ type: "function", function: { name: "read", description: "📚", parameters: { type: "object" } } }];
  const messages = [{ content: "café✨", toolCalls: [{ arguments: '{"key":"值"}' }], images: [{ data: "ignored".repeat(12) }] }, { content: "回执" }];
  for (const budget of cases) {
    const actual = await native(["session", "budget-check", "--budget-json", JSON.stringify({ budget, messages, systemPrompt, tools })]);
    assert.deepEqual(actual, {
      activation: resolveAutoCompactActivation(budget), check: evaluateBudgetCheck(budget), occupancy: projectOccupancy(budget) ?? null,
      estimate: estimateRequestTokens(messages, systemPrompt, tools),
    });
  }
}

function reply(content: string, usage?: { [key: string]: number }) {
  return { response: { id: "reply", content, usage } };
}

async function scriptedLoop(args: string[], rounds: object[], auto?: object, expectedError?: string) {
  const script = join(temporary, `loop-${++scriptCount}.json`);
  await writeFile(script, JSON.stringify({ rounds }));
  const flags: string[] = [];
  if (auto) {
    const file = join(temporary, `compact-${scriptCount}.json`);
    await writeFile(file, JSON.stringify(auto));
    flags.push("--auto-compact-json", file);
  }
  return native(["loop", ...args, "--script", script, ...flags], expectedError);
}

function loop(path: string, rounds: object[], auto?: object, expectedError?: string, engine = "etl", extraFlags: string[] = []) {
  return scriptedLoop(["run", path, "--engine", engine, "--prompt", prompt, "--session", id, ...extraFlags], rounds, auto, expectedError);
}

async function autoHistory(name: string) {
  const path = await project(name);
  await loop(path, [reply("x".repeat(12000))], { limits: {} });
  const first = await parity(path);
  const base = first.records.at(-1)?.metadata?.requestEstimateTokens;
  assert.equal(typeof base, "number");
  await loop(path, [reply("Keep this recent reply.", { contextInputTokens: 500, inputTokens: 400, outputTokens: 12, cacheReadInputTokens: 40 })]);
  return { path, base: Number(base) };
}

function autoLimits(window: number, soft: number, script: object = { summaryText }) {
  return { limits: { contextWindow: window, autoCompact: { threshold: (soft + 0.25) / window } }, ...script };
}

async function seedBackgroundTask(path: string) {
  const { plan } = await native(["process", "plan", "--command", "echo fixture", "--background"]);
  const taskDirectory = join(path, ".vesicle", "processes");
  await mkdir(taskDirectory, { recursive: true });
  const output = "x".repeat(8000);
  const task = {
    taskId: "shell-1", parentSessionId: id, parentToolCallId: "background-call", plan,
    status: "completed", notified: false, exitCode: 0, durationMs: 1,
    startedAt: "2026-01-01T00:00:00Z", updatedAt: "2026-01-01T00:00:00Z",
    stdout: output, stderr: "", stdoutTail: output, stderrTail: "",
    stdoutBytes: output.length, stderrBytes: 0, stdoutTruncated: false, stderrTruncated: false,
  };
  await writeFile(join(taskDirectory, "shell-1.json"), JSON.stringify(task));
}

async function automaticLane() {
  const pre = await autoHistory("auto-pre");
  const soft = autoLimits(pre.base + 10000, pre.base + 3500);
  const result = await loop(pre.path, [reply("Third reply.", { contextInputTokens: 650, outputTokens: 16 })], soft);
  const preEvents: LoopEvent[] = result.events;
  assert.equal(preEvents.find(event => event.type === "compact_completed")?.phase, "pre-turn");
  const compacted = await parity(pre.path);
  const checkpoint = checkpointRecord(compacted);
  assert(checkpoint);
  assert.equal(compacted.records.at(-2)?.parentUuid, checkpoint.uuid);
  const installed = parseCompactCheckpoint(checkpoint.metadata?.checkpoint);
  assert.equal(installed.reason, "soft-threshold");
  assert.equal(installed.accounting.beforeSource, "estimated");
  assert(Number(compacted.records.at(-1)?.metadata?.requestEstimateTokens) > 0);

  for (const mode of ["hard", "cancel", "soft-failed", "nonreducing", "ceiling"] as const) {
    const { path, base } = await autoHistory(mode);
    const old = await parity(path);
    const oldRecords = await loadSessionRecords(path, id);
    const config = mode === "hard"
      ? autoLimits(base + 1000, base + 500, { failure: "summary unavailable" })
      : mode === "ceiling"
        ? autoLimits(base - 1, base - 100, { summaryText })
        : autoLimits(base + 10000, base + 3500, mode === "cancel" ? { cancelled: true }
          : mode === "nonreducing" ? { summaryText: "z".repeat(14000) } : { failure: "summary unavailable" });
    const continues = mode === "soft-failed" || mode === "nonreducing";
    const outcome = await loop(path, continues ? [reply("Still sendable.")] : [], config,
      continues ? undefined : mode === "cancel" ? "compact.cancelled" : "loop.compact_blocked");
    const events: LoopEvent[] = outcome.events;
    const attempt = events.find(event => event.type === (mode === "cancel" ? "compact_cancelled" : "compact_failed"));
    assert.equal(attempt?.phase, "pre-turn");
    if (mode === "nonreducing") assert.match(attempt?.errorMessage ?? "", /did not reduce/);
    if (mode === "ceiling") assert.match(attempt?.errorMessage ?? "", /below the hard ceiling/);
    const fresh = await parity(path);
    assert.equal(checkpointRecord(fresh), undefined);
    if (continues) {
      assert.equal(events.filter(event => event.type === "provider_request").length, 1);
      assert.equal(fresh.records.at(-2)?.parentUuid, old.headUuid);
    } else {
      assert.equal(events.some(event => event.type === "provider_request"), false);
      assert.equal(fresh.headUuid, old.headUuid);
      assert.deepEqual(await loadSessionRecords(path, id), oldRecords, "pre-turn failure added no records");
    }
  }

  const mid = await autoHistory("auto-mid-soft");
  const call = { id: "large-call", name: "fixture-unavailable", arguments: JSON.stringify({ note: "b".repeat(4000) }) };
  const round = { response: { id: "tool-round", content: "Try the tool.", toolCalls: [call], usage: { contextInputTokens: mid.base + 5900 } } };
  const midResult = await loop(mid.path, [round, reply("Continued.")], autoLimits(mid.base + 11000, mid.base + 6800));
  const midEvents: LoopEvent[] = midResult.events;
  const completion = midEvents.findIndex(event => event.type === "compact_completed" && event.phase === "mid-turn");
  assert(completion > midEvents.findIndex(event => event.type === "tool_result"));
  assert.equal(midEvents[completion]?.reason, "soft-threshold");
  assert(midEvents.slice(completion + 1).some(event => event.type === "provider_request"));
  const midSnapshot = await parity(mid.path);
  assert.equal(midSnapshot.messages.find(message => message.toolCallId === call.id)?.role, "tool");
  assert(midSnapshot.messages.some(message => message.toolCalls?.some(tool => tool.id === call.id)));

  const exact = await project("exact-send");
  await loop(exact, [reply("First reply.")], { limits: {} });
  const exactBefore = await parity(exact);
  const exactBase = Number(exactBefore.records.at(-1)?.metadata?.requestEstimateTokens);
  await seedBackgroundTask(exact);
  const exactResult = await loop(exact, [], autoLimits(exactBase + 1000, exactBase + 500), "loop.compact_blocked", "etl", ["--real-shell"]);
  assert.equal(exactResult.phase, "mid-turn");
  const exactEvents: LoopEvent[] = exactResult.events;
  assert.deepEqual(exactEvents.filter(event => event.type === "compact_check").map(event => [event.phase, event.result]),
    [["pre-turn", "below"], ["mid-turn", "hard-ceiling"]]);
  assert(!exactEvents.some(event => event.type === "provider_request"));
  const blocked = await parity(exact);
  assert.deepEqual(blocked.records.slice(-2).map(kind), ["background-process-results", "compact-blocked"]);
  assert.equal(blocked.records.filter(record => record.role === "user").length, 2);
  assert.equal(checkpointRecord(blocked), undefined);
  assert.equal((await native(["process", "list", exact, id]))[0]?.notified, false);

  const reload = await autoHistory("exact-send-reload");
  await seedBackgroundTask(reload.path);
  const replay = await loop(reload.path, [reply("Send the compacted request.")],
    autoLimits(reload.base + 8000, reload.base + 7500), undefined, "etl", ["--real-shell"]);
  const replayEvents: LoopEvent[] = replay.events;
  const installedAt = replayEvents.findIndex(event => event.type === "compact_completed");
  assert.equal(replayEvents[installedAt]?.reason, "hard-ceiling");
  assert.deepEqual(replayEvents.slice(installedAt + 1, installedAt + 3).map(event => [event.type, event.result]),
    [["compact_check", "below"], ["provider_request", undefined]]);

  const blockedMid = await autoHistory("mid-hard-after-tool");
  const midHard = await loop(blockedMid.path, [{ response: {
    ...round.response, usage: { contextInputTokens: blockedMid.base + 15000 },
  } }], autoLimits(blockedMid.base + 11000, blockedMid.base + 6800, { failure: "unavailable" }));
  assert.equal(midHard.result.kind, "complete");
  assert.equal(midHard.result.response.id, "tool-round");
  assert.equal(midHard.result.assistantRecordUuid, null);
  assert.equal(midHard.events.filter((event: LoopEvent) => event.type === "provider_request").length, 1);
  const stopped = await parity(blockedMid.path);
  assert.equal(kind(stopped.records.at(-1)!), "compact-blocked");
  assert.equal(stopped.messages.find(message => message.toolCallId === call.id)?.role, "tool");

  const stage = await project("stage");
  for (let index = 0; index < 2; index++) {
    const response = await loop(stage, [reply("Stage reply.")], autoLimits(200, 150, { failure: "must not compact" }), undefined, "stage");
    assert(!response.events.some((event: LoopEvent) => event.type.startsWith("compact_")));
  }
  assert.equal(checkpointRecord(await parity(stage)), undefined);

  const pending = await project("pending");
  const gate = { id: "g", name: "request_confirmation", arguments: JSON.stringify({ gate: "blueprint-confirmation", summary: "Review." }) };
  const paused = await loop(pending, [{ response: {
    id: "gate", content: "", toolCalls: [gate], usage: { contextInputTokens: 100000 },
  } }], { limits: {} });
  assert.equal(paused.result.kind, "needs_user");
  const pendingBefore = await parity(pending);
  await session("compact", pending, ["--engine", "etl", "--summary-text", summaryText], "compact.failed");
  const deferred = await loop(pending, [], soft, "loop.pending_interaction");
  assert.equal(deferred.events.find((event: LoopEvent) => event.type === "compact_deferred")?.phase, "pre-turn");
  assert.equal((await parity(pending)).headUuid, pendingBefore.headUuid);

  const pausedEstimate = Number(pendingBefore.records.find(record => record.role === "assistant")?.metadata?.requestEstimateTokens);
  const continued = await scriptedLoop(["resolve-gate", pending, id, "--tool-call-id", "g", "--decision", "confirm"],
    [], autoLimits(pausedEstimate + 1000, pausedEstimate + 900), "loop.compact_blocked");
  assert.deepEqual(continued.events.filter((event: LoopEvent) => event.type === "compact_check")
    .map((event: LoopEvent) => [event.phase, event.result]), [["mid-turn", "hard-ceiling"]]);
  assert(!continued.events.some((event: LoopEvent) => event.type === "provider_request"));
  assert.equal(kind((await parity(pending)).records.at(-1)!), "compact-blocked");

  const regenerate = await project("regenerate-guard");
  await loop(regenerate, [reply("Work to regenerate.")]);
  const original = await parity(regenerate);
  const user = original.records.find(record => record.role === "user")!;
  const regenerated = await scriptedLoop(["regenerate", regenerate, id, user.uuid],
    [], autoLimits(200, 150), "loop.compact_blocked");
  assert.deepEqual(regenerated.events.filter((event: LoopEvent) => event.type === "compact_check")
    .map((event: LoopEvent) => [event.phase, event.result]), [["mid-turn", "hard-ceiling"]]);
  assert(!regenerated.events.some((event: LoopEvent) => event.type === "provider_request"));
  assert((await loadSessionRecords(regenerate, id)).some(record => kind(record) === "compact-blocked"));

  const statusBefore = await parity(pre.path);
  const limits = { contextWindow: 90000, maxOutputTokens: 1200, autoCompact: { threshold: 0.8 } };
  const telemetry = await session("context-status", pre.path, ["--limits-json", JSON.stringify({ limits })]);
  assert.deepEqual(telemetry, {
    provider: "scripted", model: "fixture", contextWindow: limits.contextWindow, lastContextInputTokens: 650,
    activation: resolveAutoCompactActivation({ config: limits.autoCompact, limits, generation: undefined }),
    strategy: "portable-summary", degraded: false, deferred: false,
    turnUsage: latestTurnUsage(statusBefore.messages), sessionUsage: sumSessionUsage(statusBefore.messages, statusBefore.auxiliaryUsage),
  });
  assert.equal((await session("context-status", pending, ["--limits-json", JSON.stringify(limits)])).deferred, false);
  assert.equal((await session("context-status", exact, ["--limits-json", JSON.stringify(limits)])).degraded, true);
}

async function checkpointObservationLane() {
  const path = await project("checkpoint-observation");
  await loop(path, [reply("x".repeat(12000))], { limits: {} });
  const base = Number((await parity(path)).records.at(-1)?.metadata?.requestEstimateTokens);
  await loop(path, [reply("Recent", { contextInputTokens: base - 1000 })], { limits: {} });
  const before = await parity(path);
  const failed = await scriptedLoop(["run", path, "--engine", "etl", "--prompt", "C".repeat(5000), "--session", id],
    [], autoLimits(base + 200, base), "loop.compact_blocked");
  assert.equal(failed.phase, "pre-turn");
  assert.match(failed.message, /below the hard ceiling/);
  assert.deepEqual((await parity(path)).records, before.records);

  await loop(path, [reply("Large provider observation.", { contextInputTokens: base + 30000 })], { limits: {} });
  await loop(path, [reply("Newest reply has no usage.")]);
  await session("compact", path, ["--engine", "etl", "--summary-text", summaryText]);
  const limits = autoLimits(base + 1500, base + 900).limits;
  const telemetry = await session("context-status", path, ["--limits-json", JSON.stringify(limits)]);
  assert.equal(telemetry.lastContextInputTokens, undefined);
  assert.equal(telemetry.degraded, true);
  const result = await loop(path, [reply("A fresh observation.", { inputTokens: 650 })], { limits, summaryText });
  assert.deepEqual(result.events.filter((event: LoopEvent) => event.type === "compact_check")
    .map((event: LoopEvent) => [event.phase, event.result]), [["pre-turn", "below"], ["mid-turn", "below"]]);
  assert.equal((await session("context-status", path, ["--limits-json", JSON.stringify(limits)])).lastContextInputTokens, 650);
}

type Claim = { claimUntil: string; attempts: number; firstUserUuid: string; firstAssistantUuid: string };
const title = (action: string, path: string, ...args: string[]) => native(["session", "title", action, path, id, ...args]);
const claim = (path: string, time: number): Promise<Claim | null> => title("claim", path, "--now-ms", String(time));
const complete = (path: string, claim: Claim, outcome: object, action = "complete") =>
  title(action, path, "--claim-until", claim.claimUntil, "--expected-attempts", String(claim.attempts), "--outcome-json", JSON.stringify(outcome));
const retryable = { kind: "failure", failureClass: "network", retryable: true };

async function titleParity(path: string) {
  const records = await loadSessionRecords(path, id);
  const state = await title("state", path);
  assert.deepEqual(state, {
    title: projectSessionTitle(records) ?? null,
    generation: projectSessionTitleGeneration(records),
    auxiliaryUsage: projectSessionTitleUsage(records),
  });
  const snapshot = await parity(path);
  assert.deepEqual(snapshot.title, state.title ?? undefined);
  assert.deepEqual(snapshot.auxiliaryUsage ?? [], state.auxiliaryUsage);
  return state;
}

async function titleLane() {
  const path = await project("titles");
  await seed(path, 1, true);
  const before = await parity(path);
  const now = Date.now();
  const claims = await Promise.all([claim(path, now), claim(path, now)]);
  assert.equal(claims.filter(Boolean).length, 1);
  const first = claims.find(value => value !== null)!;
  assert.equal(first.firstUserUuid, before.records.find(record => record.role === "user")?.uuid);
  assert.equal(first.firstAssistantUuid, before.records.at(-1)?.uuid, "first tool call is not a title candidate");
  assert.equal(first.claimUntil, new Date(now + 600000).toISOString());
  assert.equal(await claim(path, now + 599999), null);

  assert.deepEqual(await complete(path, first, retryable), { completed: true });
  let state = await titleParity(path);
  const lastAttempt = Date.parse(state.generation.lastAttemptAt!);
  assert.equal(state.generation.attempts, 1);
  assert.equal(await claim(path, lastAttempt + 299999), null);
  const second = await claim(path, lastAttempt + 300000);
  assert(second);
  assert.equal(second.attempts, 1);
  assert.deepEqual(await complete(path, second, retryable, "record"), { completed: true });
  state = await titleParity(path);
  const third = await claim(path, Date.parse(state.generation.lastAttemptAt!) + 300000);
  assert(third);
  assert.deepEqual(await complete(path, third, retryable), { completed: true });
  state = await titleParity(path);
  assert.equal(state.generation.attempts, 3);
  assert.equal(state.generation.settled, true);
  assert.equal(await claim(path, now + 3600000), null);

  await title("reset", path);
  const resetTime = now + 7200000;
  const old = await claim(path, resetTime);
  assert(old);
  assert.equal(await claim(path, resetTime + 599999), null);
  const expired = await claim(path, resetTime + 600000);
  assert(expired);
  assert.deepEqual(await complete(path, old, { kind: "success", title: "Expired" }), { completed: false });
  assert.deepEqual(await complete(path, expired, { kind: "cancelled" }), { completed: false });
  assert.equal((await titleParity(path)).generation.attempts, 0);
  await title("reset", path);
  const replacement = await claim(path, resetTime + 600000);
  assert(replacement);
  assert.notEqual(replacement.claimUntil, expired.claimUntil);
  assert.deepEqual(await complete(path, expired, { kind: "success", title: "Stale" }), { completed: false });
  const raw = `「  A\t clean\u202e title  ${"界🙂".repeat(25)} 」`;
  assert.deepEqual(await complete(path, replacement, { kind: "success", title: raw, usage: {
    inputTokens: 12, outputTokens: 5, totalTokens: 17, effectiveTokens: 1000000001, reasoningTokens: -1, contextInputTokens: 25,
  } }), { completed: true });
  state = await titleParity(path);
  assert.equal(state.title?.title, sanitizeSessionTitle(raw));
  assert.equal(state.generation.retryable, false);
  assert.equal(state.generation.settled, true);
  assert.deepEqual(state.auxiliaryUsage, [{ inputTokens: 12, outputTokens: 5, totalTokens: 17 }]);

  await title("reset", path);
  const nonRetry = await claim(path, now + 14000000);
  assert(nonRetry);
  assert.deepEqual(await complete(path, nonRetry, { kind: "failure", failureClass: "auth", retryable: false }), { completed: true });
  state = await titleParity(path);
  assert.equal(state.generation.settled, true);
  assert.equal(state.generation.failureClass, "auth");
  await title("reset", path);
  const pending = await claim(path, now + 15000000);
  assert(pending);
  const manual = " ‘  Manual  café\u200b\u061c  ’ ";
  await native(["session", "title", "set", path, id, "--title", "Bypass claim", "--source", "generated"], "compact.invalid_arguments");
  await title("set", path, "--title", manual);
  assert.deepEqual(await complete(path, pending, { kind: "success", title: "Should lose" }), { completed: false });
  await title("reset", path);
  assert.equal(await claim(path, now + 16000000), null);
  state = await titleParity(path);
  assert.equal(state.title?.title, sanitizeSessionTitle(manual));
  assert.equal(state.title?.source, "user");
  assert.deepEqual(state.generation, { attempts: 0, settled: false });
}

try {
  await mkdir(join(temporary, "bundle"));
  await Promise.all([
    cp(resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", executable), binary),
    ...["harness-manifest.json", "assets", "host-assets"].map(name => cp(join(root, name), join(temporary, "bundle", name), { recursive: true })),
  ]);
  await budgetLane();
  await manualLane();
  await ambiguousRoundsLane();
  await skillReattachLane();
  await automaticLane();
  await checkpointObservationLane();
  await titleLane();
  console.log("Rust session segmentation, compaction, context telemetry, and title state match TypeScript.");
} finally {
  await rm(temporary, { recursive: true, force: true });
}
