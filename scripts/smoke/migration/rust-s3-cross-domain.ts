import assert from "node:assert/strict";
import { cp, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { materializeMessageImages } from "../../../src/core/attachments/store";
import { loadSessionSnapshot } from "../../../src/core/session/store";
import { isolatedConfig, treeManifest } from "./harness";
import { executeProbe } from "./rust-probe-command";

const root = resolve(import.meta.dir, "../../..");
const windows = process.platform === "win32";
const executable = windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const corpus = join(root, "tests/fixtures/migration/corpus");
const VALID_PNG_BASE64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

const json = (value: unknown) => JSON.parse(JSON.stringify(value));

type CapturedWireRequest = {
  path: string;
  body: Record<string, unknown>;
};

const temporary = await mkdtemp(join(tmpdir(), "vesicle-s3-cross-domain-"));
const bundle = join(temporary, "bundle");
const binary = join(bundle, executable);
const capturedRequests: CapturedWireRequest[] = [];
const queuedChatReplies: Record<string, unknown>[] = [];
let mcpCalls = 0;

function chatTextReply(id: string, content: string) {
  return {
    id,
    object: "chat.completion",
    choices: [
      {
        index: 0,
        finish_reason: "stop",
        message: { role: "assistant", content },
      },
    ],
    usage: { prompt_tokens: 120, completion_tokens: 20, total_tokens: 140 },
  };
}

function chatToolReply(id: string, callId: string, name: string, args: object) {
  return {
    id,
    object: "chat.completion",
    choices: [
      {
        index: 0,
        finish_reason: "tool_calls",
        message: {
          role: "assistant",
          content: "",
          tool_calls: [
            {
              id: callId,
              type: "function",
              function: { name, arguments: JSON.stringify(args) },
            },
          ],
        },
      },
    ],
    usage: { prompt_tokens: 140, completion_tokens: 25, total_tokens: 165 },
  };
}

const server = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(req) {
    const url = new URL(req.url);
    const body = (await req.json().catch(() => ({}))) as Record<string, unknown>;
    capturedRequests.push({ path: url.pathname, body });

    if (url.pathname === "/mcp") {
      const id = body.id ?? null;
      const method = typeof body.method === "string" ? body.method : "";
      if (method === "server/discover") {
        return Response.json({
          jsonrpc: "2.0",
          id,
          result: {
            resultType: "complete",
            supportedVersions: ["2026-07-28"],
            capabilities: { tools: {} },
            serverInfo: { name: "smoke-mcp", version: "1.0.0" },
            ttlMs: 0,
            cacheScope: "private",
          },
        });
      }
      if (method === "tools/list") {
        return Response.json({
          jsonrpc: "2.0",
          id,
          result: {
            resultType: "complete",
            ttlMs: 0,
            cacheScope: "private",
            tools: [
              {
                name: "render_chart",
                description: "Render a diagnostic PNG chart",
                inputSchema: { type: "object", properties: { label: { type: "string" } } },
              },
            ],
          },
        });
      }
      if (method === "tools/call") {
        mcpCalls += 1;
        return Response.json({
          jsonrpc: "2.0",
          id,
          result: {
            resultType: "complete",
            ttlMs: 0,
            cacheScope: "private",
            content: [
              { type: "text", text: "Smoke chart rendered." },
              { type: "image", mimeType: "image/png", data: VALID_PNG_BASE64 },
            ],
          },
        });
      }
      return Response.json({
        jsonrpc: "2.0",
        id,
        error: { code: -32601, message: "Method not found" },
      });
    }

    const raw = JSON.stringify(body);
    if (raw.includes("Generate one concise conversation title")) {
      return Response.json(chatTextReply("resp-title", "Lantern Gate Smoke"));
    }
    const next = queuedChatReplies.shift() ?? chatTextReply("resp-default", "Continued cleanly.");
    return Response.json(next);
  },
});

const endpoint = `http://127.0.0.1:${server.port}`;
let env: NodeJS.ProcessEnv;

