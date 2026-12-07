import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { chmod, cp, mkdir, mkdtemp, open, readFile, rm, stat, writeFile } from "node:fs/promises";
import { connect } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { scanArtifacts } from "../../../src/core/artifacts/workbench";
import { materializeMessageImages } from "../../../src/core/attachments/store";
import { findCandidatePostState } from "../../../src/core/checkpoints/candidate-files";
import type { FileCheckpointSnapshot } from "../../../src/core/checkpoints/file-history";
import { modelWritableRoots } from "../../../src/core/project/roots";
import { listRewindPoints } from "../../../src/core/rewind/service";
import { buildCandidateTree, findLatestSelection } from "../../../src/core/session/selection";
import { loadSessionRecords, loadSessionSnapshot } from "../../../src/core/session/store";
import { isolatedConfig, treeManifest } from "./harness";
import { executeProbe } from "./rust-probe-command";

const root = resolve(import.meta.dir, "../../..");
const windows = process.platform === "win32";
const executable = windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const corpus = join(root, "tests/fixtures/migration/corpus");
const id = "fixture";
const journal = ".vesicle/sessions/fixture.jsonl";
const backups = ".vesicle/file-history/fixture/backups";
const lockPath = `${journal}.lock`;
const story = "workspace/story.md";
const originalStory = "Original café.\n";
const sha = (bytes: string | Buffer) => createHash("sha256").update(bytes).digest("hex");
const json = (value: unknown) => JSON.parse(JSON.stringify(value));
const call = (id: string, name: string, args: object) => ({ id, name, arguments: JSON.stringify(args) });
const write = (id: string, content: string, path = story) => call(id, "write_file", { path, content });
const round = (id: string, ...toolCalls: ReturnType<typeof call>[]) => ({ response: { id, content: "", toolCalls } });
const reply = (content: string, usage?: object) => ({ response: { id: "reply", content, usage } });

type Snapshot = Awaited<ReturnType<typeof loadSessionSnapshot>>;
type Manifest = Awaited<ReturnType<typeof treeManifest>>;

const temporary = await mkdtemp(join(tmpdir(), "vesicle-s2-faults-"));
const bundle = join(temporary, "bundle");
const binary = join(bundle, executable);
let env: NodeJS.ProcessEnv;
let scriptId = 0;

async function native(args: string[], error?: string, cwd = root) {
  const result = await executeProbe(binary, args, undefined, env, cwd);
  assert(!result.timedOut, args.slice(0, 2).join(" "));
  assert.equal(result.exit, error ? 1 : 0, result.stderr);
  if (error) {
    assert.equal(result.stdout, "");
    const diagnostic = JSON.parse(result.stderr);
    assert.equal(diagnostic.error, error, result.stderr);
    return diagnostic;
  }
  assert.equal(result.stderr, "");
  return JSON.parse(result.stdout);
}

const session = (action: string, path: string, flags: string[] = [], error?: string, sessionId = id) =>
  native(["session", action, path, sessionId, ...flags], error);
const append = (path: string, record: object, sessionId = id) =>
  session("append", path, ["--json", JSON.stringify(record)], undefined, sessionId);

async function scripted(args: string[], rounds: object[], error?: string) {
  const script = join(temporary, `script-${++scriptId}.json`);
  await writeFile(script, JSON.stringify({ rounds }));
  return native(["loop", ...args, "--script", script], error);
}
const run = (path: string, rounds: object[], flags: string[] = [], error?: string, engine = "etl") =>
  scripted(["run", path, "--engine", engine, "--prompt", "Draft the next beat.", "--session", id, ...flags], rounds, error);
const decide = (path: string, requestId: string, decision: string, rounds: object[]) =>
  scripted(["resolve-permission", path, id, "--request-id", requestId, "--decision", decision], rounds);

async function put(path: string, relative: string, content: string | Buffer) {
  const file = join(path, relative);
  await mkdir(dirname(file), { recursive: true });
  await writeFile(file, content);
}

async function project(name: string, file = story) {
  const path = join(temporary, name);
  await put(path, file, originalStory);
  return path;
}

async function copyFixture(name: string) {
  const path = join(temporary, name);
  await cp(join(corpus, name, "project"), path, { recursive: true });
  return path;
}

async function parity(path: string, sessionId = id): Promise<Snapshot> {
  const snapshot = await loadSessionSnapshot(path, sessionId);
  assert.deepEqual(await session("snapshot", path, [], undefined, sessionId), json(snapshot), path);
  return snapshot;
}

const byKind = (snapshot: Snapshot, kind: string) => snapshot.records.filter(record => record.metadata?.kind === kind);
const checkpoint = (snapshot: Snapshot) => byKind(snapshot, "file-history-snapshot").at(-1)?.metadata?.snapshot as FileCheckpointSnapshot | undefined;
const userUuid = (snapshot: Snapshot) => {
  const user = snapshot.records.find(record => record.role === "user");
  assert(user);
  return user.uuid;
};
const journalBytes = (path: string) => readFile(join(path, journal));

