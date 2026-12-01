import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { createInterface } from "node:readline/promises";

const [binaryArg, mode] = process.argv.slice(2);
assert(binaryArg, "Supply the provider executable path from the package manifest.");
assert(mode === undefined || mode === "--automated", "Use --automated for the non-interactive lane.");
const binary = resolve(binaryArg);
const input = mode === "--automated" ? undefined : createInterface({ input: process.stdin, output: process.stdout });
const scratch = await mkdtemp(join(tmpdir(), "vesicle-h1-"));
const expectedFile = "workspace/note.txt";
const expectedBytes = "alpha\n";
const expectedReply = "已收到决定。";

async function run(args: string[]) {
  const child = Bun.spawn([binary, ...args], { stdin: "ignore", stdout: "pipe", stderr: "pipe" });
  const timer = setTimeout(() => child.kill(), 10_000);
  try {
    const [status, stdout, stderr] = await Promise.all([child.exited, new Response(child.stdout).text(), new Response(child.stderr).text()]);
    assert.equal(status, 0, stderr);
    return JSON.parse(stdout);
  } finally { clearTimeout(timer); }
}

try {
  for (const decision of ["allow", "confirm"] as const) {
    let requests = 0;
    const root = join(scratch, decision);
    const proposal = decision === "allow"
      ? { id: "h1-write", name: "write_file", arguments: JSON.stringify({ path: expectedFile, content: expectedBytes }) }
      : { id: "h1-gate", name: "request_confirmation", arguments: JSON.stringify({ gate: "blueprint-confirmation", summary: "H1 合成蓝图" }) };
    const server = Bun.serve({ hostname: "127.0.0.1", port: 0, async fetch(request) {
      requests++;
      const wire = await request.json();
      assert.equal(wire.stream, true);
      let delta: object;
      if (requests === 1) {
        assert.equal(wire.messages[0].role, "system");
        delta = { tool_calls: [{ index: 0, id: proposal.id, type: "function", function: { name: proposal.name, arguments: proposal.arguments } }] };
      } else {
        assert.equal(requests, 2);
        const records = (await readFile(join(root, "probe-session.jsonl"), "utf8")).trimEnd().split("\n").map(line => JSON.parse(line));
        const paired = records.find(record => record.event === "toolResult");
        assert.equal(paired.id, proposal.id);
        assert(wire.messages.some((message: { role: string; tool_call_id?: string; content?: string }) =>
          message.role === "tool" && message.tool_call_id === proposal.id && message.content === paired.content));
        delta = { content: expectedReply };
      }
      const frame = JSON.stringify({ choices: [{ index: 0, delta, finish_reason: requests === 1 ? "tool_calls" : "stop" }] });
      return new Response(`data: ${frame}\n\ndata: [DONE]\n\n`, { headers: { "Content-Type": "text/event-stream" } });
    } });
    try {
      const port = String(server.port);
      const pending = await run(["start-etl", port, root, "H1 合成任务"]);
      assert.deepEqual(pending.call, proposal);
      if (input) {
        console.log("Rust 进程已退出。已保存的调用如下。", pending.call);
        assert.equal((await input.question(`输入 ${decision} 以在新进程中处理调用 > `)).trim(), decision);
      }
      await run(["decide", root, proposal.id, decision]);
      if (decision === "allow") assert.equal(await readFile(join(root, expectedFile), "utf8"), expectedBytes);
      const result = await run(["resume", port, root]);
      assert.equal(result.reply, expectedReply);
      assert.equal(requests, 2);
      console.log(`${decision} · 新进程续跑返回 ${result.reply}`);
    } finally { await server.stop(true); }
  }
} finally {
  input?.close();
  await rm(scratch, { recursive: true, force: true });
}
