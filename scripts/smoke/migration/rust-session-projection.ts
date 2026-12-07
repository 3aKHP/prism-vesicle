import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { cp, mkdir, mkdtemp, readFile, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { materializeMessageImages } from "../../../src/core/attachments/store";
import { findCandidatePostState } from "../../../src/core/checkpoints/candidate-files";
import { buildCandidateTree } from "../../../src/core/session/selection";
import { createSessionStore, listSessions, loadSessionRecords, loadSessionSnapshot } from "../../../src/core/session/store";
import { type CorpusCase, parseCorpus } from "./corpus-contract";
import { treeManifest } from "./harness";

const root = resolve(import.meta.dir, "../../..");
const binary = resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", process.platform === "win32" ? "vesicle-rust-dev.exe" : "vesicle-rust-dev");
const corpus = join(root, "tests/fixtures/migration/corpus");
const before = await treeManifest(corpus);
const cases = parseCorpus(await Bun.file(join(corpus, "cases.json")).json());
const temporary = await mkdtemp(join(tmpdir(), "vesicle-rust-session-projection-"));

const nativeErrorCodes: Readonly<Record<string, string>> = {
  "malformed-json": "session.invalid_json",
  "malformed-migration": "session.invalid_migration",
  "unsupported-compact-version": "session.unsupported_compact_version",
  "unsupported-provider-state": "session.unsupported_provider_state",
  "missing-attachment": "attachment.read_failed",
  "corrupt-attachment": "attachment.size_mismatch",
};

async function command(args: string[], timeoutMs = 10_000) {
  const child = Bun.spawn(args, { cwd: root, stdout: "pipe", stderr: "pipe" });
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; child.kill(); }, timeoutMs);
  try {
    const [stdout, stderr, exit] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
    assert(!timedOut, `${args[0]} timed out`);
    return { stdout, stderr, exit };
  } finally {
    clearTimeout(timer);
  }
}

async function native(args: string[]) {
  const result = await command([binary, "session", ...args]);
  assert.equal(result.exit, 0, result.stderr);
  assert.equal(result.stderr, "");
  return JSON.parse(result.stdout);
}

async function rejectNative(args: string[], code: string, message?: string) {
  const result = await command([binary, "session", ...args]);
  assert.equal(result.exit, 1, result.stderr);
  assert.equal(result.stdout, "", "failed commands must leave stdout empty");
  const error = JSON.parse(result.stderr);
  assert.equal(error.error, code);
  assert.equal(typeof error.message, "string");
  assert(Object.hasOwn(error, "line"));
  if (message) assert(error.message.includes(message), error.message);
}

function rejection(expected: NonNullable<CorpusCase["expectedError"]>) {
  return (error: Error & { code?: string }) => {
    if (expected.name) assert.equal(error.name, expected.name);
    if (expected.code) assert.equal(error.code, expected.code);
    if (expected.messageIncludes) assert(error.message.includes(expected.messageIncludes), error.message);
    return true;
  };
}

async function oracleSnapshot(project: string, scenario: CorpusCase, headUuid: string | undefined, synthesizeDanglingToolResults: boolean) {
  const snapshot = await loadSessionSnapshot(project, scenario.sessionId, {
    ...(headUuid === undefined ? {} : { headUuid }),
    synthesizeDanglingToolResults,
  });
  const materializedHashes = [];
  if (scenario.materializeImages) {
    for (const message of snapshot.messages) {
      const images = await materializeMessageImages(project, message.images);
      for (const image of images ?? []) {
        assert(image.data);
        materializedHashes.push(createHash("sha256").update(Buffer.from(image.data, "base64")).digest("hex"));
      }
    }
  }
  return { snapshot: JSON.parse(JSON.stringify(snapshot)), materializedHashes };
}

