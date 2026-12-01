import assert from "node:assert/strict";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import cases from "../../../tests/fixtures/migration/oracle/cases.json";
import { buildProbe, executeProbe } from "./rust-probe-command";

const binary = await buildProbe("vesicle-provider-probe");
const fixture = cases["tool-loop"];
const call = fixture.responses[0]!.tool!;
const argumentsText = JSON.stringify(call.arguments);
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-ws-"));
const item = { id: "item", type: "function_call", name: call.name, call_id: call.id, arguments: argumentsText, status: "completed" };
const prefix = [
  { type: "response.created", response: { id: "response", status: "in_progress", output: [] } },
  { type: "response.output_item.added", output_index: 0, item: { ...item, arguments: "", status: "in_progress" } },
  { type: "response.function_call_arguments.delta", output_index: 0, item_id: item.id, delta: argumentsText.slice(0, 8) },
];
const rest = [
  { type: "response.function_call_arguments.delta", output_index: 0, item_id: item.id, delta: argumentsText.slice(8) },
  { type: "response.function_call_arguments.done", output_index: 0, item_id: item.id, arguments: argumentsText },
  { type: "response.output_item.done", output_index: 0, item },
];

try {
  for (const scenario of ["complete", "delta-close", "item-close", "mismatch", "incomplete-item", "failed-creation", "cancel"] as const) {
    const root = join(sandbox, scenario);
    let requests = 0;
    const staged = Promise.withResolvers<void>();
    const sockets = new Set<Bun.ServerWebSocket<undefined>>();
    const server = Bun.serve({
      hostname: "127.0.0.1", port: 0,
      fetch(request, server) {
        assert.equal(new URL(request.url).pathname, "/v1/responses");
        if (server.upgrade(request)) return;
        return new Response(null, { status: 400 });
      },
      websocket: {
        open(socket) { sockets.add(socket); },
        close(socket) { sockets.delete(socket); },
        pong(_socket, message) {
          if (scenario === "cancel" && Buffer.from(message).toString() === "partial-round") staged.resolve();
        },
        message(socket, message) {
          requests++;
          assert.equal(requests, 1);
          assert.equal(typeof message, "string");
          const request = JSON.parse(message as string);
          assert.equal(request.type, "response.create");
          assert.deepEqual(request.input, [{ role: "user", content: fixture.prompt }]);
          if (scenario === "failed-creation") {
            socket.send(JSON.stringify({ ...prefix[0], response: { id: "response", status: "failed" } }));
            return;
          }
          for (const event of prefix) socket.send(JSON.stringify(event));
          if (scenario === "cancel") { socket.ping("partial-round"); return; }
          if (scenario === "delta-close") { socket.close(1000); return; }
          const doneItem = scenario === "incomplete-item" ? { ...item, status: "incomplete" } : item;
          for (const event of rest) socket.send(JSON.stringify(event.type === "response.output_item.done" ? { ...event, item: doneItem } : event));
          if (scenario === "item-close") { socket.close(1000); return; }
          socket.send(JSON.stringify({
            type: "response.completed",
            response: { id: "response", status: "completed", output: [scenario === "mismatch" ? { ...item, call_id: "wrong" } : doneItem] },
          }));
        },
      },
    });
    try {
      const args = ["start-ws", String(server.port), root];
      const decide = ["decide", root, call.id, "allow"];
      const journal = join(root, "probe-session.jsonl");
      const artifact = Bun.file(join(root, fixture.expected.file));
      if (scenario === "cancel") {
        const child = Bun.spawn([binary, ...args], { stdout: "pipe", stderr: "pipe" });
        let timer: ReturnType<typeof setTimeout> | undefined;
        try {
          await Promise.race([staged.promise, new Promise<never>((_, reject) => {
            timer = setTimeout(() => reject(new Error("WebSocket client did not acknowledge the partial response barrier")), 5_000);
          })]);
          assert.equal(await artifact.exists(), false);
          assert.equal(JSON.parse(await readFile(journal, "utf8")).event, "startWs");
          child.kill("SIGKILL");
          assert.notEqual(await child.exited, 0);
          assert.equal(await new Response(child.stdout).text(), "");
        } finally {
          clearTimeout(timer);
          if (child.exitCode === null) child.kill("SIGKILL");
          await child.exited;
        }
      } else {
        const result = await executeProbe(binary, args);
        assert.equal(result.timedOut, false);
        if (scenario === "complete") {
          assert.equal(result.exit, 0, result.stderr);
          assert.deepEqual(JSON.parse(result.stdout).call, { id: call.id, name: call.name, arguments: argumentsText });
          assert.equal(await artifact.exists(), false);
          assert.equal((await executeProbe(binary, decide)).exit, 0);
          assert.equal(await readFile(join(root, fixture.expected.file), "utf8"), fixture.expected.content);
        } else {
          assert.equal(result.exit, 1);
          assert.equal(result.stdout, "");
          const error = scenario === "item-close" || scenario === "delta-close" ? "ws.missing_terminal" : "ws.invalid_event";
          assert.equal(JSON.parse(result.stderr).error, error);
        }
      }
      if (scenario !== "complete") {
        assert.equal(JSON.parse(await readFile(journal, "utf8")).event, "startWs");
        const rejected = await executeProbe(binary, decide);
        assert.equal(rejected.exit, 1);
        assert.equal(JSON.parse(rejected.stderr).error, "host.no_pending_decision");
        assert.equal(await artifact.exists(), false);
      }
      assert.equal(requests, 1);
      console.log(`ws-${scenario}: passed`);
    } finally {
      for (const socket of sockets) socket.terminate();
      // Bun's stop promise can wait for a closed WebSocket to finish flushing.
      // Terminate the tracked sockets and stop accepting connections here.
      void server.stop(true);
    }
  }
} finally { await rm(sandbox, { recursive: true, force: true }); }
