import assert from "node:assert/strict";
import { chmod, cp, lstat, mkdir, mkdtemp, readFile, readdir, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
  candidateSwitchPreview, ensureCandidatePostState, findCandidatePostState, restoreForkBaseline, switchCandidateFileState,
} from "../../../src/core/checkpoints/candidate-files";
import { projectContentRoots } from "../../../src/core/project/roots";
import { listRewindPoints, rewindCode, rewindCodeAndConversation, rewindConversation } from "../../../src/core/rewind/service";
import { appendCandidateSelection, buildCandidateTree, contentLeafAtOrAbove, findLatestSelection, ownerForkOfLeaf } from "../../../src/core/session/selection";
import { loadSessionRecords, loadSessionSnapshot } from "../../../src/core/session/store";
import { treeManifest } from "./harness";
import { executeProbe } from "./rust-probe-command";

const root = resolve(import.meta.dir, "../../..");
const corpus = join(root, "tests/fixtures/migration/corpus");
const originalCorpus = await treeManifest(corpus);
const temp = await mkdtemp(join(tmpdir(), "vesicle-rust-checkpoints-"));
const windows = process.platform === "win32";
const exe = windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const binary = join(temp, "bundle", exe);
const id = "fixture";
const environment = { ...process.env, VESICLE_CONFIG_DIR: join(temp, "config"), VESICLE_DISABLE_FILE_CHECKPOINTING: "0" };

async function native(args: string[], options: { disabled?: boolean; error?: string } = {}) {
  const result = await executeProbe(binary, args, undefined, {
    ...environment, VESICLE_DISABLE_FILE_CHECKPOINTING: options.disabled ? "1" : "0",
  });
  assert(!result.timedOut, args.slice(0, 2).join(" "));
  assert.equal(result.exit, options.error ? 1 : 0, result.stderr);
  if (options.error) {
    assert.equal(result.stdout, "");
    assert.equal(JSON.parse(result.stderr).error, options.error);
    return;
  }
  assert.equal(result.stderr, "");
  return JSON.parse(result.stdout);
}

function session(action: string, project: string, ...args: string[]) {
  return native(["session", action, project, id, ...args]);
}

async function append(project: string, role: string, content: string, metadata?: unknown, parent?: string): Promise<string> {
  return (await session("append", project, "--json", JSON.stringify({ role, content, metadata }),
    ...(parent ? ["--parent", parent] : []))).uuid;
}

async function tool(project: string, message: string, name: string, args: object, error?: RegExp) {
  const result = await native(["tool", "exec", project, name, "--json", JSON.stringify(args),
    "--session", id, "--message-id", message]);
  assert.equal(result.ok, !error, result.result);
  if (error) assert.match(result.result, error);
  return result;
}

function records(project: string) {
  return loadSessionRecords(project, id);
}

async function snapshot(project: string) {
  return loadSessionSnapshot(project, id, { synthesizeDanglingToolResults: false });
}

function jsonValue(value: unknown) {
  return JSON.parse(JSON.stringify(value ?? null));
}

async function project(name: string) {
  const path = join(temp, name);
  await mkdir(path);
  for (const dir of [...projectContentRoots, "tmp"]) await mkdir(join(path, dir));
  await append(path, "system", "Synthetic system prompt.");
  return path;
}

async function write(project: string, path: string, content: string) {
  await writeFile(join(project, path), content);
}

async function content(project: string) {
  const paths: Record<string, unknown> = {};
  async function visit(path: string) {
    const absolute = join(project, path);
    const info = await lstat(absolute).catch((error: NodeJS.ErrnoException) => {
      if (error.code !== "ENOENT") throw error;
    });
    if (!info) return;
    if (info.isSymbolicLink()) paths[path] = "untracked";
    else if (info.isDirectory()) {
      paths[path] = "directory";
      for (const name of await readdir(absolute)) await visit(`${path}/${name}`);
    } else paths[path] = await readFile(absolute, "utf8");
  }
  for (const path of projectContentRoots) await visit(path);
  return paths;
}