async function assertAppended(path: string, before: Buffer) {
  const after = await journalBytes(path);
  assert(after.length > before.length, "expected a journal append");
  assert.deepEqual(after.subarray(0, before.length), before, "original journal prefix changed");
  assert.equal(after.at(-1), 10, "journal has a torn tail");
  return sha(after);
}

async function assertTree(path: string, expected: Manifest) {
  assert.deepEqual(await treeManifest(path), expected, path);
}

async function waitForLine(child: { stdout: ReadableStream<Uint8Array>; kill(): void }, token: string) {
  const readiness = setTimeout(() => child.kill(), 8_000);
  const reader = child.stdout.getReader();
  try {
    let output = "";
    while (!output.includes("\n") && output.length < 32) {
      const chunk = await reader.read();
      if (chunk.done) break;
      output += Buffer.from(chunk.value).toString("utf8");
    }
    assert.equal(output.trim(), token, "child did not signal readiness");
  } finally {
    clearTimeout(readiness);
    reader.releaseLock();
  }
}

async function waitForExit(child: { exited: Promise<number>; kill(): void }) {
  const shutdown = setTimeout(() => child.kill(), 5_000);
  try {
    return await child.exited;
  } finally {
    clearTimeout(shutdown);
  }
}

async function withHolder(args: string[], action: () => Promise<void>) {
  const child = Bun.spawn(args, { stdin: "pipe", stdout: "pipe", stderr: "inherit", env });
  try {
    await waitForLine(child, "locked");
    await action();
  } finally {
    child.stdin.end();
    assert.equal(await waitForExit(child), 0, "lock holder did not shut down cleanly");
  }
}

async function holdAppendLock(path: string, action: () => Promise<void>) {
  const script = join(temporary, "lock.cjs");
  await withHolder([process.execPath, script, join(path, lockPath)], action);
}

async function obstructReplacement(path: string, action: () => Promise<void>) {
  if (windows) {
    // Allow reads for preflight and deny deletion of the live name while publishing.
    const powershell = join(env.SystemRoot ?? env.SYSTEMROOT ?? "C:\\Windows",
      "System32/WindowsPowerShell/v1.0/powershell.exe");
    const command = `$f = [IO.File]::Open('${path.replaceAll("'", "''")}', 'Open', 'Read', 'ReadWrite'); `
      + "try { [Console]::WriteLine('locked'); [Console]::Out.Flush(); [void][Console]::ReadLine() } finally { $f.Dispose() }";
    await withHolder([powershell, "-NoProfile", "-NonInteractive", "-Command", command], action);
  } else {
    const parent = dirname(path);
    const { mode } = await stat(parent);
    await chmod(parent, mode & ~0o222);
    try {
      await action();
    } finally {
      await chmod(parent, mode & 0o7777);
    }
  }
}

function loopDisk(original: Manifest): Manifest {
  return { ...original, ...Object.fromEntries(modelWritableRoots.map(path => [`${path}/`, "directory"])),
    ".vesicle/": "directory", ".vesicle/sessions/": "directory",
    ".vesicle/agent-loop.lock": sha(""), ".vesicle/file-history.lock": sha("") };
}

function withBackups(manifest: Manifest, ...contents: string[]): Manifest {
  return { ...manifest, ".vesicle/file-history/": "directory", ".vesicle/file-history/fixture/": "directory",
    [`${backups}/`]: "directory",
    ...Object.fromEntries(contents.map(sha).map(hash => [`${backups}/${hash}`, hash])) };
}

async function streamEof() {
  const path = await project("stream-eof");
  await run(path, [reply("Previous completed turn.")]);
  const before = await parity(path);
  const disk = await treeManifest(path);
  const bytes = await journalBytes(path);
  const failed = await run(path, [{ events: [
    { type: "attempt_started", attempt: 1 },
    { type: "tool_call_candidate", attempt: 1, toolCall: write("uncommitted", "Must never execute.") },
  ] }], [], "loop.provider_failed");
  assert.match(failed.message, /terminal|complete|stream/i);
  const recovered = await parity(path);
  assert.deepEqual(recovered.messages, before.messages);
  assert.deepEqual(recovered.records.slice(before.records.length).map(record => [record.role, record.metadata?.kind]),
    [["user", undefined], ["system", "file-history-snapshot"], ["system", "failed-turn"]]);
  assert.equal(recovered.headUuid, byKind(recovered, "failed-turn")[0]?.uuid);
  await assertTree(path, { ...disk, [journal]: await assertAppended(path, bytes) });

  const failedBytes = await journalBytes(path);
  await run(path, [reply("Recovered turn.")]);
  const continued = await parity(path);
  assert.deepEqual(continued.messages.slice(0, -2), before.messages);
  assert.deepEqual(continued.messages.slice(-2).map(message => [message.role, message.content]),
    [["user", "Draft the next beat."], ["assistant", "Recovered turn."]]);
  await assertTree(path, { ...disk, [journal]: await assertAppended(path, failedBytes) });
}