async function native(args: string[], error?: string, cwd = root) {
  const result = await executeProbe(binary, args, undefined, env, cwd);
  assert(!result.timedOut, args.slice(0, 3).join(" "));
  assert.equal(result.exit, error ? 1 : 0, result.stderr);
  if (error) {
    const diagnostic = JSON.parse(result.stderr);
    assert.equal(diagnostic.error, error, result.stderr);
    return diagnostic;
  }
  assert.equal(result.stderr, "", `unexpected stderr for ${args.join(" ")}: ${result.stderr}`);
  return JSON.parse(result.stdout);
}

async function copyFixture(name: string) {
  const path = join(temporary, name);
  await cp(join(corpus, name, "project"), path, { recursive: true });
  return path;
}

async function parity(path: string, sessionId = "fixture") {
  const tsSnapshot = await loadSessionSnapshot(path, sessionId);
  const rustSnapshot = await native(["session", "snapshot", path, sessionId]);
  assert.deepEqual(rustSnapshot, json(tsSnapshot), `TS/Rust snapshot parity mismatch for ${path}`);
  return tsSnapshot;
}

async function put(path: string, relative: string, content: string) {
  const target = join(path, relative);
  await mkdir(dirname(target), { recursive: true });
  await writeFile(target, content);
}

async function skillMigrationAndCompactReattach() {
  const path = await copyFixture("migration-skill-host-state");
  await native(["session", "migrate", path, "fixture", "--confirm"]);
  await parity(path);

  queuedChatReplies.push(
    chatToolReply("r-act", "call-skill-act", "activate_skill", { name: "fixture-skill" }),
    chatToolReply("r-read", "call-skill-read", "read_file", {
      path: "skills/fixture-skill/SKILL.md",
    }),
    chatTextReply("r-done", "Skill activated and read through skills mount."),
  );
  const out = await native([
    "provider",
    "run",
    path,
    "--engine",
    "etl",
    "--session",
    "fixture",
    "--prompt",
    "Activate fixture-skill and read its SKILL.md.",
  ]);
  assert.equal(out.result.kind, "complete");
  assert(out.toolNames.includes("activate_skill"));
  assert(out.toolNames.includes("mcp_demo_render_chart"));
  assert(out.toolNames.includes("spawn_agent"));

  const beforeCompact = await parity(path);
  const actRecord = beforeCompact.records.find(
    (record) => record.role === "tool" && record.metadata?.toolCallId === "call-skill-act",
  );
  assert.equal(actRecord?.metadata?.ok, true);
  assert.equal(
    (actRecord?.metadata?.skillEvent as { kind?: string; name?: string } | undefined)?.kind,
    "skill_activation",
  );

  await native([
    "session",
    "compact",
    path,
    "fixture",
    "--engine",
    "etl",
    "--summary-text",
    "<summary>Earlier skill work.</summary>",
  ]);
  const afterCompact = await parity(path);
  assert(
    afterCompact.messages.some(
      (msg) =>
        msg.kind === "skill-activation-reattach" &&
        msg.content.includes('[skill_activation name="fixture-skill"') &&
        msg.content.includes('status="reattached"'),
    ),
    "compaction must reattach active fixture-skill with TS parity",
  );
}

async function mcpInlineImageAndMaterialization() {
  const path = await copyFixture("attachment");
  await native(["session", "migrate", path, "fixture", "--confirm"]);
  await parity(path);

  const reqStart = capturedRequests.length;
  queuedChatReplies.push(
    chatToolReply("r-mcp-1", "call-mcp-1", "mcp_demo_render_chart", { label: "smoke" }),
    chatTextReply("r-mcp-2", "Saw the rendered MCP chart."),
  );
  const out = await native([
    "provider",
    "run",
    path,
    "--engine",
    "etl",
    "--session",
    "fixture",
    "--prompt",
    "Call render_chart and describe it.",
  ]);
  assert.equal(out.result.kind, "complete");
  assert.equal(mcpCalls, 1);

  const rawJsonl = await readFile(join(path, ".vesicle/sessions/fixture.jsonl"), "utf8");
  assert(!rawJsonl.includes(VALID_PNG_BASE64), "raw JSONL must never contain inline base64");

  const snap = await parity(path);
  const toolMsg = snap.messages.find((m) => m.role === "tool" && m.toolCallId === "call-mcp-1");
  assert(toolMsg?.images && toolMsg.images.length === 1, "tool message must carry durable image ref");
  const materialized = await materializeMessageImages(path, toolMsg.images);
  assert.equal(materialized?.[0]?.data, VALID_PNG_BASE64);

  const chatReqs = capturedRequests
    .slice(reqStart)
    .filter((entry) => entry.path.endsWith("/chat/completions"));
  assert.equal(chatReqs.length, 2);
  assert(
    JSON.stringify(chatReqs[1]?.body).includes(`data:image/png;base64,${VALID_PNG_BASE64}`),
    "second provider round must materialize MCP attachment onto image_url",
  );
}