async function rewindLane() {
  const path = await project("rewind");
  await mkdir(join(path, "workspace/tree/outer/empty"), { recursive: true });
  await mkdir(join(path, "workspace/delete-empty"));
  await write(path, "workspace/tree/outer/body.txt", "old tree\n");
  await write(path, "workspace/edit.txt", "first\r\nkeep\nlast\n");
  await write(path, "workspace/delete.txt", "delete me\n");
  await write(path, "workspace/demote.txt", "content to scratch\n");
  await write(path, "tmp/promote.txt", "scratch to content\n");
  if (!windows) await chmod(join(path, "workspace/delete.txt"), 0o640);
  const baseline = await content(path);
  const attachmentRecords = await loadSessionRecords(join(corpus, "attachment/project"), id);
  const images = attachmentRecords.find(record => record.metadata?.images)?.metadata?.images;
  assert(images);
  const first = await append(path, "user", "First checkpoint", { images });
  assert.deepEqual(await session("init-checkpoint", path, first), { initialized: true });
  const initialized = await records(path);
  assert.deepEqual((initialized.at(-1)?.metadata?.snapshot as { files: object } | undefined)?.files, {});
  assert.equal(initialized.at(-1)?.metadata?.isSnapshotUpdate, false);
  await session("init-checkpoint", path, first);
  assert.deepEqual(await records(path), initialized);

  await tool(path, first, "create_file", { path: "workspace/new/z-first.txt", content: "fresh\n" });
  await tool(path, first, "replace_in_file", { path: "workspace/edit.txt", oldText: "first", newText: "next" });
  await tool(path, first, "append_file", { path: "workspace/edit.txt", content: "end\n" });
  await tool(path, first, "move_directory", { sourcePath: "workspace/tree", targetPath: "reports/moved" });
  await tool(path, first, "delete_file", { path: "workspace/delete.txt" });
  await tool(path, first, "delete_directory", { path: "workspace/delete-empty" });
  await tool(path, first, "create_directory", { path: "novels/new/nested" });
  await tool(path, first, "write_file", { path: "tmp/keep.txt", content: "ignored\n" });
  await tool(path, first, "move_file", { sourcePath: "tmp/promote.txt", targetPath: "workspace/promoted.txt" });
  await tool(path, first, "move_file", { sourcePath: "workspace/demote.txt", targetPath: "tmp/demoted.txt" });
  await session("taint-checkpoint", path, first);
  const firstHead = await append(path, "assistant", "Done");
  const second = await append(path, "user", "Second checkpoint");
  await tool(path, second, "write_file", { path: "workspace/edit.txt", content: "keep\nlast\nnext\r\n" });
  await append(path, "assistant", "Done again");
  const third = await append(path, "user", "Provider failure");
  await append(path, "user", "Host packet", { kind: "background-process-results" });
  await append(path, "system", "", { kind: "failed-turn" });

  const points = await listRewindPoints(path, id);
  assert.deepEqual(await session("rewind-points", path), jsonValue(points));
  assert.deepEqual(await session("rewind-points", path, "--head", firstHead),
    jsonValue(await listRewindPoints(path, id, { headUuid: firstHead })));
  assert.deepEqual(points.map(point => point.uuid), [first, second, third]);
  assert.equal(points[0]?.checkpointTainted, true);
  assert.deepEqual(points[0]?.images, images);
  assert(points[0]?.turnDiffStats?.filesChanged.includes("workspace/new/z-first.txt"));
  assert.equal(points[2]?.failedTurn, true);
  const firstPoint = points[0]!;
  const firstLedger = (await records(path)).filter(record => record.metadata?.kind === "file-history-snapshot"
    && record.metadata?.messageId === first);
  assert.equal(firstLedger[0]?.metadata?.isSnapshotUpdate, false);
  assert(firstLedger.slice(1).every(record => record.metadata?.isSnapshotUpdate === true));
  const files = firstLedger.at(-1)!.metadata!.snapshot as { files: Record<string, { backup: string | null }> };
  assert.equal(files.files["workspace/new"]?.backup, null);
  assert(!Object.keys(files.files).some(name => name.startsWith("tmp/")));
  assert.equal(await readFile(join(path, ".vesicle/file-history", id, "backups", files.files["workspace/edit.txt"]!.backup!), "utf8"),
    "first\r\nkeep\nlast\n");

  const diskBefore = await content(path);
  const journal = await readFile(join(path, ".vesicle/sessions", `${id}.jsonl`), "utf8");
  assert.deepEqual(await session("rewind", path, first, "--mode", "conversation"),
    jsonValue(await rewindConversation(path, id, firstPoint)));
  assert.deepEqual(await content(path), diskBefore);
  for (const mode of ["code", "both"]) {
    const rustCopy = join(temp, `rewind-${mode}-rust`);
    const tsCopy = join(temp, `rewind-${mode}-ts`);
    await cp(path, rustCopy, { recursive: true });
    await cp(path, tsCopy, { recursive: true });
    const ts = mode === "code" ? await rewindCode(tsCopy, id, firstPoint) : await rewindCodeAndConversation(tsCopy, id, firstPoint);
    assert.deepEqual(await session("rewind", rustCopy, first, "--mode", mode), jsonValue(ts));
    assert.deepEqual(await content(rustCopy), baseline);
    assert.deepEqual(await content(rustCopy), await content(tsCopy));
    assert.deepEqual(await readdir(join(rustCopy, "tmp")).then(names => names.sort()), ["demoted.txt", "keep.txt"]);
    assert.equal(await readFile(join(rustCopy, "tmp/demoted.txt"), "utf8"), "content to scratch\n");
    assert.equal(await readFile(join(rustCopy, "tmp/keep.txt"), "utf8"), "ignored\n");
    assert.equal(await readFile(join(rustCopy, ".vesicle/sessions", `${id}.jsonl`), "utf8"), journal);
    if (!windows) assert.equal((await lstat(join(rustCopy, "workspace/delete.txt"))).mode & 0o777, 0o640);
  }

  // Verify even a later backup before removing any path marked absent.
  const corrupt = join(temp, "rewind-corrupt-backup");
  await cp(path, corrupt, { recursive: true });
  await writeFile(join(corrupt, ".vesicle/file-history", id, "backups", files.files["workspace/edit.txt"]!.backup!), "corrupt");
  await native(["session", "rewind", corrupt, id, first, "--mode", "code"], { error: "checkpoint.invalid_backup" });
  assert.deepEqual(await content(corrupt), diskBefore);

  // Existing content-addressed files must be verified before a tool can write.
  const failure = await project("capture-failure");
  const pending = await append(failure, "user", "Backup fault");
  await write(failure, "workspace/protected.txt", "untouched\n");
  const hash = new Bun.CryptoHasher("sha256").update("untouched\n").digest("hex");
  const backups = join(failure, ".vesicle/file-history", id, "backups");
  await mkdir(backups, { recursive: true });
  await writeFile(join(backups, hash), "corrupt backup");
  await tool(failure, pending, "write_file", { path: "workspace/protected.txt", content: "must not write" }, /unexpected bytes/);
  assert.equal(await readFile(join(failure, "workspace/protected.txt"), "utf8"), "untouched\n");
  const outside = join(temp, "outside-backups");
  await mkdir(outside);
  await rm(backups, { recursive: true });
  await symlink(outside, backups, windows ? "junction" : "dir");
  await tool(failure, pending, "write_file", { path: "workspace/protected.txt", content: "must not write" }, /checkpoint|symbolic link|directory|os error/i);
  assert.deepEqual(await readdir(outside), []);
  assert.equal(await readFile(join(failure, "workspace/protected.txt"), "utf8"), "untouched\n");
  const blockedRestore = join(temp, "rewind-linked-target");
  await cp(path, blockedRestore, { recursive: true });
  await rm(join(blockedRestore, "workspace/edit.txt"));
  await symlink(outside, join(blockedRestore, "workspace/edit.txt"), windows ? "junction" : "dir");
  await native(["session", "rewind", blockedRestore, id, first, "--mode", "code"], { error: "checkpoint.unsafe_path" });
  assert((await lstat(join(blockedRestore, "workspace/edit.txt"))).isSymbolicLink());
  assert.deepEqual(await readdir(outside), []);
  console.log("Rust tool capture, first-wins ledger, taint, failure abort, rewind modes, and scratch asymmetry agree with TS.");
}

