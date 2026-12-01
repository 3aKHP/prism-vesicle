import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, symlink } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import cases from "../../../tests/fixtures/migration/oracle/cases.json";
import { buildProbe, executeProbe } from "./rust-probe-command";

const binary = await buildProbe("vesicle-provider-probe");
const fixture = cases["tool-loop"];
const call = fixture.responses[0]!.tool!;
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-host-"));
const frame = (delta: object, finish_reason: string) => `data: ${JSON.stringify({ choices: [{ index: 0, delta, finish_reason }] })}\n\n`;
const done = "data: [DONE]\n\n";

async function run(args: string[], error?: string) {
  const { exit, stdout, stderr, timedOut } = await executeProbe(binary, args);
  assert.equal(timedOut, false);
  assert.equal(exit, error ? 1 : 0, stderr);
  if (error) {
    assert.equal(stdout, "");
    assert.deepEqual(JSON.parse(stderr), { error });
  } else {
    assert.equal(stderr, "");
    return JSON.parse(stdout);
  }
}

try {
  for (const mode of ["allow", "deny", "incomplete", "escape", "redirected-workspace", "continuation-failure"] as const) {
    const root = join(sandbox, mode);
    const artifact = join(root, fixture.expected.file);
    const journal = () => readFile(join(root, "probe-session.jsonl"), "utf8");
    const args = JSON.stringify({ ...call.arguments, ...(mode === "escape" ? { path: "../outside.txt" } : {}) });
    const expectedCall = { id: call.id, name: call.name, arguments: args };
    const wireCall = { id: call.id, type: "function", function: { name: call.name, arguments: args } };
    let requests = 0;
    let beforeResume: string | undefined;
    const server = Bun.serve({ hostname: "127.0.0.1", port: 0, async fetch(request) {
      requests++;
      const body = await request.json();
      assert.equal(body.stream, true);
      assert.equal(new URL(request.url).pathname, "/v1/chat/completions");
      let response: string;
      if (requests === 1) {
        assert.deepEqual(body.messages, [{ role: "user", content: fixture.prompt }]);
        response = frame({ tool_calls: [{ index: 0, ...wireCall }] }, "tool_calls") + (mode === "incomplete" ? "" : done);
      } else {
        assert.equal(requests, fixture.expected.requests, "duplicate continuation");
        assert(beforeResume);
        if (mode === "allow") {
          // This process holds the journal lock until its terminal reply is saved.
          await run(["resume", String(new URL(request.url).port), root], "host.busy");
        }
        const raw = await journal();
        assert(raw.startsWith(beforeResume), "the original records must remain byte-identical");
        const records = raw.trimEnd().split("\n").map(line => JSON.parse(line));
        assert.deepEqual(records.map(r => r.event), ["start", "proposal", "decision", "toolResult", "continuing"]);
        assert.deepEqual(records[1].call, expectedCall);
        assert.equal(records[2].id, call.id);
        assert.equal(records[2].allow, mode !== "deny");
        assert.equal(records[3].id, call.id);
        const toolResult = records[3].content;
        if (mode === "deny") {
          assert.equal(JSON.parse(toolResult).ok, false);
          assert.equal(existsSync(artifact), false);
        } else {
          assert.deepEqual(JSON.parse(toolResult), { ok: true, result: "Wrote workspace/note.txt" });
          assert.deepEqual(await readFile(artifact), Buffer.from(fixture.expected.content));
        }
        assert.deepEqual(body.messages, [
          { role: "user", content: fixture.prompt },
          { role: "assistant", content: null, tool_calls: [wireCall] },
          { role: "tool", tool_call_id: call.id, content: toolResult },
        ]);
        response = frame({ content: mode === "deny" ? "Request denied." : fixture.expected.reply }, "stop")
          + (mode === "continuation-failure" ? "" : done);
      }
      return new Response(response, { headers: { "Content-Type": "text/event-stream" } });
    } });
    try {
      const port = String(server.port);
      const start = ["start", port, root];
      const decide = ["decide", root, call.id, mode === "deny" ? "deny" : "allow"];
      const resume = ["resume", port, root];
      if (mode === "incomplete" || mode === "escape") {
        await run(start, mode === "incomplete" ? "probe.missing_terminal" : "host.unsupported_call");
        assert.deepEqual(JSON.parse(await journal()), { event: "start", prompt: fixture.prompt });
        await run(decide, "host.no_pending_decision");
        assert.equal(requests, 1);
        assert.equal(existsSync(artifact), false);
        assert.equal(existsSync(join(sandbox, "outside.txt")), false);
      } else {
        assert.deepEqual(await run(start), { status: "pending", call: expectedCall });
        const pending = await journal();
        await run(start, "host.new_project_required");
        await run(["decide", root, "wrong-id", "allow"], "host.decision_mismatch");
        await run(resume, "host.no_paired_result");
        assert.equal(await journal(), pending);
        assert.equal(existsSync(artifact), false);
        if (mode === "redirected-workspace") {
          const outside = join(sandbox, "outside");
          await mkdir(outside);
          await symlink(outside, join(root, "workspace"), process.platform === "win32" ? "junction" : "dir");
          await run(decide, "host.fresh_workspace_required");
          await run(decide, "host.no_pending_decision");
          await run(resume, "host.no_paired_result");
          assert.equal(existsSync(join(outside, "note.txt")), false);
          assert.equal(requests, 1);
        } else {
          assert.deepEqual(await run(decide), { status: "decided", id: call.id, allowed: mode !== "deny" });
          beforeResume = await journal();
          assert(beforeResume.startsWith(pending));
          await run(decide, "host.no_pending_decision");
          assert.equal(await journal(), beforeResume);
          if (mode === "continuation-failure") {
            await run(resume, "probe.missing_terminal");
            await run(resume, "host.indeterminate_continuation");
          } else {
            const expected = { status: "complete", reply: mode === "deny" ? "Request denied." : fixture.expected.reply };
            assert.deepEqual(await run(resume), expected);
            const completed = await journal();
            assert(completed.startsWith(beforeResume));
            assert.deepEqual(JSON.parse(completed.trimEnd().split("\n").at(-1)!), { event: "reply", content: expected.reply });
            assert.deepEqual(await run(resume), expected);
            assert.equal(await journal(), completed);
          }
          assert.equal(requests, fixture.expected.requests);
        }
      }
      console.log(`${mode}: passed`);
    } finally { await server.stop(true); }
  }
} finally { await rm(sandbox, { recursive: true, force: true }); }
