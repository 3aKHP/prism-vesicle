import assert from "node:assert/strict";
import { readChatCompletionStream } from "../../../src/providers/openai-chat/stream";
import cases from "../../../tests/fixtures/migration/oracle/cases.json";
import { buildProbe, executeProbe } from "./rust-probe-command";

const binary = await buildProbe("vesicle-provider-probe");
const fixture = cases["tool-loop"];
const call = fixture.responses[0]!.tool!;
const args = JSON.stringify(call.arguments);
const event = (delta: object, finish: string | null = null) => `data: ${JSON.stringify({ choices: [{ index: 0, delta, finish_reason: finish }] })}\r\n\r\n`;
const done = "data: [DONE]\r\n\r\n";
const start = event({ role: "assistant", tool_calls: [{ index: 0, id: call.id, type: "function", function: { name: call.name, arguments: args.slice(0, 8) } }] });
const finish = event({ tool_calls: [{ index: 0, function: { arguments: args.slice(8) } }] }, "tool_calls");
const text = "记下了。";
const contentType = { "Content-Type": "text/event-stream; charset=utf-8" };

type Scenario = { name: string; body: string; expected?: object; error?: string; keepOpen?: boolean; splitBytes?: boolean };
const scenarios: Scenario[] = [
  { name: "fragmented-call", keepOpen: true, body: start + finish + done, expected: { content: "", toolCalls: [{ id: call.id, name: call.name, arguments: args }], finishReason: "tool_calls" } },
  { name: "text", body: event({ content: text }, "stop") + done, expected: { content: text, toolCalls: [], finishReason: "stop" } },
  { name: "extensions-and-terminal-tail", body: "x-extension: 1\n\ndata:\n\n" + event({ content: text }, "stop") + done + "x-extension: ignored\n\n", expected: { content: text, toolCalls: [], finishReason: "stop" } },
  { name: "utf8-and-crlf-split", splitBytes: true, body: event({ content: text }, "stop") + done, expected: { content: text, toolCalls: [], finishReason: "stop" } },
  { name: "eof-after-finish", body: start + finish, error: "probe.missing_terminal" },
  { name: "eof-mid-call", body: start, error: "probe.missing_terminal" },
  { name: "invalid-arguments", body: start + event({}, "tool_calls") + done, error: "probe.invalid_call" },
  ...["call\u0000id", "x".repeat(513)].map((id, index) => ({
    name: index === 0 ? "embedded-nul-id" : "oversized-id",
    body: event({ tool_calls: [{ index: 0, id, type: "function", function: { name: call.name, arguments: args } }] }, "tool_calls") + done,
    error: "probe.invalid_call",
  })),
  { name: "provider-error-after-call", body: start + finish + 'data: {"error":{"message":"synthetic failure"}}\n\n' + done, error: "probe.provider_error" },
  { name: "stream-limit", body: ":" + "x".repeat(256 * 1024) + "\n\n" + start + finish + done, error: "probe.invalid_stream" },
];

for (const scenario of scenarios) {
  let requests = 0;
  const server = Bun.serve({ hostname: "127.0.0.1", port: 0, async fetch(request) {
    requests++;
    assert.equal(request.method, "POST");
    assert.equal(new URL(request.url).pathname, "/v1/chat/completions");
    const body = await request.json();
    assert.equal(body.stream, true);
    assert.equal(body.model, "oracle-model");
    assert.deepEqual(body.messages, [{ role: "user", content: fixture.prompt }]);
    assert.equal(body.tools[0].function.name, call.name);
    assert.equal(request.headers.get("authorization"), null);
    if (scenario.keepOpen) {
      // The completed call must become observable at [DONE] even while HTTP stays open.
      const encoder = new TextEncoder();
      const stream = new ReadableStream<Uint8Array>({
        start(controller) { controller.enqueue(encoder.encode(scenario.body)); },
      });
      return new Response(stream, { headers: contentType });
    }
    if (scenario.splitBytes) {
      const bytes = new TextEncoder().encode(scenario.body);
      let offset = 0;
      return new Response(new ReadableStream({
        async pull(controller) {
          if (offset === bytes.length) { controller.close(); return; }
          await Bun.sleep(1);
          controller.enqueue(bytes.subarray(offset, ++offset));
        },
      }), { headers: contentType });
    }
    return new Response(scenario.body, { headers: contentType });
  } });
  try {
    const result = await executeProbe(binary, [String(server.port)]);
    assert.equal(requests, 1, "one request with no replay");
    assert.equal(result.timedOut, false);
    if (scenario.expected) {
      assert.equal(result.exit, 0, result.stderr);
      assert.equal(result.stderr, "");
      const observed = JSON.parse(result.stdout);
      assert.deepEqual(observed, scenario.expected);
      let completed = false;
      for await (const item of readChatCompletionStream(new Response(scenario.body), "fixture")) {
        if (item.type !== "complete") continue;
        const { content, toolCalls, finishReason } = item.response;
        assert.deepEqual(observed, { content, toolCalls: toolCalls ?? [], finishReason });
        completed = true;
      }
      assert(completed, "the TS reference must emit its terminal response");
    } else {
      assert.equal(result.exit, 1);
      assert.equal(result.stdout, "", "failed attempts must expose no tool proposal");
      assert.deepEqual(JSON.parse(result.stderr), { error: scenario.error });
    }
    console.log(`${scenario.name}: passed`);
  } finally { await server.stop(true); }
}
