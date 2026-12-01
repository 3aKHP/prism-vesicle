import assert from "node:assert/strict";
import { mkdir, mkdtemp, open, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { loadConfigForSelection } from "../../src/config/providers";
import { buildProbe, executeProbe } from "../smoke/migration/rust-probe-command";

const hash = (data: string | Uint8Array) => new Bun.CryptoHasher("sha256").update(data).digest("hex");
let reserved = false;
const expected = { path: "workspace/note.txt", content: "alpha\n" };

async function main() {
  assert.equal(process.argv.length, 2, "Run from the committed migration checkout.");
  const config = await loadConfigForSelection({ provider: "deepseek", model: "deepseek-v4-flash" });
  assert.equal(config.provider, "openai-chat-compatible");
  assert(config.apiKey && config.apiKeyLabel);
  const label = config.apiKeyLabel.toUpperCase();
  const childEnv = Object.fromEntries(Object.entries(process.env).filter(([key, value]) =>
    key.toUpperCase() !== label && value !== config.apiKey));
  const status = Bun.spawnSync(["git", "status", "--porcelain"], { env: childEnv });
  assert.equal(status.exitCode, 0);
  assert.equal(status.stdout.toString().trim(), "", "Commit the exact tested source first.");
  const head = Bun.spawnSync(["git", "rev-parse", "HEAD"], { env: childEnv });
  assert.equal(head.exitCode, 0);
  const sourceSha = head.stdout.toString().trim();
  const worktrees = Bun.spawnSync(["git", "worktree", "list", "--porcelain", "-z"], { env: childEnv });
  assert.equal(worktrees.exitCode, 0);
  const primary = worktrees.stdout.toString().split("\0")[0]!;
  assert(primary.startsWith("worktree "));
  const reportDir = resolve(primary.slice("worktree ".length), "dev/reports/rust-pivot/S1/provider-live");
  const binary = await buildProbe("vesicle-provider-probe", childEnv);
  const binarySha256 = hash(await Bun.file(binary).bytes());
  const stdin = JSON.stringify({ baseUrl: config.baseUrl, model: config.model, apiKey: config.apiKey });

  await mkdir(reportDir, { recursive: true });
  // Two reservations are consumed together. A stale or partial file blocks any
  // repeat without a new, recorded authorization.
  const budget = await open(join(reportDir, "reservation.json"), "wx").catch((error: unknown) => {
    if (typeof error === "object" && error && "code" in error && error.code === "EEXIST") {
      reserved = true;
    }
    throw error;
  });
  reserved = true;
  try {
    await budget.writeFile(JSON.stringify({ sourceSha, binarySha256, reservedGenerations: 2, maximumOutputTokensPerGeneration: 256, deadlineSecondsPerGeneration: 25 }) + "\n");
    await budget.sync();
  } finally { await budget.close(); }

  const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-live-"));
  const project = join(sandbox, "project");
  const journal = join(project, "probe-session.jsonl");
  const results: Array<{ step: string | undefined; exit: number; error?: string }> = [];
  async function step(args: string[], sendCredentials = false) {
    const result = await executeProbe(binary, args, sendCredentials ? stdin : undefined, childEnv);
    let code: string | undefined;
    if (result.exit !== 0 || result.timedOut) {
      try {
        const candidate = JSON.parse(result.stderr).error;
        if (typeof candidate === "string" && /^(?:probe|host|live|harness)\.[a-z_]+$/.test(candidate)) code = candidate;
      } catch { /* report without raw provider or process data */ }
      code ??= result.timedOut ? "probe.timeout" : "probe.process_failed";
    }
    results.push({ step: args[0], exit: result.exit, error: code });
    if (code) throw new Error("Native acceptance step failed.");
    return JSON.parse(result.stdout);
  }

  let completed = false;
  try {
    const pending = await step(["start-etl-live", project], true);
    assert(pending.status === "pending" && typeof pending.call?.id === "string" && pending.call.name === "write_file");
    assert.deepEqual(JSON.parse(pending.call.arguments), expected);
    await step(["decide", project, pending.call.id, "allow"]);
    const bytes = await Bun.file(join(project, expected.path)).bytes();
    assert.equal(hash(bytes), hash(expected.content));
    const prefix = await readFile(journal, "utf8");
    const records = prefix.trimEnd().split("\n").map(line => JSON.parse(line));
    assert.equal(records.at(-1)?.event, "toolResult");
    assert.equal(records.at(-1)?.id, pending.call.id);
    assert.deepEqual(JSON.parse(records.at(-1)?.content), { ok: true, result: "Wrote workspace/note.txt" });
    const response = await step(["resume-live", project], true);
    assert.deepEqual(response, { status: "complete", reply: "Note written." });
    const final = await readFile(journal, "utf8");
    assert(final.startsWith(prefix));
    // The native journal binds its completed reply. Replaying it consumes no generation.
    assert.deepEqual(await step(["resume-live", project], true), response);
    assert.equal(await readFile(journal, "utf8"), final);
    completed = true;
  } finally {
    try {
      await writeFile(join(reportDir, "result.json"), JSON.stringify({
        sourceSha, binarySha256, status: completed ? "passed" : "failed", results,
        artifactSha256: completed ? hash(expected.content) : null,
        checked: completed ? ["exact fixture arguments", "artifact bytes", "paired durable result", "append-only continuation", "completed replay"] : [],
      }, null, 2) + "\n", { flag: "wx" });
    } finally {
      await rm(sandbox, { recursive: true, force: true });
    }
  }
  console.log("Bounded Rust ETL provider acceptance passed.");
}

main().catch(() => {
  console.error(reserved
    ? "Bounded Rust ETL provider acceptance stopped. See its sanitized evidence. The reservation remains consumed."
    : "Bounded Rust ETL provider acceptance unavailable before reservation.");
  process.exitCode = 1;
});