async function compactCancellation() {
  const path = await project("compact-cancel");
  const auto = join(temporary, "compact.json");
  await writeFile(auto, JSON.stringify({ limits: {} }));
  await run(path, [reply("x".repeat(12000))], ["--auto-compact-json", auto]);
  const first = await loadSessionSnapshot(path, id);
  const estimate = first.records.at(-1)?.metadata?.requestEstimateTokens;
  assert(typeof estimate === "number");
  await run(path, [reply("Keep this reply.", { contextInputTokens: 500 })]);
  const before = await parity(path);
  const disk = await treeManifest(path);
  const contextWindow = estimate + 10000;
  await writeFile(auto, JSON.stringify({
    limits: { contextWindow, autoCompact: { threshold: (estimate + 3500.25) / contextWindow } }, cancelled: true,
  }));
  const rejected = await run(path, [], ["--auto-compact-json", auto], "compact.cancelled");
  assert(rejected.events.some((event: { type: string; phase?: string }) => event.type === "compact_cancelled" && event.phase === "pre-turn"));
  assert(!rejected.events.some((event: { type: string }) => event.type === "provider_request"));
  assert.deepEqual(await parity(path), before);
  await assertTree(path, disk);

  const compact = Bun.spawn([binary, "session", "compact", path, id,
    "--cancel-before-publication", "--engine", "etl", "--summary-text", "<summary>Earlier beats.</summary>",
  ], { cwd: root, env, stdin: "pipe", stdout: "pipe", stderr: "pipe" });
  const diagnostic = new Response(compact.stderr).text();
  try {
    await waitForLine(compact, "checkpoint-ready");
    // An independent writer contends for the actual append lock while the
    // prepared checkpoint is held at the publication guard.
    await assert.rejects(async () => (await open(join(path, lockPath), "wx")).close(), { code: "EEXIST" });
    compact.stdin.write("c");
    await compact.stdin.flush();
  } finally {
    compact.stdin.end();
    assert.equal(await waitForExit(compact), 1);
  }
  assert.deepEqual(JSON.parse(await diagnostic), {
    error: "compact.cancelled", message: "Compaction cancelled before checkpoint publication.", line: null,
  });
  assert.deepEqual(await parity(path), before);
  await assertTree(path, disk);
}

async function permissionPause() {
  const path = await project("permission");
  await run(path, [reply("Previous completed turn.")]);
  const before = await parity(path);
  const disk = await treeManifest(path);
  const bytes = await journalBytes(path);
  const updated = "Approved mutation.\n";
  const start = await run(path, [round("batch", write("approved", updated),
    write("denied", "Must never execute.", "workspace/denied.md"))], ["--permission-mode", "MANUAL"]);
  assert.equal(start.result.request.toolCallId, "approved");
  const pause = await decide(path, start.result.request.id, "allow_once", []);
  const pending = await parity(path);
  assert.equal(pause.result.kind, "needs_permission");
  assert.equal(pending.pendingPermission?.toolCallId, "denied");
  assert.deepEqual(pending.pendingPermission, pause.result.request);
  const capture = checkpoint(pending);
  assert(capture);
  assert.deepEqual(Object.keys(capture.files), [story]);
  assert.equal(capture.files[story]?.backup, sha(originalStory));
  const pausedDisk = withBackups({ ...disk, [story]: sha(updated), [journal]: await assertAppended(path, bytes) }, originalStory);
  await assertTree(path, pausedDisk);

  await run(path, [reply("Competing writer.")], [], "loop.pending_interaction");
  assert.deepEqual(await parity(path), pending);
  await assertTree(path, pausedDisk);

  const pausedBytes = await journalBytes(path);
  const finished = await decide(path, pause.result.request.id, "reject", [reply("Denied step skipped.")]);
  const resolved = await parity(path);
  assert.equal(resolved.pendingPermission, undefined);
  assert.equal(finished.result.kind, "complete");
  assert.equal(resolved.headUuid, finished.result.assistantRecordUuid);
  assert.equal(resolved.messages.at(-1)?.content, "Denied step skipped.");
  const tail = (await loadSessionRecords(path, id)).slice(pending.records.length);
  assert.deepEqual(tail.map(record => [record.role, record.metadata?.kind, record.metadata?.toolCallId]), [
    ["system", "permission-resolution", "denied"], ["tool", undefined, "denied"], ["assistant", undefined, undefined],
  ]);
  assert.deepEqual(tail.map(record => record.parentUuid), [pending.headUuid, tail[0]?.uuid, tail[1]?.uuid]);
  assert.deepEqual(resolved.records.slice(before.records.length).filter(record => record.role === "tool")
    .map(record => [record.metadata?.toolCallId, record.metadata?.ok]), [["approved", true], ["denied", false]]);
  const resolvedDisk = { ...pausedDisk, [journal]: await assertAppended(path, pausedBytes) };
  await assertTree(path, resolvedDisk);

  await session("rewind", path, [capture.messageId, "--mode", "code"]);
  assert.deepEqual(await parity(path), resolved);
  await assertTree(path, { ...resolvedDisk, [story]: disk[story]! });
}