async function backgroundAgentRecoveryAndContinuation() {
  const path = await copyFixture("background-agent");
  await native(["session", "migrate", path, "fixture", "--confirm"]);

  await put(
    path,
    ".vesicle/subagents/run_inflight_smoke.json",
    JSON.stringify({
      runId: "run_inflight_smoke",
      handle: "research-9",
      profileId: "research",
      description: "In-flight background child",
      prompt: "Gather context",
      mode: "background",
      parentSessionId: "fixture",
      parentToolCallId: "call-inflight-smoke",
      status: "running",
      createdAt: "2026-01-01T00:00:00.000Z",
      updatedAt: "2026-01-01T00:00:00.000Z",
    }),
  );
  const recovered = await native(["agents", "recover", path]);
  assert.equal(recovered.recovered.length, 1);
  assert.equal(recovered.recovered[0].status, "failed");
  assert.equal(recovered.recovered[0].recoveryComplete, true);

  queuedChatReplies.push(chatTextReply("r-bg", "Continued after agent recovery."));
  const out = await native([
    "provider",
    "run",
    path,
    "--engine",
    "etl",
    "--session",
    "fixture",
    "--prompt",
    "Continue after interrupted background agent.",
  ]);
  assert.equal(out.result.kind, "complete");
  await parity(path);
}

async function qualityDecisionRecoveryAndSettlement() {
  const path = await copyFixture("quality-decision");
  const before = await parity(path);
  assert(before.pendingQualityDecision, "fixture must start with pendingQualityDecision");

  const recovered = await native(["quality", "recover", "--session", "fixture", "--project", path]);
  assert(recovered.pendingDecision);

  const settled = await native([
    "quality",
    "settle",
    "--session",
    "fixture",
    "--engine",
    "runtime",
    "--action",
    "accept",
    "--project",
    path,
  ]);
  assert.equal(settled.outcome, "accepted");

  const after = await parity(path);
  assert.equal(after.pendingQualityDecision, undefined);
}

async function compactStateContinuation() {
  const path = await copyFixture("compact-state");
  await native(["session", "migrate", path, "fixture", "--confirm"]);
  await parity(path);

  const reqStart = capturedRequests.length;
  queuedChatReplies.push(chatTextReply("r-cmp", "Compact-state continued."));
  const out = await native([
    "provider",
    "run",
    path,
    "--engine",
    "etl",
    "--session",
    "fixture",
    "--prompt",
    "Continue from compacted history.",
  ]);
  assert.equal(out.result.kind, "complete");
  const chatReq = capturedRequests
    .slice(reqStart)
    .find((entry) => entry.path.endsWith("/chat/completions"));
  const tools = (chatReq?.body.tools as { function: { name: string } }[] | undefined) ?? [];
  const names = tools.map((t) => t.function.name);
  assert(names.includes("read_file") && names.includes("mcp_demo_render_chart") && names.includes("spawn_agent"));
  await parity(path);
}

