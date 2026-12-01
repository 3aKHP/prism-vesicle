import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import cases from "../../../tests/fixtures/migration/oracle/cases.json";
import { composeSystemPrompt } from "../../../src/core/prompt/loader";
import manifest from "../../../harness-manifest.json";
import { buildProbe, executeProbe } from "./rust-probe-command";

const executable = await buildProbe("vesicle-provider-probe");
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-harness-"));
const promptPaths = manifest.promptBindings.etl;
const sections = await Promise.all(promptPaths.map(async path => ({
  path,
  text: await readFile(path, "utf8"),
  source: "bundled" as const,
})));
const system = composeSystemPrompt({ sections });
const manifestSha256 = new Bun.CryptoHasher("sha256").update(await Bun.file("harness-manifest.json").bytes()).digest("hex");

async function run(args: string[], expectedError?: string) {
  const result = await executeProbe(executable, args);
  assert.equal(result.timedOut, false);
  if (expectedError) {
    assert.equal(result.exit, 1);
    assert.equal(result.stdout, "");
    assert.deepEqual(JSON.parse(result.stderr), { error: expectedError });
    return;
  }
  assert.equal(result.exit, 0, result.stderr);
  return JSON.parse(result.stdout);
}

try {
  for (const mode of ["confirm", "reject", "undeclared", "allow"] as const) {
    const tool = mode === "allow";
    const fixture = tool ? cases["tool-loop"] : cases.gate;
    const proposal = fixture.responses[0]!;
    const call = proposal.tool!;
    const root = join(sandbox, mode);
    const args = JSON.stringify(mode === "undeclared" ? { ...call.arguments, gate: "invented-gate" } : call.arguments);
    const wireCall = { id: call.id, type: "function", function: { name: call.name, arguments: args } };
    let requests = 0;
    const server = Bun.serve({ hostname: "127.0.0.1", port: 0, async fetch(request) {
      const body = await request.json();
      requests++;
      const input = [{ role: "system", content: system }, { role: "user", content: fixture.prompt }];
      let delta: object;
      if (requests === 1) {
        assert.deepEqual(body.tools.map((tool: { function: { name: string } }) => tool.function.name), ["write_file", "request_confirmation"]);
        assert.deepEqual(body.tools[1].function.parameters.properties.gate.enum, ["blueprint-confirmation", "phase-confirmation"]);

        assert.deepEqual(body.messages, input);
        delta = { content: proposal.content, tool_calls: [{ index: 0, ...wireCall }] };
      } else {
        assert.equal(requests, 2);
        assert.equal(body.tools, undefined);
        const journal = (await readFile(join(root, "probe-session.jsonl"), "utf8")).trimEnd().split("\n").map(line => JSON.parse(line));
        assert.deepEqual(journal[0].harness, { id: manifest.id, version: manifest.version, manifestSha256, engine: "etl" });
        const result = journal[3].content;
        assert.equal(journal[3].id, call.id);
        if (tool) {
          assert.deepEqual(JSON.parse(result), { ok: true, result: "Wrote workspace/note.txt" });
          assert.equal(await readFile(join(root, cases["tool-loop"].expected.file), "utf8"), cases["tool-loop"].expected.content);
        } else {
          const expected = mode === "confirm" ? "Confirmed. Proceed to the next phase."
            : "User rejected proceeding for now without specific feedback. Ask what should change or discuss the blocked decision before retrying.";
          assert.deepEqual(JSON.parse(result), { ok: true, result: expected });
          assert.equal(existsSync(join(root, "workspace")), false);
        }
        assert.deepEqual(body.messages, [...input,
          { role: "assistant", content: proposal.content || null, tool_calls: [wireCall] },
          { role: "tool", tool_call_id: call.id, content: result },
          ...(tool ? [] : [{ role: "user", content: `[gate:${cases.gate.expected.gate} resolved as ${mode}]` }]),
        ]);
        delta = { content: tool ? cases["tool-loop"].expected.reply : "Gate decision received." };
      }
      return new Response(`data: ${JSON.stringify({ choices: [{ index: 0, delta, finish_reason: requests === 1 ? "tool_calls" : "stop" }] })}\n\ndata: [DONE]\n\n`, {
        headers: { "Content-Type": "text/event-stream" },
      });
    } });
    try {
      const port = String(server.port);
      const start = ["start-etl", port, root, fixture.prompt];
      if (mode === "undeclared") {
        await run(start, "host.undeclared_gate");
        await run(["decide", root, call.id, "confirm"], "host.no_pending_decision");
        assert.equal(requests, 1);
      } else {
        assert.deepEqual((await run(start)).call, { id: call.id, name: call.name, arguments: args });
        await run(["decide", root, call.id, tool ? "confirm" : "allow"], "host.decision_kind_mismatch");
        if (tool) {
          const path = join(root, "probe-session.jsonl");
          const original = await readFile(path, "utf8");
          const [startLine, ...rest] = original.split("\n");
          const startRecord = JSON.parse(startLine!);
          delete startRecord.harness;
          await writeFile(path, [JSON.stringify(startRecord), ...rest].join("\n"));
          await run(["decide", root, call.id, "allow"], "host.invalid_journal");
          assert.equal(existsSync(join(root, "workspace")), false);
          await writeFile(path, original);
        }
        await run(["decide", root, call.id, mode]);
        const response = await run(["resume", port, root]);
        assert.equal(response.reply, tool ? cases["tool-loop"].expected.reply : "Gate decision received.");
        assert.equal(requests, 2);
      }
      console.log(`etl-${mode}: passed`);
    } finally { await server.stop(true); }
  }
} finally { await rm(sandbox, { recursive: true, force: true }); }