async function diskFailure() {
  const path = await project("disk");
  const user = await append(path, { role: "user", content: "Preserve the recovery point." });
  await session("init-checkpoint", path, [user.uuid]);
  const writeStory = (content: string) => native(["tool", "exec", path, "write_file", "--json",
    JSON.stringify({ path: story, content }), "--session", id, "--message-id", user.uuid]);
  assert.equal((await writeStory("First successful mutation.")).ok, true);
  const before = await parity(path);
  const disk = await treeManifest(path);
  assert.equal(checkpoint(before)?.files[story]?.backup, sha(originalStory));
  assert.equal(disk[`${backups}/${sha(originalStory)}`], sha(originalStory));
  await obstructReplacement(join(path, story), async () => {
    const rejected = await writeStory("Must never publish.");
    assert.equal(rejected.ok, false, rejected.result);
    assert.match(rejected.result, /os error (?:13|5|32)/);
    await assertTree(path, disk);
  });
  assert.deepEqual(await parity(path), before);
  await session("rewind", path, [user.uuid, "--mode", "code"]);
  await assertTree(path, { ...disk, [story]: sha(originalStory) });
  assert.deepEqual(await parity(path), before);

  const update = (content: string, ifMatchSha256: string) => native(["instructions", "update", "--json", JSON.stringify({
    scope: "project", engine: "all", action: "write", content, ifMatchSha256, summary: "Update test instructions.",
  }), "--active-engine", "etl"], undefined, path);
  assert.equal((await update("First", "absent")).ok, true);
  assert.equal((await update("Second", sha("First\n"))).ok, true);
  const instructions = await treeManifest(path);
  const previous = ".vesicle/instruction-backups/project-VESICLE.md.previous";
  assert.equal(instructions["VESICLE.md"], sha("Second\n"));
  assert.equal(instructions[previous], sha("First\n"));
  assert.equal((await Bun.file(join(path, `${previous}.json`)).json()).sha256, sha("First\n"));
  const stale = await update("Must never replace the backup.", sha("First\n"));
  assert.equal(stale.ok, false);
  assert.match(stale.content, /cas_mismatch/);
  await obstructReplacement(join(path, "VESICLE.md"), async () => {
    const failed = await update("Must never publish.", sha("Second\n"));
    assert.equal(failed.ok, false, failed.content);
    assert.match(failed.content, /io_error/);
    await assertTree(path, instructions);
  });
  assert.deepEqual(await parity(path), before);
  await assertTree(path, instructions);
  assert.equal((await update("Third", sha("Second\n"))).ok, true);
  const recovery = await readFile(join(path, `${previous}.json`));
  assert.equal(JSON.parse(recovery.toString()).sha256, sha("Second\n"));
  await assertTree(path, { ...instructions, "VESICLE.md": sha("Third\n"),
    [previous]: sha("Second\n"), [`${previous}.json`]: sha(recovery) });
}

async function attachmentFaults() {
  const path = await copyFixture("attachment");
  const siblingImage = Buffer.from("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7", "base64");
  const siblingHash = sha(siblingImage);
  const siblingBlob = `.vesicle/attachments/${siblingHash}.gif`;
  await put(path, siblingBlob, siblingImage);
  await append(path, { role: "user", content: "Valid sibling.", metadata: { images: [{
    id: `img_${siblingHash.slice(0, 12)}`, path: siblingBlob, mediaType: "image/gif",
    bytes: siblingImage.length, sha256: siblingHash, source: "clipboard", filename: "sibling.gif",
  }] } }, "sibling");
  const checkSibling = async () => {
    const snapshot = await loadSessionSnapshot(path, "sibling");
    const message = snapshot.messages[0];
    assert.equal(message?.content, "Valid sibling.");
    const images = await materializeMessageImages(path, message?.images);
    assert.deepEqual(images?.map(image => sha(Buffer.from(image.data!, "base64"))), [siblingHash]);
    assert.deepEqual(await session("snapshot", path, ["--materialize-images"], undefined, "sibling"),
      { ...json(snapshot), materializedHashes: [siblingHash] });
  };
  await checkSibling();
  const original = await treeManifest(path);
  const baseline = await parity(path);
  const image = baseline.messages.flatMap(message => message.images ?? [])[0];
  assert(image);
  const blob = join(path, image.path);
  const bytes = await readFile(blob);
  assert.equal(sha(bytes), image.sha256);
  await rm(blob);
  const missingDisk = { ...original };
  delete missingDisk[image.path];
  const corrupted = Buffer.from(bytes);
  corrupted[corrupted.length - 1] ^= 1;
  for (const failure of [
    { code: "attachment.read_failed", reason: { code: "ENOENT" }, disk: missingDisk },
    { code: "attachment.hash_mismatch", reason: /changed on disk/, disk: { ...original, [image.path]: sha(corrupted) } },
  ]) {
    const snapshot = await parity(path);
    const diagnostic = await session("snapshot", path, ["--materialize-images"], failure.code);
    assert.match(diagnostic.message, /attachment/i);
    await assert.rejects(async () => {
      const projected = await loadSessionSnapshot(path, id);
      for (const message of projected.messages) await materializeMessageImages(path, message.images);
    }, failure.reason);
    assert.deepEqual(snapshot, baseline);
    await checkSibling();
    await assertTree(path, failure.disk);
    if (failure.code === "attachment.read_failed") await writeFile(blob, corrupted);
  }
}