async function verifyCase(scenario: CorpusCase) {
  const project = join(temporary, scenario.id, "project");
  await cp(join(corpus, scenario.id, "project"), project, { recursive: true });
  const original = await treeManifest(project);
  const treeArgs = ["candidate-tree", project, scenario.sessionId];
  if (scenario.id === "malformed-json") {
    await assert.rejects(loadSessionRecords(project, scenario.sessionId), rejection({ name: "SyntaxError" }));
    await rejectNative(treeArgs, nativeErrorCodes[scenario.id]!);
  } else {
    const records = await loadSessionRecords(project, scenario.sessionId);
    const expectedBundles = scenario.candidateLeaves.map((leaf) => findCandidatePostState(records, leaf));
    const { candidateTree, candidateBundles } = await native(treeArgs);
    assert.deepEqual(candidateTree, buildCandidateTree(records), `${scenario.id} candidate tree`);
    assert.equal(candidateBundles.length, expectedBundles.filter(Boolean).length);
    assert.deepEqual(
      scenario.candidateLeaves.map((leaf) => candidateBundles.find((bundle: { leafUuid: string }) => bundle.leafUuid === leaf)),
      expectedBundles,
      `${scenario.id} candidate bundles`,
    );
  }
  for (const includeSubagents of [false, true]) {
    const listArgs = ["list", project, ...(includeSubagents ? ["--include-subagents"] : [])];
    if (scenario.id === "malformed-json") {
      await assert.rejects(listSessions(project, { includeSubagents }), rejection({ name: "SyntaxError" }));
      await rejectNative(listArgs, nativeErrorCodes[scenario.id]!);
    } else {
      assert.deepEqual(await native(listArgs), await listSessions(project, { includeSubagents }), `${scenario.id} list`);
    }
  }
  for (const head of [undefined, ...scenario.heads]) {
    for (const synthesize of [false, true]) {
      const args = ["snapshot", project, scenario.sessionId,
        ...(head ? ["--head", head] : []),
        ...(synthesize ? ["--synthesize-dangling"] : []),
        ...(scenario.materializeImages ? ["--materialize-images"] : [])];
      const expected = oracleSnapshot(project, scenario, head, synthesize);
      if (scenario.expectedError) {
        await assert.rejects(expected, rejection(scenario.expectedError));
        const code = nativeErrorCodes[scenario.id];
        assert(code, `missing native error mapping for ${scenario.id}`);
        await rejectNative(args, code, scenario.expectedError.messageIncludes);
      } else {
        const oracle = await expected;
        const { materializedHashes = [], ...snapshot } = await native(args);
        const label = `${scenario.id}:${head ?? "default"}${synthesize ? ":synthesized" : ""}`;
        assert.deepEqual(snapshot, oracle.snapshot, label);
        assert.deepEqual(materializedHashes, oracle.materializedHashes, `${label} image hashes`);
      }
    }
  }
  assert.deepEqual(await treeManifest(project), original, `${scenario.id} copy changed during inspection`);
  console.log(`${scenario.id} ${scenario.expectedError ? "rejected by both readers" : "matches TypeScript"} (${1 + scenario.heads.length} heads)`);
}

function append(project: string, id: string, record: object, ...selection: string[]) {
  return native(["append", project, id, "--json", JSON.stringify(record), ...selection]);
}

async function verifyNativeCheckpoint() {
  const project = join(temporary, "native-checkpoint");
  await mkdir(project);
  const id = "native-checkpoint";
  const stageBootstrap = {
    schema: "prism-stage-bootstrap/v1",
    character: { path: "source_materials/character.md", sha256: "fixture-character" },
    scenario: { path: "source_materials/scenario.md", sha256: "fixture-scenario" },
    contextVersion: "stage-context/v2",
    renderedCharacterContext: "Synthetic character",
    renderedOpening: "Synthetic opening",
  };
  const source = await append(project, id, {
    role: "system", content: "prompt", metadata: { engine: "stage", stageBootstrap },
  });
  const providerState = {
    version: 1, protocol: "fixture", providerId: "fixture", model: "fixture",
    endpointFingerprint: "sha256:fixture", payload: { "replay": "opaque" },
  };
  const checkpoint = {
    version: 1, strategy: "portable-summary", trigger: "manual", phase: "manual", reason: "requested",
    sourceHeadUuid: source.uuid,
    createdWith: { providerId: "fixture", model: "fixture", engine: "runtime" },
    replacementMessages: [{ role: "user", kind: "compact-summary", content: "[conversation summary]\nKept." }],
    summary: { text: "Kept.", evictedLogicalTurnIds: [], evictedProviderRoundIds: [] },
    retained: { logicalTurnIds: [], providerRoundIds: [] },
    accounting: { beforeSource: "unknown" },
    nativeProjection: { sourceHeadUuid: source.uuid, state: providerState },
  };
  const compact = await append(project, id, { role: "system", content: "", metadata: { kind: "compact-checkpoint-v1", checkpoint } });
  await append(project, id, { role: "user", content: "failed input" });
  await append(project, id, { role: "system", content: "process results", metadata: { kind: "background-process-results" } });
  const failed = await append(project, id, { role: "system", content: "", metadata: { kind: "failed-turn" } });
  const recovered = await native(["snapshot", project, id, "--head", failed.uuid]);
  const oracle = await loadSessionSnapshot(project, id, { headUuid: failed.uuid });
  assert.deepEqual(recovered, JSON.parse(JSON.stringify(oracle)));
  assert.deepEqual(recovered.stageBootstrap, stageBootstrap);
  assert.deepEqual(recovered.messages.map((message: { kind?: string }) => message.kind),
    ["compact-summary", "provider-native-checkpoint"]);

  // The portable checkpoint is still authoritative when the optional state fails validation.
  const optional = { ...checkpoint, sourceHeadUuid: compact.uuid,
    nativeProjection: { sourceHeadUuid: compact.uuid, state: { ...providerState, version: 99 } },
  };
  await append(project, id, { role: "system", content: "", metadata: { kind: "compact-checkpoint-v1", checkpoint: optional } }, "--parent", compact.uuid);
  const fallback = await native(["snapshot", project, id]);
  assert.deepEqual(fallback, JSON.parse(JSON.stringify(await loadSessionSnapshot(project, id))));
  assert.deepEqual(fallback.messages, checkpoint.replacementMessages);
  await verifyDelegationRecovery(project, id);
  console.log("native checkpoint, failed-turn and delegation recovery, and Stage bootstrap match TypeScript (temporary scenario)");
}