async function stageZeroToolsAndLiveTitle() {
  const path = join(temporary, "stage-smoke");
  await put(
    path,
    "source_materials/character.md",
    "# Character: Lin\nQuiet archivist of the northern lantern court.\n",
  );
  await put(
    path,
    "source_materials/scenario.md",
    "# Scenario: Rain at the Gate\nMidnight arrival during the autumn storm.\n",
  );
  await put(
    path,
    ".agents/skills/stage-ignored/SKILL.md",
    "---\nname: stage-ignored\ndescription: Must never appear in Stage.\n---\nBody.\n",
  );

  await native([
    "stage",
    "bootstrap",
    "--character",
    "source_materials/character.md",
    "--scenario",
    "source_materials/scenario.md",
    "--project",
    path,
    "--provider",
    "oracle",
    "--model",
    "oracle-model",
    "--session",
    "stage-smoke",
  ]);
  await parity(path, "stage-smoke");

  const reqStart = capturedRequests.length;
  queuedChatReplies.push(chatTextReply("r-stage", "Lantern light trembled across the wet cobblestones."));
  const out = await native([
    "provider",
    "run",
    path,
    "--engine",
    "stage",
    "--session",
    "stage-smoke",
    "--prompt",
    "I knock on the iron gate.",
    "--auto-title",
  ]);
  assert.equal(out.result.kind, "complete");
  assert.deepEqual(out.toolNames, []);
  assert.equal(out.titleOutcome?.status, "published");
  assert.equal(out.titleOutcome?.title, "Lantern Gate Smoke");

  const stageReq = capturedRequests
    .slice(reqStart)
    .find((entry) => entry.path.endsWith("/chat/completions"));
  const wireTools = stageReq?.body.tools as unknown[] | undefined;
  assert(!wireTools || wireTools.length === 0, "Stage wire request must carry zero tools");
  await parity(path, "stage-smoke");
}

const started = performance.now();
try {
  const corpusBefore = await treeManifest(corpus);
  env = await isolatedConfig(temporary, endpoint);
  const configDir = env.VESICLE_CONFIG_DIR!;
  await writeFile(
    join(configDir, "providers.yaml"),
    `default:\n  provider: oracle\n  model: oracle-model\nproviders:\n  oracle:\n    protocol: openai-chat-compatible\n    baseUrl: ${endpoint}/v1\n    apiKeyEnv: ORACLE_FIXTURE_KEY\n    defaultModel: oracle-model\n    models:\n      - id: oracle-model\n        capabilities:\n          streaming: true\n          tools: true\n          vision: true\n`,
  );
  const mcpPath = join(configDir, "mcp.yaml");
  await writeFile(
    mcpPath,
    `enabled: true\nservers:\n  demo:\n    transport: streamable-http\n    url: ${endpoint}/mcp\n    negotiation: modern\n    enabled: true\n`,
  );
  env.VESICLE_MCP_FILE = mcpPath;
  if (windows) {
    for (const key of ["USERPROFILE", "APPDATA", "WINDIR", "PATHEXT"]) {
      if (process.env[key]) env[key] = process.env[key];
    }
  }

  await mkdir(bundle, { recursive: true });
  const copies = await Promise.allSettled([
    cp(resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", executable), binary),
    ...["harness-manifest.json", "assets", "host-assets"].map((name) =>
      cp(join(root, name), join(bundle, name), { recursive: true }),
    ),
  ]);
  for (const copy of copies) if (copy.status === "rejected") throw copy.reason;

  const scenarios = [
    ["skill migration + mount + compact reattach", skillMigrationAndCompactReattach],
    ["MCP inline image + attachment materialization", mcpInlineImageAndMaterialization],
    ["background agent recovery + continuation", backgroundAgentRecoveryAndContinuation],
    ["quality decision recovery + settlement", qualityDecisionRecoveryAndSettlement],
    ["compact-state + full Registry continuation", compactStateContinuation],
    ["Stage zero-tool invariant + live title", stageZeroToolsAndLiveTitle],
  ] as const;

  for (const [name, scenario] of scenarios) {
    await scenario().catch((error) => {
      throw new Error(name, { cause: error });
    });
    console.log(`PASS ${name}`);
  }

  assert.deepEqual(await treeManifest(corpus), corpusBefore, "tracked corpus must stay untouched");
  console.log(
    `Rust S3 cross-domain parity gate passed in ${((performance.now() - started) / 1000).toFixed(1)}s.`,
  );
} finally {
  server.stop(true);
  await rm(temporary, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
}