async function unsupportedSchema() {
  for (const [fixture, code, reason] of [
    ["unsupported-compact-version", "session.unsupported_compact_version", /compact checkpoint.*version/i],
    ["unsupported-provider-state", "session.unsupported_provider_state", /provider state.*version/i],
  ] as const) {
    const path = await copyFixture(fixture);
    const before = await treeManifest(path);
    const diagnostic = await session("snapshot", path, [], code);
    assert.match(diagnostic.message, reason);
    await assert.rejects(loadSessionSnapshot(path, id), reason);
    await assertTree(path, before);
  }
  const path = await project("invalid-record-envelope");
  await append(path, { role: "user", content: "Valid prefix." });
  const text = await journalBytes(path);
  await put(path, journal, Buffer.concat([text, Buffer.from("null\n")]));
  const before = await treeManifest(path);
  const diagnostic = await session("snapshot", path, [], "session.invalid_record");
  assert.equal(diagnostic.line, 2);
  await assert.rejects(loadSessionSnapshot(path, id), { name: "TypeError", message: /^null is not an object .*raw\.sessionId/ });
  await assertTree(path, before);
}

async function lockConflict() {
  const path = await project("lock");
  await append(path, { role: "user", content: "Stable head." });
  const before = await parity(path);
  const disk = await treeManifest(path);
  await holdAppendLock(path, async () => {
    const started = performance.now();
    const rejected = await session("append", path, ["--json", JSON.stringify({ role: "assistant", content: "Must not append." })], "session.lock_timeout");
    assert.match(rejected.message, /fixture\.jsonl\.lock/);
    assert(performance.now() - started < 8_000, "lock rejection exceeded its bound");
    await assertTree(path, { ...disk, [lockPath]: sha("external writer") });
  });
  assert.deepEqual(await parity(path), before);
  await assertTree(path, disk);
}

