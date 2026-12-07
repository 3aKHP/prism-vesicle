import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { cp, mkdir, mkdtemp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { findCandidatePostState } from "../../../src/core/checkpoints/candidate-files";
import { findLatestSelection } from "../../../src/core/session/selection";
import { loadSessionRecords, loadSessionSnapshot } from "../../../src/core/session/store";
import { validateToolCallArguments } from "../../../src/core/tools/arguments";
import { executionPlanHash } from "../../../src/core/tools/shell";
import type { ToolCall } from "../../../src/core/tools/types";
import { executeProbe } from "./rust-probe-command";

const root = resolve(import.meta.dir, "../../..");
const temporary = await mkdtemp(join(tmpdir(), "vesicle-rust-agent-loop-"));
const executable = process.platform === "win32" ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const binary = join(temporary, "bundle", executable);
const env = { ...process.env, VESICLE_CONFIG_DIR: join(temporary, "config"), VESICLE_DISABLE_FILE_CHECKPOINTING: "0" };
const session = "fixture";
const logicalId = /^turn_[\da-f-]{36}$/;
const roundId = /^round_[\da-f-]{36}$/;
const story = "workspace/story.txt";
const requestId = (id: string) => ["--request-id", id];
const callId = (id: string) => ["--tool-call-id", id];
const permissionMode = (mode: string) => ["--permission-mode", mode];
const projects: string[] = [];
let scriptNumber = 0;

type Snapshot = Awaited<ReturnType<typeof loadSessionSnapshot>>;
type Record = Snapshot["records"][number];
type ScriptOptions = { error?: string; shellExecutablePath?: string };

function call(id: string, name: string, args: object | string): ToolCall {
  return { id, name, arguments: typeof args === "string" ? args : JSON.stringify(args) };
}

const write = (id: string, content: string, path = story) => call(id, "write_file", { path, content });
const read = (id: string) => call(id, "read_file", { path: story });
const shell = (id: string) => call(id, "shell_exec", { command: "  fixture shell request  ", timeoutMs: 42, runInBackground: true });
const gate = (id: string, name = "blueprint-confirmation") => call(id, "request_confirmation", {
  gate: name, summary: "Review the outline.", options: [{ label: "Rework", decision: "revise" }],
});
const question = (id: string) => call(id, "ask_user_question", {
  header: "Scope", question: "Which direction?",
  options: [{ label: "Narrow", description: "Focus on the scene." }, { label: "Broad", description: "Cover the chapter." }],
});
const engineSwitch = (id: string, targetEngine = "runtime") => call(id, "request_engine_switch", {
  targetEngine, reason: "Continue the scene.", handoffSummary: "Preserve café continuity.", recommendedNextAction: "Open the next beat.",
});
const response = (id: string, content: string, ...toolCalls: ToolCall[]) => ({ id, content, toolCalls });
const round = (id: string, ...calls: ToolCall[]) => ({ response: response(id, "", ...calls) });
const reply = (content = "Done.") => ({ response: response("complete", content) });
const start = (attempt: number) => ({ type: "attempt_started", attempt });
const candidate = (attempt: number, toolCall: ToolCall) => ({ type: "tool_call_candidate", attempt, toolCall });
const discard = (attempt: number) => ({ type: "attempt_discarded", attempt });
const complete = (attempt: number, ...calls: ToolCall[]) => ({ type: "complete", attempt, response: response("terminal", "", ...calls) });

async function native(args: string[], error?: string) {
  const result = await executeProbe(binary, args, undefined, env, root);
  assert(!result.timedOut, args.slice(0, 2).join(" "));
  assert.equal(result.exit, error ? 1 : 0, result.stderr);
  if (error) {
    assert.equal(result.stdout, "");
    assert.equal(JSON.parse(result.stderr).error, error, result.stderr);
    return;
  }
  assert.equal(result.stderr, "");
  return JSON.parse(result.stdout);
}

async function project(name: string, content?: string) {
  const path = join(temporary, name);
  await mkdir(path);
  projects.push(path);
  if (content !== undefined) {
    await mkdir(join(path, "workspace"));
    await writeFile(join(path, story), content);
  }
  return path;
}

async function scripted(action: string, path: string, rounds: unknown[], args: string[], options: ScriptOptions = {}) {
  const script = join(temporary, `script-${++scriptNumber}.json`);
  await writeFile(script, JSON.stringify({ rounds, shellExecutablePath: options.shellExecutablePath }));
  return native(["loop", action, path, ...args, "--script", script], options.error);
}

function run(path: string, rounds: unknown[], flags: string[] = [], options?: ScriptOptions) {
  return scripted("run", path, rounds, ["--engine", "etl", "--prompt", "Draft the scene.", "--session", session, ...flags], options);
}

function resume(action: string, path: string, rounds: unknown[], flags: string[] = [], options?: ScriptOptions) {
  return scripted(action, path, rounds, [session, ...flags], options);
}

async function parity(path: string, id = session, synthesize = false): Promise<Snapshot> {
  const snapshot = await loadSessionSnapshot(path, id, { synthesizeDanglingToolResults: synthesize });
  assert.deepEqual(
    await native(["session", "snapshot", path, id, ...(synthesize ? ["--synthesize-dangling"] : [])]),
    JSON.parse(JSON.stringify(snapshot)),
    `${path} projection`,
  );
  return snapshot;
}

const kind = (record: Record) => record.metadata?.kind;
const tools = (snapshot: Snapshot) => snapshot.records.filter(record => record.role === "tool");
const assistants = (snapshot: Snapshot) => snapshot.records.filter(record => record.role === "assistant");
const matching = (snapshot: Snapshot, value: string) => snapshot.records.filter(record => kind(record) === value);
const resultText = (record: Record): string => JSON.parse(record.content).result;
const identity = (record: Record) => [record.metadata?.logicalTurnId, record.metadata?.providerRoundId];
const assertAbsent = (path: string, relative = story) => assert.rejects(readFile(join(path, relative)), { code: "ENOENT" });

function checkSystemRecord(record: Record, content: string, metadata: object) {
  const { uuid, ts, parentUuid, ...body } = record;
  assert.match(uuid, /^[\da-f-]{36}$/);
  assert.match(parentUuid ?? "", /^[\da-f-]{36}$/);
  assert.equal(new Date(ts).toISOString(), ts);
  assert.deepEqual(body, { sessionId: session, role: "system", content, metadata });
}

function checkToolPairs(events: { type: string; callId?: string }[], expected: string[]) {
  assert.deepEqual(events.filter(event => event.type === "tool_call" || event.type === "tool_result")
    .map(event => [event.type, event.callId]), expected.flatMap(id => [["tool_call", id], ["tool_result", id]]));
}

function checkContinuation(snapshot: Snapshot, callId: string, expectedTurn: string, expectedRound: string) {
  const result = tools(snapshot).find(record => record.metadata?.toolCallId === callId);
  assert(result);
  assert.deepEqual(identity(result), [expectedTurn, expectedRound]);
  const assistant = assistants(snapshot).at(-1)!;
  assert.equal(assistant.metadata?.logicalTurnId, expectedTurn);
  assert.match(String(assistant.metadata?.providerRoundId), roundId);
  assert.notEqual(assistant.metadata?.providerRoundId, expectedRound);
  return result;
}

async function fileLane() {
  const path = await project("file-rounds", "old\n");
  const details = {
    usage: { inputTokens: 14, outputTokens: 5 },
    thinkingBlocks: [{ type: "thinking", thinking: "Check the file." }],
    webSearch: { provider: "fixture", queries: ["scene plan"] },
  };
  const outcome = await run(path, [
    round("write", write("w", "new café\n")), round("read", read("r")),
    { response: { ...response("complete", "Finished."), ...details } },
  ]);
  assert.deepEqual(outcome.events.at(-1), { type: "assistant_response", content: "Finished.", toolCalls: [], ...details });
  assert.equal(outcome.result.kind, "complete");
  const events: { type: string; callId?: string; providerRoundId?: string }[] = outcome.events;
  assert.deepEqual(events.map(event => event.type), [
    "provider_request", "assistant_response", "tool_call", "tool_result",
    "provider_request", "assistant_response", "tool_call", "tool_result",
    "provider_request", "assistant_response",
  ]);
  assert.deepEqual(events.filter(event => event.type === "tool_result").map(event => event.callId), ["w", "r"]);
  assert.equal(await readFile(join(path, story), "utf8"), "new café\n");
  const snapshot = await parity(path);
  assert.deepEqual(snapshot.messages.map(message => message.role), ["user", "assistant", "tool", "assistant", "tool", "assistant"]);
  assert.match(resultText(tools(snapshot)[1]!), /new café/);
  const user = snapshot.records.find(record => record.role === "user")!;
  const [turn, firstRound] = identity(user);
  assert.match(String(turn), logicalId);
  assert.match(String(firstRound), roundId);
  assert.deepEqual(identity(assistants(snapshot)[0]!), [turn, firstRound]);
  assert.deepEqual(identity(tools(snapshot)[0]!), [turn, firstRound]);
  assert.deepEqual(events.filter(event => event.type === "provider_request").map(event => event.providerRoundId),
    assistants(snapshot).map(record => record.metadata?.providerRoundId));
  const captured = matching(snapshot, "file-history-snapshot").at(-1)!;
  assert.equal(captured.metadata?.messageId, user.uuid);
  const capturedSnapshot = captured.metadata?.snapshot as { files: { [key: string]: { backup?: string } } } | undefined;
  const oldHash = createHash("sha256").update("old\n").digest("hex");
  assert.equal(capturedSnapshot?.files[story]?.backup, oldHash);
  assert.equal(await readFile(join(path, ".vesicle", "file-history", session, "backups", oldHash), "utf8"), "old\n");
}

async function barrierLane() {
  const proposed = write("provisional", "should never appear");
  for (const [name, terminal] of [
    ["discard", { events: [start(1), candidate(1, proposed), discard(1)] }],
    ["disconnect", { events: [start(1), candidate(1, proposed)] }],
    ["mismatch", { events: [start(1), candidate(1, proposed), complete(1, write("provisional", "changed"))] }],
    ["duplicate-complete", round("duplicate", proposed, proposed)],
    ["duplicate-stream", { events: [start(1), complete(1, proposed, proposed)] }],
  ] as const) {
    const path = await project(name);
    await run(path, [terminal], [], { error: "loop.provider_failed" });
    const snapshot = await parity(path);
    assert.equal(assistants(snapshot).length, 0);
    assert.equal(tools(snapshot).length, 0);
    assert.equal(snapshot.messages.length, 0);
    checkSystemRecord(matching(snapshot, "failed-turn")[0]!, "", { kind: "failed-turn" });
    await assertAbsent(path);
  }
  const path = await project("clean-retry");
  const committed = write("retry", "committed", story);
  await run(path, [{ events: [
    start(1), candidate(1, write("discarded", "wrong", "workspace/discarded.txt")), discard(1),
    start(2), candidate(2, committed), complete(2, committed),
  ] }, reply()]);
  const snapshot = await parity(path);
  assert.deepEqual(tools(snapshot).map(record => record.metadata?.toolCallId), ["retry"]);
  assert.deepEqual(assistants(snapshot).flatMap(record => (record.metadata?.toolCalls as ToolCall[] | undefined) ?? []).map(tool => tool.id), ["retry"]);
  assert.equal(await readFile(join(path, story), "utf8"), "committed");
  await assertAbsent(path, "workspace/discarded.txt");
}

async function permissionLane() {
  const path = await project("manual", "baseline");
  const { result: paused, events } = await run(path, [round("batch", read("observe"), write("mutate", "allowed"), question("redirect"))], permissionMode("MANUAL"));
  checkToolPairs(events, []);
  assert.equal(paused.kind, "needs_permission");
  assert.equal(paused.request.permissionClass, "observe");
  assert.deepEqual(paused.remainingToolCalls.map((tool: ToolCall) => tool.id), ["mutate"]);
  let snapshot = await parity(path);
  assert.equal(snapshot.permissionMode, "MANUAL");
  assert.deepEqual(snapshot.pendingPermission, paused.request);
  assert.equal(snapshot.pendingUserQuestion, undefined);
  assert.equal(tools(snapshot)[0]?.metadata?.reason, "permission-pending-redirect");
  assert.equal(await readFile(join(path, story), "utf8"), "baseline");
  const next = (await resume("resolve-permission", path, [], [...requestId(paused.request.id), "--decision", "reject", "--feedback", "Use a summary."])).result;
  assert.equal(next.request.permissionClass, "mutate");
  snapshot = await parity(path);
  assert.deepEqual(snapshot.pendingPermission, next.request);
  const allow = ["--decision", "allow_once"];
  await resume("resolve-permission", path, [], allow, { error: "loop.invalid_arguments" });
  await resume("resolve-permission", path, [], [...requestId(paused.request.id), ...allow], { error: "loop.invalid_permission_request" });
  assert.equal((await parity(path)).headUuid, snapshot.headUuid);
  assert.equal(await readFile(join(path, story), "utf8"), "baseline");
  const finished = (await resume("resolve-permission", path, [reply()], [...requestId(next.request.id), ...allow])).result;
  assert.equal(finished.kind, "complete");
  snapshot = await parity(path);
  assert.equal(snapshot.pendingPermission, undefined);
  assert.equal(await readFile(join(path, story), "utf8"), "allowed");
  assert.match(resultText(checkContinuation(snapshot, "observe", paused.logicalTurnId, paused.providerRoundId)), /Use a summary/);
  assert.equal(checkContinuation(snapshot, "mutate", paused.logicalTurnId, paused.providerRoundId).metadata?.decisionSource, "user");
  assert.deepEqual(matching(snapshot, "permission-resolution").map(identity), Array.from({ length: 2 }, () => [paused.logicalTurnId, paused.providerRoundId]));
  const previousHead = snapshot.headUuid;
  await resume("resolve-permission", path, [], [...requestId(next.request.id), ...allow], { error: "loop.no_pending_permission" });
  assert.equal((await parity(path)).headUuid, previousHead);

  // A fork can make the old request appear pending in the selected branch.
  // Its physical resolution record must still prevent a second execution.
  const oldRequest = matching(snapshot, "permission-request")[0]!;
  await native(["session", "append", path, session, "--parent", oldRequest.uuid, "--json",
    JSON.stringify({ role: "system", content: "Revisit the pending branch." })]);
  assert.equal((await parity(path)).pendingPermission?.id, paused.request.id);
  await resume("resolve-permission", path, [reply()], [...requestId(paused.request.id), ...allow], { error: "loop.invalid_permission_request" });
  assert.equal(await readFile(join(path, story), "utf8"), "allowed");

  const inertia = await project("inertia", "inspect first");
  const decision = (await run(inertia, [round("batch", read("observe"), write("mutate", "hold"))], permissionMode("INERTIA"))).result;
  assert.equal(decision.request.toolCallId, "mutate");
  const observed = await parity(inertia);
  assert.equal(tools(observed)[0]?.metadata?.ok, true);
  assert.match(resultText(tools(observed)[0]!), /inspect first/);
  assert.equal(await readFile(join(inertia, story), "utf8"), "inspect first");

  const overridden = await project("override-mode");
  await run(overridden, [reply()]);
  const override = await run(overridden, [round("manual", write("override", "held"))], permissionMode("MANUAL"));
  assert.equal(override.result.request.mode, "MANUAL");
  assert.equal((await parity(overridden)).pendingPermission?.toolCallId, "override");
  await assertAbsent(overridden);

}

async function shellLane() {
  const path = await project("momentum-shell");
  const flags = ["--shell-exec"];
  const paused = (await run(path, [round("shell", write("mutate", "written"), shell("process"))], flags)).result;
  assert.equal(paused.request.permissionClass, "arbitrary_exec");
  assert.equal(await readFile(join(path, story), "utf8"), "written");
  const initial = await parity(path);
  const plan = initial.pendingPermission?.executionPlan;
  assert(plan);
  assert.equal(plan.command, "fixture shell request");
  assert.deepEqual(Object.keys(plan), ["command", "cwd", "shell", "executablePath", "runtimePolicyVersion", "timeoutMs", "envPolicyVersion", "runInBackground"]);
  assert.equal(initial.pendingPermission?.planHash, executionPlanHash(plan));
  const resolveShell = [...requestId(paused.request.id), "--decision", "allow_once", ...flags];
  const resolveFlags = [...resolveShell, "--plan-hash", paused.request.planHash];
  await resume("resolve-permission", path, [reply()], resolveShell, { error: "loop.plan_hash_required" });
  await resume("resolve-permission", path, [reply()], [...resolveShell, "--plan-hash", "0".repeat(64)], { error: "loop.permission_plan_changed" });
  const filename = join(path, ".vesicle", "sessions", `${session}.jsonl`);
  const transcript = await readFile(filename, "utf8");
  await writeFile(filename, transcript.replace(paused.request.planHash, "0".repeat(64)));
  await resume("resolve-permission", path, [reply()], resolveFlags, { error: "loop.permission_plan_changed" });
  assert.equal((await parity(path)).headUuid, initial.headUuid);
  await writeFile(filename, transcript);
  await resume("resolve-permission", path, [reply()], resolveFlags, {
    error: "loop.permission_plan_changed", shellExecutablePath: "different-profile",
  });
  assert.equal((await parity(path)).headUuid, initial.headUuid);
  await writeFile(filename, transcript.replace('"toolName":"shell_exec"', '"toolName":"write_file"')
    .replace('"permissionClass":"arbitrary_exec"', '"permissionClass":"mutate"'));
  await resume("resolve-permission", path, [reply()], resolveFlags, { error: "loop.invalid_permission_request" });
  await writeFile(filename, transcript);
  await resume("resolve-permission", path, [reply()], resolveFlags);
  const snapshot = await parity(path);
  assert.equal(snapshot.pendingPermission, undefined);
  checkSystemRecord(matching(snapshot, "process-started")[0]!, "Approved host process started.", {
    kind: "process-started", planHash: executionPlanHash(plan), requestId: paused.request.id,
    toolCallId: "process", toolName: "shell_exec", checkpointTainted: true,
    logicalTurnId: paused.logicalTurnId, providerRoundId: paused.providerRoundId,
  });
  const checkpoint = matching(snapshot, "file-history-snapshot").at(-1)?.metadata?.snapshot as { taintedByHostProcess: boolean } | undefined;
  assert.equal(checkpoint?.taintedByHostProcess, true);
  assert.match(resultText(checkContinuation(snapshot, "process", paused.logicalTurnId, paused.providerRoundId)), /Scripted shell/);

  const yolo = await project("yolo");
  const bypassed = await run(yolo, [round("yolo", read("r"), write("w", "YOLO"), shell("s")), reply()], ["--dangerously-skip-permissions"]);
  assert.equal(bypassed.result.kind, "complete");
  const yoloSnapshot = await parity(yolo);
  assert.equal(yoloSnapshot.permissionMode, "YOLO");
  const policyRecord = matching(yoloSnapshot, "process-started")[0]!;
  checkSystemRecord(policyRecord, "Policy-approved host process started.", {
    kind: "process-started", requestId: "policy:s", toolCallId: "s", toolName: "shell_exec",
    planHash: executionPlanHash(plan), permissionMode: "YOLO",
    decisionSource: "cli_override", checkpointTainted: true,
  });
  const restored = await run(yolo, [round("next", shell("s2"))], flags);
  assert.deepEqual(restored.events[0], { type: "permission_mode_restored", mode: "MOMENTUM", downgradedFromYolo: true });
  assert.equal(restored.result.request.mode, "MOMENTUM");
  assert.equal((await parity(yolo)).pendingPermission?.toolCallId, "s2");

  const invalid = await project("invalid-shell-plan");
  const invalidShell = call("invalid-shell", "shell_exec", { command: " ", timeoutMs: 0 });
  assert.equal((await run(invalid, [round("invalid", invalidShell), reply()], flags)).result.kind, "complete");
  const invalidSnapshot = await parity(invalid);
  assert.equal(invalidSnapshot.pendingPermission, undefined);
  assert.equal(matching(invalidSnapshot, "process-started").length, 0);
  assert.match(resultText(tools(invalidSnapshot)[0]!), /timeoutMs/);

  const unavailable = await project("unavailable-on-resume");
  const held = (await run(unavailable, [round("held", shell("held"))], flags)).result.request;
  await resume("resolve-permission", unavailable, [reply()], [...requestId(held.id), "--plan-hash", held.planHash, "--decision", "allow_once"]);
  const hidden = await parity(unavailable);
  assert.equal(matching(hidden, "process-started").length, 0);
  assert.match(resultText(tools(hidden)[0]!), /no longer in the current Engine/);
}

async function interactionLane() {
  for (const decision of ["confirm", "reject"]) {
    const path = await project(`gate-${decision}`);
    const { result, events } = await run(path, [round("gate", gate("g"), question("extra"))]);
    checkToolPairs(events, []);
    assert.equal(result.kind, "needs_user");
    const paused = await parity(path);
    assert.equal(paused.pendingGate?.gate.options?.[0]?.decision, "reject");
    assert.equal(paused.pendingUserQuestion, undefined);
    assert.equal(tools(paused)[0]?.metadata?.reason, "extra-interactive-redirect");
    const flags = ["--decision", decision, "--feedback", "Consider the pacing."];
    await resume("resolve-gate", path, [], [...callId("extra"), ...flags], { error: "loop.interaction_id_mismatch" });
    assert.equal((await parity(path)).headUuid, paused.headUuid);
    await resume("resolve-gate", path, [reply()], [...callId("g"), ...flags]);
    const snapshot = await parity(path);
    assert.equal(snapshot.pendingGate, undefined);
    assert.match(resultText(checkContinuation(snapshot, "g", result.logicalTurnId, result.providerRoundId)), /Consider the pacing/);
    const followUp = matching(snapshot, "gate-resolution").find(record => record.role === "user")!;
    assert.equal(followUp.content, `[gate:blueprint-confirmation resolved as ${decision}] Consider the pacing.`);
    assert.deepEqual(identity(followUp), [result.logicalTurnId, result.providerRoundId]);
  }
  const undeclared = await project("undeclared");
  const skipped = await run(undeclared, [round("unknown", gate("g", "invented")), reply()]);
  assert.equal(skipped.result.kind, "complete");
  checkToolPairs(skipped.events, []);
  const undeclaredSnapshot = await parity(undeclared);
  assert.equal(undeclaredSnapshot.pendingGate, undefined);
  assert.equal(tools(undeclaredSnapshot)[0]?.metadata?.reason, "undeclared-gate");

  for (const [selectedIndex, expected] of [[0, "Narrow"], [2, "User skipped"], [3, "My own answer"]] as const) {
    const path = await project(`question-${selectedIndex}`);
    const { result } = await run(path, [round("question", question("q"))]);
    assert.equal(result.kind, "needs_user_question");
    assert.deepEqual((await parity(path)).pendingUserQuestion?.question.options.map(option => option.label), ["Narrow", "Broad", "Skip", "Answer freely"]);
    const answer = { selectedIndex, ...(selectedIndex === 3 ? { freeformText: " My own answer " } : {}) };
    const flags = ["--answer-json", JSON.stringify(answer)];
    await resume("resolve-question", path, [], [...callId("old-question"), ...flags], { error: "loop.interaction_id_mismatch" });
    await resume("resolve-question", path, [reply()], [...callId("q"), ...flags]);
    const snapshot = await parity(path);
    assert.equal(snapshot.pendingUserQuestion, undefined);
    const resolution = checkContinuation(snapshot, "q", result.logicalTurnId, result.providerRoundId);
    assert.equal(JSON.parse(resolution.content).answer.selectedIndex, selectedIndex);
    assert.match(matching(snapshot, "user-question-answer")[0]!.content, new RegExp(expected));
  }

  for (const decision of ["confirm", "reject"]) {
    const path = await project(`engine-${decision}`);
    const { result } = await run(path, [round("engine", engineSwitch("e"))]);
    assert.equal(result.kind, "needs_engine_switch");
    assert.equal((await parity(path)).pendingEngineSwitch?.request.targetEngine, "runtime");
    const flags = ["--decision", decision, "--feedback", "Keep the current pacing."];
    await resume("resolve-engine-switch", path, [], [...callId("old-switch"), ...flags], { error: "loop.interaction_id_mismatch" });
    const outcome = await resume("resolve-engine-switch", path, decision === "confirm" ? [] : [reply()], [...callId("e"), ...flags]);
    const snapshot = await parity(path);
    assert.equal(snapshot.pendingEngineSwitch, undefined);
    const tool = tools(snapshot)[0]!;
    assert.deepEqual(identity(tool), [result.logicalTurnId, result.providerRoundId]);
    assert.equal(tool.metadata?.engine, "etl");
    if (decision === "confirm") {
      assert.equal(outcome.result.kind, "engine_switched");
      assert.equal(snapshot.engine, "runtime");
      assert.equal(assistants(snapshot).length, 1);
      assert.equal(matching(snapshot, "engine-switch").length, 1);
      assert.match(matching(snapshot, "engine-handoff")[0]!.content, /\[engine_handoff\][\s\S]*Preserve café continuity/);
      await run(path, [reply("Future turn.")]);
      assert.equal(assistants(await parity(path)).at(-1)?.metadata?.engine, "runtime");
    } else {
      assert.equal(outcome.result.kind, "complete");
      assert.match(resultText(tool), /Keep the current pacing/);
      assert.equal(snapshot.engine, "etl");
      assert.equal(matching(snapshot, "engine-switch").length, 0);
      checkContinuation(snapshot, "e", result.logicalTurnId, result.providerRoundId);
    }
  }
}

async function failureLane() {
  const path = await project("bad-tools");
  const invalid = `"${"a".repeat(254)}🚀`;
  const calls = [call("bad-json", "write_file", invalid), call("array", "read_file", "[]"), call("hidden", "invented", {})];
  const outcome = await run(path, [
    round("invalid", ...calls),
    round("failed-2", read("missing-2")),
    round("failed-3", read("missing-3")),
    round("failed-4", read("missing-4")),
  ]);
  const snapshot = await parity(path);
  assert.equal(assistants(snapshot).length, 4);
  const breaker = matching(snapshot, "no-progress-breaker")[0]!;
  const rounds = assistants(snapshot).map(record => record.metadata?.providerRoundId);
  assert(!rounds.includes(outcome.result.providerRoundId));
  assert.match(outcome.result.providerRoundId, roundId);
  checkSystemRecord(breaker, "Tool loop stopped after 4 consecutive rounds of failing tool results.", {
    kind: "no-progress-breaker", logicalTurnId: outcome.result.logicalTurnId, providerRoundId: outcome.result.providerRoundId,
  });
  assert.equal(breaker.parentUuid, tools(snapshot).at(-1)?.uuid);
  const [bad, array, hidden] = tools(snapshot);
  const oracle = validateToolCallArguments(calls);
  // Safe Rust projects an isolated UTF-16 surrogate as U+FFFD, as on
  // Rust session reads of JSONL written by TypeScript.
  assert.deepEqual([bad?.metadata?.malformedToolArguments, array?.metadata?.malformedToolArguments],
    oracle.malformed.map(item => ({ ...item, prefix: Buffer.from(item.prefix, "utf8").toString("utf8") })));
  assert.equal(hidden?.metadata?.reason, "tool-not-in-effective-surface");
  assert.deepEqual(assistants(snapshot)[0]?.metadata?.toolCalls, oracle.replayable);
  await assertAbsent(path);
}

async function iterationLimitLane() {
  const path = await project("round-limit");
  const rounds = Array.from({ length: 40 }, (_, index) =>
    round(`response-${index}`, call(`stat-${index}`, "stat_path", { path: story })));
  // An unexpected forty-first request would exhaust the transcript.
  const outcome = await run(path, rounds);
  assert.equal(outcome.result.kind, "complete");
  const snapshot = await parity(path);
  assert.equal(tools(snapshot).length, 40);
  assert(tools(snapshot).every(record => record.metadata?.ok));
  assert.equal(matching(snapshot, "no-progress-breaker").length, 0);
}

async function regenerateLane() {
  const path = await project("regenerate", "fork baseline");
  await run(path, [round("write", write("old", "departing candidate")), reply("Original.")]);
  const before = await parity(path);
  const fork = before.records.find(record => record.role === "user")!;
  const oldLeaf = assistants(before).at(-1)!.uuid;
  const result = (await resume("regenerate", path, [
    round("read", read("baseline")), round("write", write("new", "selected candidate")), reply("Replacement."),
  ], [fork.uuid])).result;
  assert.equal(result.kind, "complete");
  const regenerated = await parity(path);
  assert.match(resultText(tools(regenerated)[0]!), /fork baseline/);
  assert.equal(await readFile(join(path, story), "utf8"), "selected candidate");
  const selected = findLatestSelection(await loadSessionRecords(path, session));
  assert.equal(selected?.forkPointUuid, fork.uuid);
  assert.equal(selected?.selectedLeafUuid, result.assistantRecordUuid);
  assert.notEqual(selected?.selectedLeafUuid, oldLeaf);
  assert.equal(result.logicalTurnId, fork.metadata?.logicalTurnId);
  assert.notEqual(assistants(regenerated)[0]?.metadata?.providerRoundId, fork.metadata?.providerRoundId);
  assert(findCandidatePostState(await loadSessionRecords(path, session), oldLeaf));

  await resume("regenerate", path, [round("write", write("failed", "interrupted candidate")), { error: "scripted failure" }], [fork.uuid], { error: "loop.provider_failed" });
  const restored = await parity(path);
  assert.equal(await readFile(join(path, story), "utf8"), "selected candidate");
  assert.deepEqual(restored.messages, regenerated.messages);
  assert.equal(findLatestSelection(await loadSessionRecords(path, session))?.selectedLeafUuid, result.assistantRecordUuid);

  await writeFile(join(path, story), "departing manual edit");
  const paused = (await resume("regenerate", path, [round("approve", write("approved", "regenerated content"))],
    [fork.uuid, ...permissionMode("MANUAL")])).result;
  const pending = await parity(path);
  const marker = matching(pending, "regenerate-start")[0]!;
  assert.equal(marker.metadata?.previousLeaf, restored.headUuid);
  assert.equal(typeof marker.metadata?.preservedBundleUuid, "string");
  assert.equal(await readFile(join(path, story), "utf8"), "fork baseline");
  await resume("resolve-permission", path, [{ error: "failure after approved write" }],
    [...requestId(paused.request.id), "--decision", "allow_once"], { error: "loop.provider_failed" });
  const afterPause = await parity(path);
  assert.deepEqual(afterPause.messages, restored.messages);
  assert.equal(await readFile(join(path, story), "utf8"), "departing manual edit");
  const all = await loadSessionRecords(path, session);
  assert(all.some(record => record.role === "tool" && record.metadata?.toolCallId === "approved" && record.metadata?.ok));
  assert.equal(findLatestSelection(all)?.selectedLeafUuid, result.assistantRecordUuid);

  const switched = (await resume("regenerate", path, [round("handoff", engineSwitch("switch-candidate"))], [fork.uuid])).result;
  assert.equal(switched.kind, "needs_engine_switch");
  await resume("resolve-engine-switch", path, [], [...callId("switch-candidate"), "--decision", "confirm"]);
  const confirmed = await parity(path);
  assert.equal(confirmed.engine, "runtime");
  assert.equal(findLatestSelection(await loadSessionRecords(path, session))?.selectedLeafUuid, matching(confirmed, "engine-handoff")[0]?.uuid);

  const failed = await project("conversation-only-rollback");
  await run(failed, [{ error: "original failure" }], [], { error: "loop.provider_failed" });
  const previous = await parity(failed);
  const failedPrompt = previous.records.find(record => record.role === "user")!;
  await resume("regenerate", failed, [{ error: "retry failure" }], [failedPrompt.uuid], { error: "loop.provider_failed" });
  const compensated = await parity(failed);
  assert.deepEqual(compensated.messages, previous.messages);
  assert.equal(compensated.records.at(-1)?.parentUuid, previous.headUuid);

}

async function harnessLane() {
  const path = await project("harness-identity");
  const { result } = await run(path, [round("gate", gate("bound-gate"))]);
  const snapshot = await parity(path);
  assert(snapshot.harness);
  assert.deepEqual(snapshot.records[0]?.metadata?.harness, snapshot.harness);
  const altered = { ...snapshot.harness, manifestSha256: "0".repeat(64) };
  async function migrate(from: object, to: object) {
    await native(["session", "append", path, session, "--json", JSON.stringify({
      role: "system", content: "", metadata: { kind: "session-migration", migration: {
        from, to, migratedAt: new Date().toISOString(), archivePath: "fixture.jsonl",
        preflight: { verdict: "clean", warningCount: 0, layers: ["resume"] },
      } },
    })]);
  }
  const flags = [...callId(result.toolCallId), "--decision", "confirm"];
  await migrate(snapshot.harness, altered);
  await resume("resolve-gate", path, [reply()], flags, { error: "loop.harness_mismatch" });
  const user = snapshot.records.find(record => record.role === "user")!;
  await resume("regenerate", path, [reply()], [user.uuid], { error: "loop.harness_mismatch" });
  assert.equal((await parity(path)).pendingGate?.toolCallId, result.toolCallId);
  await migrate(altered, snapshot.harness);
  await resume("resolve-gate", path, [reply()], flags);
  assert.equal((await parity(path)).pendingGate, undefined);
}

try {
  await mkdir(join(temporary, "bundle"));
  await Promise.all([
    cp(resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", executable), binary),
    ...["harness-manifest.json", "assets", "host-assets"].map(name => cp(join(root, name), join(temporary, "bundle", name), { recursive: true })),
  ]);
  await fileLane();
  await barrierLane();
  await permissionLane();
  await shellLane();
  await interactionLane();
  await failureLane();
  await iterationLimitLane();
  await regenerateLane();
  await harnessLane();
  for (const path of projects) {
    for (const entry of await readdir(join(path, ".vesicle", "sessions"))) {
      if (entry.endsWith(".jsonl")) await parity(path, entry.slice(0, -6), true);
    }
  }
  console.log("Rust Agent Loop sessions and interactions match TypeScript projection.");
} finally {
  await rm(temporary, { recursive: true, force: true });
}