async function comparePreview(path: string, target: string, unixModeOnly: string[] = []) {
  const before = await readFile(join(path, ".vesicle/sessions", `${id}.jsonl`), "utf8");
  const disk = await content(path);
  const expected = await candidateSwitchPreview(path, id, target);
  if (expected && unixModeOnly.length) {
    assert(unixModeOnly.every(file => expected.filesChanged.includes(file)));
    expected.filesChanged = expected.filesChanged.filter(file => !unixModeOnly.includes(file));
  }
  assert.deepEqual(await session("candidate-preview", path, target), jsonValue(expected));
  assert.equal(await readFile(join(path, ".vesicle/sessions", `${id}.jsonl`), "utf8"), before);
  assert.deepEqual(await content(path), disk);
}

async function checkActive(path: string, leaf: string, owner: string) {
  const all = await records(path);
  const ts = await snapshot(path);
  assert.equal(contentLeafAtOrAbove(all, ts.headUuid ?? undefined), leaf);
  assert.deepEqual(findLatestSelection(all), { forkPointUuid: owner, selectedLeafUuid: leaf });
  assert.deepEqual(await session("snapshot", path), jsonValue(ts));
  assert.deepEqual((await session("candidate-tree", path)).candidateTree, buildCandidateTree(all));
}

async function candidateLane() {
  const path = await project("candidates");
  const linkTarget = join(temp, "outside-manifest");
  await mkdir(linkTarget);
  await write(linkTarget, "keep.txt", "outside\n");
  await symlink(linkTarget, join(path, "workspace/link"), windows ? "junction" : "dir");
  await write(path, "workspace/note.txt", "baseline\n");
  const fork = await append(path, "user", "Fork one");
  await tool(path, fork, "write_file", { path: "workspace/note.txt", content: "alpha\n" });
  await tool(path, fork, "create_directory", { path: "reports/alpha/empty" });
  await session("taint-checkpoint", path, fork);
  const alpha = await append(path, "assistant", "Alpha");
  const alphaDisk = await content(path);
  assert((await ensureCandidatePostState(path, id, { forkPointUuid: fork, leafUuid: alpha }))?.untracked?.includes("workspace/link"));

  // B starts from A's files to exercise creation-order merging of pre-state.
  await append(path, "system", "", undefined, fork);
  await tool(path, fork, "write_file", { path: "workspace/note.txt", content: "beta\n" });
  await tool(path, fork, "create_file", { path: "workspace/b-only.txt", content: "beta only\n" });
  await rm(join(path, "reports/alpha"), { recursive: true });
  const beta = await append(path, "assistant", "Beta");
  const betaDisk = await content(path);
  await comparePreview(path, alpha);
  const switched = await session("candidate-switch", path, alpha);
  assert.equal(switched.restored, true);
  assert.equal(switched.tainted, true);
  assert.deepEqual(switched.untracked, ["workspace/link"]);
  assert.deepEqual(await content(path), alphaDisk);
  await checkActive(path, alpha, fork);
  const events = (await records(path)).slice(-3);
  assert.deepEqual(events.map(record => record.metadata?.kind), ["candidate-file-state", "candidate-file-restored", "candidate-selection"]);
  assert.deepEqual(events.map(record => record.parentUuid), [beta, alpha, alpha]);

  await session("candidate-switch", path, beta);
  assert.deepEqual(await content(path), betaDisk);
  await write(path, "workspace/note.txt", "edited beta\n");
  await write(path, "workspace/z-manual.txt", "manual extra\n");
  const editedBeta = await content(path);
  await session("candidate-switch", path, alpha);
  await session("candidate-switch", path, beta);
  assert.deepEqual(await content(path), editedBeta);
  const betaBundles = (await records(path)).filter(record => record.metadata?.kind === "candidate-file-state"
    && record.metadata.leafUuid === beta);
  assert.equal(betaBundles.length, 2);
  assert(findCandidatePostState(await records(path), beta)?.files["workspace/z-manual.txt"]);

  const baselineCopy = join(temp, "ts-baseline");
  const rustBaseline = join(temp, "rust-baseline");
  for (const destination of [baselineCopy, rustBaseline]) {
    await cp(path, destination, { recursive: true, filter: source => source !== join(path, "workspace/link") });
    await symlink(linkTarget, join(destination, "workspace/link"), windows ? "junction" : "dir");
  }
  assert.deepEqual(await session("fork-baseline", rustBaseline, fork), await restoreForkBaseline(baselineCopy, id, fork));
  assert.deepEqual(await content(rustBaseline), await content(baselineCopy));
  assert.equal(await readFile(join(rustBaseline, "workspace/note.txt"), "utf8"), "baseline\n");
  assert.equal(await readFile(join(rustBaseline, "workspace/z-manual.txt"), "utf8"), "manual extra\n");

  // Fault after at least one real deletion. The old leaf stays selected and
  // its complete, pre-fault bundle is still available for a later return.
  await write(path, "workspace/new-before-fault.txt", "capture before delete\n");
  const preFault = await content(path);
  const priorSelection = findLatestSelection(await records(path));
  await native(["session", "candidate-switch", path, id, alpha, "--fault-after-first-change"], { error: "checkpoint.injected_failure" });
  const failedRecords = await records(path);
  assert.deepEqual(findLatestSelection(failedRecords), priorSelection);
  assert.equal(contentLeafAtOrAbove(failedRecords, (await snapshot(path)).headUuid ?? undefined), beta);
  assert.deepEqual(new Set(failedRecords.slice(-2).map(record => record.metadata?.leafUuid)), new Set([alpha, beta]));
  assert(failedRecords.slice(-2).every(record => record.metadata?.kind === "candidate-file-degraded"));
  assert.notDeepEqual(await content(path), preFault);
  assert(findCandidatePostState(failedRecords, beta)?.files["workspace/new-before-fault.txt"]);
  await session("candidate-switch", path, alpha);
  assert.deepEqual(await content(path), alphaDisk);
  await session("candidate-switch", path, beta);
  assert.deepEqual(await content(path), preFault);

  const nestedFork = await append(path, "user", "Fork two");
  await tool(path, nestedFork, "write_file", { path: "workspace/note.txt", content: "nested one\n" });
  const nestedOne = await append(path, "assistant", "Nested one");
  assert(await ensureCandidatePostState(path, id, { forkPointUuid: nestedFork, leafUuid: nestedOne }));
  await append(path, "system", "", undefined, nestedFork);
  await tool(path, nestedFork, "write_file", { path: "workspace/note.txt", content: "nested two\n" });
  const nestedTwo = await append(path, "assistant", "Nested two");
  await comparePreview(path, nestedOne);
  await session("candidate-switch", path, nestedOne);
  await checkActive(path, nestedOne, nestedFork);
  await session("candidate-switch", path, alpha);
  await checkActive(path, alpha, fork);
  await session("candidate-switch", path, nestedTwo);
  await checkActive(path, nestedTwo, nestedFork);
  assert.equal(await readFile(join(path, "workspace/note.txt"), "utf8"), "nested two\n");
  assert.equal(await readFile(join(linkTarget, "keep.txt"), "utf8"), "outside\n");
  assert.equal((await lstat(join(path, "workspace/link"))).isSymbolicLink(), true);
  // A manifest cannot remove an untracked descendant by deleting its parent.
  await mkdir(join(path, "reports/orphan"));
  await symlink(linkTarget, join(path, "reports/orphan/link"), windows ? "junction" : "dir");
  await write(path, "reports/orphan/remove.txt", "tracked sibling\n");
  const protectedSwitch = await session("candidate-switch", path, alpha);
  assert.deepEqual(protectedSwitch.untracked, ["reports/orphan/link", "workspace/link"]);
  assert.deepEqual(await readdir(join(path, "reports/orphan")), ["link"]);
  assert.equal(await readFile(join(linkTarget, "keep.txt"), "utf8"), "outside\n");
  console.log("Sibling and nested switches, manual recapture, ledger baseline, untracked link, and partial failure retry passed.");
}