async function candidates() {
  const draft = "workspace/draft.md";
  const note = "workspace/note.md";
  const alphaNote = "Candidate A note.\n";
  const betaDraft = "Candidate B.\n";
  const betaNote = "Candidate B note.\n";
  const path = await project("candidates", draft);
  await put(path, note, originalStory);
  const original = await treeManifest(path);
  await run(path, [round("a", write("write-a", "Candidate A.\n", draft), write("note-a", alphaNote, note)), reply("Candidate A.")]);
  const alpha = await parity(path);
  const fork = userUuid(alpha);
  const assistantA = alpha.records.filter(record => record.role === "assistant").at(-1);
  assert(assistantA);
  const leafA = assistantA.uuid;
  const manual = "Candidate A with a manual edit.\n";
  await put(path, draft, manual);
  const beforeRegenerate = await journalBytes(path);
  const regenerated = await scripted(["regenerate", path, id, fork],
    [round("b", write("write-b", betaDraft, draft), write("note-b", betaNote, note)), reply("Candidate B.")]);
  const leafB = regenerated.result.assistantRecordUuid;
  const beta = await parity(path);
  assert.equal(beta.messages.at(-1)?.content, "Candidate B.");
  const bDisk = withBackups({ ...loopDisk(original),
    [draft]: sha(betaDraft), [note]: sha(betaNote), [journal]: await assertAppended(path, beforeRegenerate) },
  originalStory, manual, alphaNote);
  await assertTree(path, bDisk);

  const beforeSwitch = await journalBytes(path);
  assert.equal((await session("candidate-switch", path, [leafA])).restored, true);
  const selectedA = await parity(path);
  assert.deepEqual(selectedA.messages, alpha.messages);
  const records = await loadSessionRecords(path, id);
  const bundleA = findCandidatePostState(records, leafA);
  const bundleB = findCandidatePostState(records, leafB);
  assert.equal(bundleA?.files[draft]?.backup, sha(manual));
  const bBackup = bundleB?.files[draft]?.backup;
  assert.equal(bBackup, sha(betaDraft));
  assert.deepEqual(await session("candidate-tree", path),
    { candidateTree: buildCandidateTree(records), candidateBundles: [bundleA, bundleB] });
  const aDisk = withBackups({ ...bDisk, [draft]: sha(manual), [note]: sha(alphaNote),
    [journal]: await assertAppended(path, beforeSwitch) }, betaDraft, betaNote);
  await assertTree(path, aDisk);

  const targetBackup = `${backups}/${bBackup}`;
  await put(path, targetBackup, "Corrupted candidate backup.");
  const beforeFault = await journalBytes(path);
  const failure = await session("candidate-switch", path, [leafB], "checkpoint.invalid_backup");
  assert.match(failure.message, /backup/i);
  const rejected = await parity(path);
  assert.deepEqual(rejected.messages, selectedA.messages);
  const all = await loadSessionRecords(path, id);
  assert.deepEqual(findLatestSelection(all), { forkPointUuid: fork, selectedLeafUuid: leafA });
  assert.deepEqual(all.slice(records.length).map(record => [record.metadata?.kind, record.metadata?.leafUuid]),
    [["candidate-file-state", leafA]], "preflight failure permits only the surviving candidate capture");
  await assertTree(path, { ...aDisk, [targetBackup]: sha("Corrupted candidate backup."),
    [journal]: await assertAppended(path, beforeFault) });
  await put(path, targetBackup, betaDraft);

  const beforePartial = await journalBytes(path);
  await session("candidate-switch", path, [leafB, "--fault-after-first-change"], "checkpoint.injected_failure");
  const degraded = await parity(path);
  assert.deepEqual(degraded.messages, selectedA.messages);
  const partialRecords = await loadSessionRecords(path, id);
  assert.deepEqual(findLatestSelection(partialRecords), { forkPointUuid: fork, selectedLeafUuid: leafA });
  const markers = partialRecords.slice(all.length);
  assert.deepEqual(markers.map(record => [record.metadata?.kind, record.metadata?.leafUuid, record.parentUuid]), [
    ["candidate-file-degraded", leafB, leafB], ["candidate-file-degraded", leafA, leafA],
  ]);
  assert.equal(degraded.headUuid, markers[1]?.uuid);
  await assertTree(path, { ...aDisk, [draft]: sha(betaDraft), [journal]: await assertAppended(path, beforePartial) });

  const beforeRetry = await journalBytes(path);
  assert.equal((await session("candidate-switch", path, [leafB])).restored, true);
  assert.deepEqual((await parity(path)).messages, beta.messages);
  assert.deepEqual(findLatestSelection(await loadSessionRecords(path, id)), { forkPointUuid: fork, selectedLeafUuid: leafB });
  await assertTree(path, { ...aDisk, [draft]: sha(betaDraft), [note]: sha(betaNote), [journal]: await assertAppended(path, beforeRetry) });
}

async function checkDescendantStopped(ready: string) {
  if (!(await Bun.file(ready).exists())) return;
  const { port, pid } = await Bun.file(ready).json();
  assert(Number.isInteger(port) && Number.isInteger(pid));
  const listening = () => new Promise<boolean>((resolve, reject) => {
    const socket = connect({ host: "127.0.0.1", port, timeout: 1000 });
    socket.once("connect", () => { socket.destroy(); resolve(true); });
    socket.once("error", (error: NodeJS.ErrnoException) => {
      if (error.code === "ECONNREFUSED") resolve(false);
      else reject(error);
    });
    socket.once("timeout", () => { socket.destroy(); reject(new Error("descendant connection timed out")); });
  });
  const deadline = performance.now() + 2000;
  while (await listening()) {
    if (performance.now() >= deadline) {
      // Contain a leaked fixture even when the runtime failed to kill it.
      process.kill(pid, "SIGKILL");
      assert.fail("descendant still listening after cancellation");
    }
    await Bun.sleep(25);
  }
}