async function verifyDelegationRecovery(project: string, id: string) {
  const compare = async () => {
    const result = await native(["snapshot", project, id]);
    assert.deepEqual(result, JSON.parse(JSON.stringify(await loadSessionSnapshot(project, id))));
    return result;
  };
  const decision = {
    interactionId: "interaction-1",
    question: {
      header: "Delegation",
      question: "Retry the synthetic task?",
      options: [
        { id: "retry", label: "Retry", description: "Try the synthetic action again." },
        { id: "stop", label: "Stop", description: "End the synthetic action." },
      ],
    },
    failed: {
      runId: "run-1", handle: "researcher-1", errorCategory: "transient",
      delegation: {
        id: "delegation-1", agent: "researcher", purpose: "Check a synthetic document", mode: "foreground",
        retryLimit: 2, attempt: 1, parentEngine: "stage", packId: "fixture-pack",
        packVersion: "1.0.0", driverId: "fixture-driver", driverVersion: "1.0.0",
      },
    },
  };
  await append(project, id, {
    role: "tool", content: "Synthetic failure",
    metadata: { toolCallId: "original-call", ok: false, delegationDecision: decision },
  });
  assert.equal((await compare()).pendingDelegationDecisionRecovery.failed.runId, "run-1");
  await append(project, id, {
    role: "assistant", content: "Delegation paused",
    metadata: {
      kind: "delegation-decision-point", decision,
      toolCalls: [{ id: "question-1", name: "ask_user_question", arguments: "{}" }],
    },
  });
  const question = await compare();
  assert.equal(question.pendingUserQuestion.delegationDecision.interactionId, "interaction-1");
  assert.equal(question.pendingDelegationDecisionRecovery, undefined);
  await append(project, id, {
    role: "tool", content: "Retry selected", metadata: { toolCallId: "question-1", ok: true },
  });
  await append(project, id, {
    role: "system", content: "", metadata: {
      kind: "delegation-retry-intent",
      retryIntent: {
        id: "retry-1", interactionId: "interaction-1", failedRunId: "run-1",
        delegationId: "delegation-1", attempt: 2, retryCallId: "retry-call-1",
      },
    },
  });
  await append(project, id, {
    role: "system", content: "", metadata: {
      kind: "delegation-decision-resolution", optionId: "retry", retryIntentId: "retry-1",
    },
  });
  assert.equal((await compare()).pendingDelegationRetry.retryCallId, "retry-call-1");
}