async function degradationLane() {
  const path = await project("degradation");
  const fork = await append(path, "user", "Fork");
  await tool(path, fork, "write_file", { path: "workspace/note.txt", content: "trusted alpha\n" });
  const alpha = await append(path, "assistant", "Alpha");
  assert(await ensureCandidatePostState(path, id, { forkPointUuid: fork, leafUuid: alpha }));
  const missing = await append(path, "assistant", "Missing", undefined, fork);
  const legacy = await append(path, "assistant", "Legacy", undefined, fork);
  await append(path, "system", "", {
    kind: "candidate-file-state", version: 1, files: {}, leafUuid: legacy, forkPointUuid: fork,
  }, legacy);
  const malformed = await append(path, "assistant", "Malformed", undefined, fork);
  await append(path, "system", "", {
    kind: "candidate-file-state", version: 2,
    files: { "workspace/../outside": { backup: null, kind: "absent" } }, leafUuid: malformed, forkPointUuid: fork,
  }, malformed);
  await session("candidate-switch", path, alpha);
  for (const target of [missing, legacy, malformed]) {
    await comparePreview(path, target);
    const before = await content(path);
    assert.deepEqual(await session("candidate-switch", path, target), { restored: false, changed: [], reason: "missing" });
    assert.deepEqual(await content(path), before);
    await checkActive(path, target, fork);
    assert.equal((await records(path)).at(-2)?.metadata?.kind, "candidate-file-degraded");
  }
  await session("candidate-switch", path, alpha);
  assert.deepEqual(await native(["session", "candidate-switch", path, id, missing], { disabled: true }),
    { restored: false, changed: [], reason: "disabled" });
  assert.equal((await records(path)).at(-2)?.metadata?.kind, "candidate-file-degraded");
  await session("candidate-switch", path, alpha);
  const all = await records(path);
  for (const leaf of [missing, legacy, malformed]) assert.equal(findCandidatePostState(all, leaf), undefined);
  const invalidEntry = await append(path, "assistant", "File without a backup", undefined, fork);
  await append(path, "system", "", {
    kind: "candidate-file-state", version: 2,
    files: { "workspace/note.txt": { backup: null, kind: "file" } }, leafUuid: invalidEntry, forkPointUuid: fork,
  }, invalidEntry);
  await session("candidate-switch", path, alpha);
  const tree = await session("candidate-tree", path);
  assert(!tree.candidateBundles.some((bundle: { leafUuid: string }) => bundle.leafUuid === invalidEntry));
  assert.equal(await session("candidate-preview", path, invalidEntry), null);
  const before = await content(path);
  assert.deepEqual(await session("candidate-switch", path, invalidEntry), { restored: false, changed: [], reason: "missing" });
  assert.deepEqual(await content(path), before);
  assert.equal(await readFile(join(path, "workspace/note.txt"), "utf8"), "trusted alpha\n");
  console.log("Missing, legacy, malformed, disabled, and unanchored candidates retain conversation-only semantics.");
}