async function realProcess() {
  const path = await project("process");
  const scratch = "tmp/scratch.md";
  const fromWorkspace = "workspace/from-ws.md";
  const toScratch = "tmp/moved-to-tmp.md";
  const fromScratch = "tmp/from-tmp.md";
  const toWorkspace = "workspace/moved-to-ws.md";
  const demotion = "Move from workspace.\n";
  const promotion = "Move from scratch.\n";
  await put(path, scratch, "Old scratch.");
  await put(path, fromWorkspace, demotion);
  await put(path, fromScratch, promotion);
  const disk = await treeManifest(path);
  const helper = join(temporary, "tree.ts");
  const ready = join(temporary, "descendant.json");
  // The foreground helper waits for a live descendant before the next round
  // can cancel it. The descendant keeps its listener until the runtime kills it.
  await writeFile(helper, `
import { rename } from "node:fs/promises";
const [action, ready] = Bun.argv.slice(2);
if (action === "wait") {
  const deadline = performance.now() + 10_000;
  while (!(await Bun.file(ready).exists())) {
    if (performance.now() >= deadline) throw new Error("Descendant did not start");
    await Bun.sleep(25);
  }
} else {
  const server = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {} } });
  await Bun.write(ready + ".new", JSON.stringify({ port: server.port, pid: process.pid }));
  await rename(ready + ".new", ready);
  await new Promise(() => {});
}
`);
  const quote = (arg: string) => windows ? "'" + arg.replaceAll("'", "''") + "'" : "'" + arg.replaceAll("'", "'\\''") + "'";
  const command = (action: string) => {
    const child = [process.execPath, helper, action, ready].map(quote).join(" ");
    return windows ? `& ${child}; exit $LASTEXITCODE` : `${child}; exit $?`;
  };
  const shell = call("host", "shell_exec", { command: command("listen"), timeoutMs: 60_000, runInBackground: true });
  const flags = ["--shell-exec", "--real-shell"];
  const started = await run(path, [round("mutate", write("story", "Revised story."),
    write("scratch", "New scratch.", scratch),
    call("demote", "move_file", { sourcePath: fromWorkspace, targetPath: toScratch }),
    call("promote", "move_file", { sourcePath: fromScratch, targetPath: toWorkspace }),
    shell)], flags, undefined, "runtime");
  const pending = await parity(path);
  assert.equal(pending.pendingPermission?.toolCallId, "host");
  const request = started.result.request;
  const pendingBytes = await journalBytes(path);
  const resolved = await scripted(["resolve-permission", path, id, "--request-id", request.id,
    "--decision", "allow_once", "--plan-hash", request.planHash, "--dangerously-skip-permissions", ...flags], [
    round("ready", call("ready-host", "shell_exec", { command: command("wait"), timeoutMs: 15_000 })),
    round("stop", call("stop-host", "shell_stop", { taskId: "shell-1" })),
    reply("Cancellation handled."),
  ]).finally(() => checkDescendantStopped(ready));
  assert.equal(resolved.result.kind, "complete");
  assert(await Bun.file(ready).exists(), "descendant did not reach readiness before cancellation");
  const after = await parity(path);
  assert.equal(after.pendingPermission, undefined);
  assert.equal(after.records.find(record => record.role === "tool" && record.metadata?.toolCallId === "ready-host")?.metadata?.ok, true);
  const completed = byKind(after, "background-process-completed");
  assert.equal(completed.length, 1);
  assert.deepEqual(byKind(after, "background-process-results").map(record => record.metadata?.taskIds), [["shell-1"]]);
  const captured = checkpoint(after);
  assert(captured?.taintedByHostProcess);
  assert.deepEqual(Object.fromEntries(Object.entries(captured.files).map(([file, entry]) => [file, [entry.kind, entry.backup]])), {
    [story]: ["file", sha(originalStory)], [fromWorkspace]: ["file", sha(demotion)], [toWorkspace]: ["absent", null],
  });
  const points = await session("rewind-points", path);
  assert.deepEqual(points, json(await listRewindPoints(path, id)));
  assert.equal(points.find((point: { uuid: string }) => point.uuid === userUuid(after))?.checkpointTainted, true);

  const statePath = ".vesicle/processes/shell-1.json";
  const stateBytes = await readFile(join(path, statePath));
  const state = JSON.parse(stateBytes.toString());
  assert.equal(state.status, "cancelled");
  assert.equal(state.notified, true);
  const artifacts = await native(["artifact", "list"], undefined, path);
  assert.deepEqual(artifacts, await scanArtifacts(path));
  assert.deepEqual(artifacts.map((artifact: { path: string }) => artifact.path).sort(), [toWorkspace, story]);

  const committedBytes = await journalBytes(path);
  const completedDisk = withBackups({ ...loopDisk(disk), ".vesicle/processes/": "directory",
    ".vesicle/processes/manager.lock": sha(""), [story]: sha("Revised story."), [scratch]: sha("New scratch."),
    [toWorkspace]: sha(promotion), [toScratch]: sha(demotion),
    [statePath]: sha(stateBytes), [journal]: await assertAppended(path, pendingBytes) }, originalStory, demotion);
  delete completedDisk[fromScratch];
  delete completedDisk[fromWorkspace];
  await assertTree(path, completedDisk);

  await put(path, statePath, JSON.stringify({ ...state, notified: false }));
  const delivered = await native(["process", "materialize", path, id]);
  assert.deepEqual(delivered, { headUuid: after.headUuid, taskIds: ["shell-1"], wireOnlyTaskIds: [] });
  assert.deepEqual(await journalBytes(path), committedBytes);
  assert.deepEqual(await parity(path), after);
  const acknowledged = await readFile(join(path, statePath));
  assert.equal(JSON.parse(acknowledged.toString()).notified, true);
  completedDisk[statePath] = sha(acknowledged);
  await assertTree(path, completedDisk);

  await session("rewind", path, [userUuid(after), "--mode", "code"]);
  assert.deepEqual(await parity(path), after);
  const rewound: Manifest = { ...completedDisk, [story]: sha(originalStory), [fromWorkspace]: sha(demotion) };
  delete rewound[toWorkspace];
  await assertTree(path, rewound);
}