async function verifyWriting() {
  const project = join(temporary, "write");
  await mkdir(project);
  const id = "writer";
  const path = join(project, ".vesicle/sessions/writer.jsonl");
  const header = await append(project, id, { role: "system", content: "session" });
  assert.equal(header.parentUuid, null);
  assert.match(header.uuid, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  assert.match(header.ts, /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$/);
  assert.equal(header.sessionId, id);

  // A legacy JSONL file may end with a complete record and no newline.
  await writeFile(path, JSON.stringify(header));
  const user = await append(project, id, { role: "user", content: "长".repeat(88) }, "--expected-head", header.uuid);
  assert.equal(user.parentUuid, header.uuid);
  const original = await readFile(path);
  const input = { role: "assistant", content: "candidate" };
  const args = ["append", project, id, "--json", JSON.stringify(input)];
  await rejectNative([...args, "--expected-head", header.uuid], "session.head_changed");
  await rejectNative([...args, "--parent", "unknown"], "session.invalid_parent");
  assert.deepEqual(await readFile(path), original);
  const first = await append(project, id, input);
  const branch = await append(project, id, { role: "assistant", content: "branch" }, "--parent", user.uuid);
  assert.equal(first.parentUuid, user.uuid);
  assert.equal(branch.parentUuid, user.uuid);
  assert.deepEqual((await native(["snapshot", project, id])).records.map((record: { uuid: string }) => record.uuid),
    [header.uuid, user.uuid, branch.uuid]);

  const cas = await Promise.all(Array.from({ length: 4 }, () => command([
    binary, "session", ...args, "--expected-head", branch.uuid,
  ])));
  assert.equal(cas.filter((result) => result.exit === 0).length, 1);
  for (const result of cas.filter((result) => result.exit !== 0)) {
    assert.equal(result.exit, 1);
    assert.equal(result.stdout, "");
    assert.equal(JSON.parse(result.stderr).error, "session.head_changed");
  }
  const tsStore = await createSessionStore(project, id);
  await Promise.all([
    ...Array.from({ length: 10 }, (_, i) => append(project, id, { role: "user", content: `Rust ${i}` })),
    ...Array.from({ length: 5 }, (_, i) => tsStore.append({ role: "user", content: `TypeScript ${i}` })),
  ]);
  const records = await loadSessionRecords(project, id);
  assert.equal(records.length, 20);
  assert.equal(new Set(records.map((record) => record.uuid)).size, records.length);
  for (let index = 4; index < records.length; index++) assert.equal(records[index]!.parentUuid, records[index - 1]!.uuid);

  await append(project, id, { role: "system", content: "", metadata: { kind: "session-title", version: 1, title: "Writer", source: "user" } });
  await append(project, id, {
    role: "assistant", content: "question", metadata: { toolCalls: [{
      id: "gate", name: "request_confirmation", arguments: JSON.stringify({ gate: "outline", summary: "Confirm outline" }),
    }] },
  });
  await Bun.sleep(5);
  await append(project, "child", { role: "system", content: "", metadata: { kind: "subagent-session" } });
  const main = await native(["list", project]);
  const includingChildren = await native(["list", project, "--include-subagents"]);
  assert.deepEqual(main, await listSessions(project));
  assert.deepEqual(includingChildren, await listSessions(project, { includeSubagents: true }));
  assert.deepEqual(includingChildren.map((summary: { sessionId: string }) => summary.sessionId), ["child", id]);
  assert.equal(main.length, 1);
  assert.equal(main[0].title, "Writer");
  assert.equal(main[0].preview, `${"长".repeat(77)}...`);
  assert.deepEqual(main[0].pendingGate, { gate: "outline", summary: "Confirm outline" });
  await append(project, id, {
    role: "system", content: "", metadata: {
      kind: "session-title-usage", version: 1, usage: { inputTokens: 10, totalTokens: 15, outputTokens: 5, ignored: 3 },
    },
  });
  const actual = await native(["snapshot", project, id]);
  assert.deepEqual(actual, JSON.parse(JSON.stringify(await loadSessionSnapshot(project, id))));
  assert.deepEqual(actual.auxiliaryUsage, [{ inputTokens: 10, outputTokens: 5, totalTokens: 15 }]);
}

async function verifyRedirectRejection() {
  const project = join(temporary, "redirect");
  const outside = join(temporary, "outside");
  await mkdir(join(project, ".vesicle"), { recursive: true });
  await mkdir(outside);
  const before = await treeManifest(outside);
  await symlink(outside, join(project, ".vesicle", "sessions"), process.platform === "win32" ? "junction" : "dir");
  await rejectNative(["list", project], "session.unsafe_path");
  await rejectNative(["snapshot", project, "redirect"], "session.unsafe_path");
  await rejectNative(["append", project, "redirect", "--json", '{"role":"user","content":"must stay inside"}'], "session.unsafe_path");
  assert.deepEqual(await treeManifest(outside), before);
}

try {
  for (const scenario of cases) await verifyCase(scenario);
  await verifyNativeCheckpoint();
  await verifyWriting();
  await verifyRedirectRejection();
  console.log(`${cases.length} corpus cases, append/CAS/branching, cross-process locking, list, and path rejection passed.`);
} finally {
  await rm(temporary, { force: true, recursive: true });
  assert.deepEqual(await treeManifest(corpus), before, "original corpus tree changed");
}
