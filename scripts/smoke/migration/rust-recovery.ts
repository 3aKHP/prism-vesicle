import assert from "node:assert/strict";
import { cp, mkdtemp, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { treeManifest } from "./harness";

const corpus = resolve("tests/fixtures/migration/corpus");
const session = ".vesicle/sessions/fixture.jsonl";
const selection = ".vesicle/candidate-recovery.json";
const note = "workspace/candidate.txt";
const beta = "f5cd158a-acd7-49c3-a8d2-9caa972ff67a";
const binary = resolve("target/debug", process.platform === "win32" ? "vesicle-rust-dev.exe" : "vesicle-rust-dev");
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-recovery-"));
const before = await treeManifest(corpus);

async function restore(source: string, copy: string, error?: string, stage = false) {
  const args = [binary, "restore-candidate", source, copy, beta, ...(stage ? ["--stage-only"] : [])];
  const child = Bun.spawn(args, { stdout: "pipe", stderr: "pipe" });
  const timeout = setTimeout(() => child.kill(), 10_000);
  try {
    const [exit, stdout, stderr] = await Promise.all([child.exited, new Response(child.stdout).text(), new Response(child.stderr).text()]);
    assert.equal(exit, error ? 1 : 0, stderr);
    if (error) {
      assert.equal(stdout, "");
      assert.equal(JSON.parse(stderr).error, error);
      return;
    }
    assert.equal(stderr, "");
    return JSON.parse(stdout);
  } finally { clearTimeout(timeout); }
}

try {
  // Compose both compatibility fixtures in a temporary copy. The original
  // TS file history and PNG are preserved byte-for-byte in the final check.
  const source = join(sandbox, "source"), copy = join(sandbox, "copy"), damaged = join(sandbox, "damaged");
  const applied = join(sandbox, "applied");
  const midWrite = join(sandbox, "mid-write");
  await cp(join(corpus, "candidate-file-history/project"), source, { recursive: true });
  const attachment = join(corpus, "attachment/project");
  await cp(join(attachment, ".vesicle/attachments"), join(source, ".vesicle/attachments"), { recursive: true });
  const images = (await readFile(join(attachment, session), "utf8")).trimEnd().split("\n")
    .map(line => JSON.parse(line)).find(record => record.metadata?.images).metadata.images;
  const records = (await readFile(join(source, session), "utf8")).trimEnd().split("\n").map(line => JSON.parse(line));
  records.find(record => record.role === "user").metadata.images = images;
  const originalSession = records.map(record => JSON.stringify(record)).join("\n") + "\n";
  await writeFile(join(source, session), originalSession);
  await cp(source, copy, { recursive: true });
  await cp(source, damaged, { recursive: true });
  await cp(source, applied, { recursive: true });
  await cp(source, midWrite, { recursive: true });
  const sourceBefore = await treeManifest(source);
  if (process.platform === "linux") {
    const failure = Bun.spawn(["python3", "-c", [
      "import os, resource, signal, sys",
      "resource.setrlimit(resource.RLIMIT_FSIZE, (20, 20))",
      "signal.signal(signal.SIGXFSZ, signal.SIG_DFL)",
      "os.execv(sys.argv[1], sys.argv[1:])",
    ].join("\n"), binary, "restore-candidate", source, midWrite, beta], { stdout: "ignore", stderr: "ignore" });
    assert.notEqual(await failure.exited, 0);
    assert.equal(await Bun.file(join(midWrite, ".vesicle/candidate-recovery.pending")).exists(), false);
    assert.equal(await readFile(join(midWrite, note), "utf8"), "alpha\n");
    assert.equal((await restore(source, midWrite)).activeLeaf, beta);
    console.log("Linux write-size failure during pending marker: passed.");
  } else {
    console.log("Linux file-size resource limit lane: skipped on this platform.");
  }
  await restore(source, source, "recovery.separate_copy_required");
  await writeFile(join(damaged, images[0].path), "broken");
  const damagedBefore = await treeManifest(damaged);
  await restore(source, damaged, "attachment.size_mismatch");
  assert.deepEqual(await treeManifest(damaged), damagedBefore);
  await restore(source, copy, "recovery.interrupted_after_stage", true);
  assert.equal(await readFile(join(copy, note), "utf8"), "alpha\n");
  assert.equal(await Bun.file(join(copy, selection)).exists(), false);
  assert.equal(await readFile(join(copy, session), "utf8"), originalSession);
  const result = await restore(source, copy);
  assert.equal(result.activeLeaf, beta);
  assert.equal(result.previousLeaf, "142a72a6-dd6a-4977-ae99-ea96aa7789e1");
  assert.deepEqual(JSON.parse(await readFile(join(copy, selection), "utf8")), result);
  assert.equal(await readFile(join(copy, note), "utf8"), "beta\n");
  if (process.platform !== "win32") assert.equal((await stat(join(copy, note))).mode & 0o777, 0o644);
  assert.equal(await readFile(join(copy, session), "utf8"), originalSession);
  await restore(source, applied, "recovery.interrupted_after_stage", true);
  // Reproduce termination after the artifact rename and before commit.
  await rename(join(applied, "workspace/.candidate-recovery.stage"), join(applied, note));
  assert.equal(await Bun.file(join(applied, selection)).exists(), false);
  await restore(source, applied, "recovery.interrupted_after_stage", true);
  assert.equal(await Bun.file(join(applied, selection)).exists(), false);
  assert.deepEqual(await restore(source, applied), result);
  assert.equal(await readFile(join(applied, note), "utf8"), "beta\n");
  const selected = await treeManifest(copy);
  assert.deepEqual(await restore(source, copy), result);
  assert.deepEqual(await treeManifest(copy), selected);
  await writeFile(join(copy, note), "user edit\n");
  await restore(source, copy, "recovery.artifact_changed");
  assert.equal(await readFile(join(copy, note), "utf8"), "user edit\n");
  assert.deepEqual(await treeManifest(source), sourceBefore);
  assert.deepEqual(await treeManifest(corpus), before);
  console.log("Candidate manifest, attachment, staged interruption, retry, active bytes and original preservation: passed.");
} finally { await rm(sandbox, { recursive: true, force: true }); }