async function migration() {
  const path = await copyFixture("legacy-linear");
  const before = await parity(path);
  assert(before.messages.at(-1)?.providerState);
  const original = await treeManifest(path);
  const originalBytes = await journalBytes(path);
  const archiveDir = ".vesicle/sessions/archive";
  const interrupted = `${archiveDir}/fixture.jsonl`;
  const failure = await session("migrate", path, ["--confirm", "--fault-after-archive"], "migration.fault_injected");
  assert.equal(failure.phase, "after-archive");
  assert.equal((await session("migrate-rollback", path, [interrupted])).restored, false);
  const retained = { ...original, [`${archiveDir}/`]: "directory", [interrupted]: original[journal]! };
  assert.deepEqual(await parity(path), before);
  await assertTree(path, retained);

  const migrated = await session("migrate", path, ["--confirm"]);
  const archive = `${archiveDir}/fixture.migrated-2.jsonl`;
  assert.equal(migrated.archivePath, archive);
  assert.equal(migrated.archiveTagDegraded, false);
  const after = await parity(path);
  assert.equal(after.headUuid, migrated.record.uuid);
  assert.deepEqual(after.messages, before.messages);
  assert.equal(after.lastMigration?.archivePath, archive);
  const archived = await readFile(join(path, archive));
  assert.deepEqual(archived.subarray(0, originalBytes.length), originalBytes);
  assert.equal(JSON.parse(archived.subarray(originalBytes.length).toString()).metadata.kind, "session-archive");
  const archivedDisk = { ...retained, [archive]: sha(archived) };
  await assertTree(path, { ...archivedDisk, [journal]: await assertAppended(path, originalBytes) });

  assert.equal((await session("migrate-rollback", path, [archive])).restored, true);
  assert.deepEqual(await parity(path), before);
  await assertTree(path, archivedDisk);
}

const started = performance.now();
try {
  const corpusBefore = await treeManifest(corpus);
  process.env.VESICLE_DISABLE_FILE_CHECKPOINTING = "0";
  env = { ...await isolatedConfig(temporary, "http://127.0.0.1:1"), VESICLE_DISABLE_FILE_CHECKPOINTING: "0" };
  // Preserve the Windows host variables used by native shell descendants.
  if (windows) {
    for (const key of ["USERPROFILE", "APPDATA", "WINDIR", "PATHEXT"]) env[key] = process.env[key];
  }
  await mkdir(bundle);
  await writeFile(join(temporary, "lock.cjs"), [
    'const fs = require("node:fs");',
    'const lock = process.argv[2];',
    'const handle = fs.openSync(lock, "wx");',
    'fs.writeFileSync(handle, "external writer");',
    'process.stdout.write("locked\\n");',
    'process.stdin.resume();',
    'process.stdin.on("end", () => { fs.closeSync(handle); fs.unlinkSync(lock); });',
  ].join("\n"));
  const copies = await Promise.allSettled([
    cp(resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", executable), binary),
    ...["harness-manifest.json", "assets", "host-assets"].map(name => cp(join(root, name), join(bundle, name), { recursive: true })),
  ]);
  for (const copy of copies) if (copy.status === "rejected") throw copy.reason;
  const scenarios = [
    ["scripted stream EOF", streamEof], ["compaction cancellation", compactCancellation],
    ["partial tool round and permission recovery", permissionPause], ["write failure and instruction backups", diskFailure],
    ["missing and corrupt attachments", attachmentFaults], ["unsupported session schema", unsupportedSchema],
    ["external append lock", lockConflict], ["candidate switching and recovery failure", candidates],
    ["scratch isolation and native process cleanup", realProcess], ["legacy migration and rollback", migration],
  ] as const;
  const results = await Promise.allSettled(scenarios.map(async ([name, scenario]) => {
    await scenario().catch(error => { throw new Error(name, { cause: error }); });
    console.log(`PASS ${name}`);
  }));
  const failures = results.filter(result => result.status === "rejected");
  if (failures.length) throw new AggregateError(failures.map(result => result.reason), "Rust S2 fault gate failed");
  await assertTree(corpus, corpusBefore);
  console.log(`Rust S2 fault gate passed in ${((performance.now() - started) / 1000).toFixed(1)}s.`);
} finally {
  await rm(temporary, { recursive: true, force: true });
}