async function modeLane() {
  const path = await project("modes");
  const note = "workspace/note.txt";
  const absolute = join(path, note);
  const fork = await append(path, "user", "File modes");
  await tool(path, fork, "write_file", { path: note, content: "read-only candidate\n" });
  const readOnly = await append(path, "assistant", "Read-only candidate");
  await chmod(absolute, 0o444);
  const bundle = await ensureCandidatePostState(path, id, { forkPointUuid: fork, leafUuid: readOnly });
  assert(bundle);
  bundle.files.workspace = { backup: null, kind: "directory", mode: 0o40755 };
  await append(path, "system", "", bundle, readOnly);
  await chmod(absolute, 0o644);
  await append(path, "system", "", undefined, fork);
  await tool(path, fork, "write_file", { path: note, content: "writable candidate\n" });
  const writable = await append(path, "assistant", "Writable candidate");
  await session("candidate-switch", path, readOnly);
  assert.equal((await lstat(absolute)).mode & 0o200, 0);
  assert.deepEqual(await session("candidate-preview", path, readOnly), {
    filesChanged: [], insertions: 0, deletions: 0,
  });
  await session("candidate-switch", path, writable);
  assert.equal((await lstat(absolute)).mode & 0o200, 0o200);
  assert.equal(await readFile(absolute, "utf8"), "writable candidate\n");
}

async function corpusLane() {
  const fixture = join(corpus, "candidate-file-history/project");
  const rust = join(temp, "rust-corpus");
  const ts = join(temp, "ts-corpus");
  await cp(fixture, rust, { recursive: true });
  await cp(fixture, ts, { recursive: true });
  const before = await records(ts);
  const from = findLatestSelection(before)!.selectedLeafUuid;
  const to = before.find(record => record.role === "assistant" && record.content === "Candidate beta.")!.uuid;
  const fork = ownerForkOfLeaf(before, from)!;
  // The corpus carries Unix directory modes. TS reports a mode change on
  // Windows for workspace/ even though Windows cannot represent those bits.
  const unixModeOnly = windows ? ["workspace"] : [];
  await comparePreview(rust, to, unixModeOnly);
  const expected = await switchCandidateFileState(ts, id, { forkPointUuid: fork, fromLeaf: from, toLeaf: to });
  await appendCandidateSelection(ts, id, { forkPointUuid: fork, selectedLeafUuid: to });
  if (windows) {
    assert(expected.changed.includes("workspace"));
    expected.changed = expected.changed.filter(path => path !== "workspace");
  }
  assert.deepEqual(await session("candidate-switch", rust, to), expected);
  assert.deepEqual(await content(rust), await content(ts));
  await checkActive(rust, to, fork);
  assert.deepEqual((await snapshot(rust)).messages, (await snapshot(ts)).messages);
  console.log("The original TypeScript candidate corpus replays through the Rust CLI on a separate copy.");
}

const disabled = process.env.VESICLE_DISABLE_FILE_CHECKPOINTING;
try {
  process.env.VESICLE_DISABLE_FILE_CHECKPOINTING = "0";
  await mkdir(join(temp, "bundle"));
  await Promise.all([
    cp(resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", exe), binary),
    ...["harness-manifest.json", "assets", "host-assets"].map(name =>
      cp(join(root, name), join(temp, "bundle", name), { recursive: true })),
  ]);
  await rewindLane();
  await candidateLane();
  await degradationLane();
  await modeLane();
  await corpusLane();
} finally {
  if (disabled === undefined) delete process.env.VESICLE_DISABLE_FILE_CHECKPOINTING;
  else process.env.VESICLE_DISABLE_FILE_CHECKPOINTING = disabled;
  await rm(temp, { recursive: true, force: true });
  assert.deepEqual(await treeManifest(corpus), originalCorpus);
}
