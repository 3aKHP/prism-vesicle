import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { discoverOpenAIModels } from "../../../src/setup/model-discovery";
import { treeManifest } from "./harness";

const runtime = resolve(process.env.CARGO_TARGET_DIR ?? "target", "debug", process.platform === "win32" ? "vesicle-rust-dev.exe" : "vesicle-rust-dev");
const reference = resolve(process.argv[2] ?? ".", "src/cli/main.ts");
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-cli-diagnostics-"));
const project = join(sandbox, "project");
const configuration = join(sandbox, "config");
const environment: NodeJS.ProcessEnv = {
  VESICLE_CONFIG_DIR: configuration,
  VESICLE_HOST_ASSETS_DIR: resolve("host-assets"),
  HOME: join(sandbox, "home"),
  USERPROFILE: join(sandbox, "home"),
};
for (const key of ["PATH", "SystemRoot", "SYSTEMROOT", "TEMP", "TMP", "TMPDIR"]) {
  if (process.env[key]) environment[key] = process.env[key];
}

async function run(command: string[], args: string[]) {
  const child = Bun.spawn([...command, ...args], { cwd: project, env: environment, stdout: "pipe", stderr: "pipe" });
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; child.kill(); }, 15_000);
  try {
    const [exit, stdout, stderr] = await Promise.all([
      child.exited, new Response(child.stdout).text(), new Response(child.stderr).text(),
    ]);
    assert(!timedOut);
    return { exit, stdout, stderr };
  } finally {
    clearTimeout(timer);
  }
}

const native = (...args: string[]) => run([runtime], args);
const ts = (...args: string[]) => run([process.execPath, "--no-install", "--no-env-file", reference], args);
const fileKey = "sample-file-token-not-for-output";
const processKey = "sample-process-token-not-for-output";
let received: string[] = [];
let headerKeys: Array<string | null> = [];
let proxyHits = 0;
let mode: "normal" | "redirect" | "large" | "auth" | "gzip" = "normal";
const modelList = { data: [{ id: "zeta" }, { id: " alpha " }, { id: "Alpha" }, { id: "alpha-beta" }, { id: "alpha_beta" }, { id: "zeta" }, { id: false }] };
const inheritedProxy = Bun.serve({
  hostname: "127.0.0.1", port: 0,
  fetch() { proxyHits += 1; return new Response(null, { status: 407 }); },
});
const loopback = Bun.serve({
  hostname: "127.0.0.1", port: 0,
  fetch(request) {
    received.push(new URL(request.url).pathname + " " + request.headers.get("Authorization"));
    headerKeys.push(request.headers.get("x-api-key"));
    if (mode === "redirect") return new Response(null, { status: 302, headers: { location: "/redirect-target" } });
    if (mode === "large") return new Response("x".repeat(1_000_001));
    if (mode === "auth") return new Response(fileKey, { status: 403 });
    if (mode === "gzip") {
      return new Response(Bun.gzipSync(JSON.stringify(modelList)), { headers: { "content-encoding": "gzip", "content-type": "application/json" } });
    }
    return Response.json(modelList);
  },
});
try {
  await mkdir(project);
  await mkdir(configuration);
  await mkdir(join(project, "workspace"));
  await writeFile(join(project, "workspace", "example.md"), "# Local artifact");
  const prompt = join(project, "assets", "prompts", "engines", "etl.md");
  await mkdir(join(project, "assets", "prompts", "engines"), { recursive: true });
  await writeFile(prompt, "# Local prompt 审阅🫧\r\n");
  await writeFile(join(configuration, "VESICLE.md"), "user-level instructions\n");
  await writeFile(join(project, "VESICLE.md"), "project canary appears only in dump\n");
  await writeFile(join(project, "VESICLE.stage.md"), "");
  const invalidSkill = join(project, ".agents", "skills", "vesicle-docs");
  await mkdir(invalidSkill, { recursive: true });
  await writeFile(join(invalidSkill, "SKILL.md"), "Invalid higher-priority skill");
  const folded = join(project, ".agents", "skills", "folded");
  await mkdir(folded);
  await writeFile(join(folded, "SKILL.md"), "---\nname: folded\ndescription: >\n  Invalid folded description.\n---\nThis must stay unavailable.\n");
  const store = join(configuration, "skill-store");
  const installed = join(store, "temporary-skill", "1.0");
  await mkdir(installed, { recursive: true });
  await writeFile(join(installed, "SKILL.md"), "---\nname: temporary-skill\ndescription: Local fixture\n---\nBody\n");
  await writeFile(join(store, "index.json"), JSON.stringify({
    schema: "prism-vesicle-skill-store/v1", entries: [{ name: "temporary-skill", version: "1.0", enabled: true }],
  }));
  await writeFile(join(project, ".env"), "VESICLE_PROVIDERS_FILE=project-dotenv-canary\n");
  environment.TEST_FILE_KEY = processKey;
  await writeFile(join(configuration, ".env"), `TEST_FILE_KEY=${fileKey}\nTAVILY_API_KEY=\n`);
  const provider = join(configuration, "providers.yaml");
  const rootUrl = `http://127.0.0.1:${loopback.port}`;
  const settings = [
    "default:", "  provider: sample", "  model: test-model", "providers:", "  sample:",
    "    protocol: openai-chat-compatible", `    baseUrl: ${rootUrl}/gateway?secret=query-canary`,
    "    apiKeyEnv: TEST_FILE_KEY", "    models:", "      - test-model", "",
  ].join("\n");
  await writeFile(provider, settings);
  const snapshot = () => Promise.all([treeManifest(project), treeManifest(configuration)]);
  const before = await snapshot();
  for (const engine of ["stage", "etl"]) {
    for (const command of ["shape", "dump"]) {
      const [rust, baseline] = await Promise.all([native("prompt", command, "--engine", engine), ts("prompt", command, "--engine", engine)]);
      assert.equal(rust.exit, 0, rust.stderr);
      assert.deepEqual(rust, baseline);
      if (command === "shape") assert(!rust.stdout.includes("project canary appears only in dump"));
      if (command === "dump" && engine === "etl") assert(rust.stdout.includes("Local prompt 审阅🫧"));
      if (command === "dump" && engine === "etl") assert(!rust.stdout.includes("- vesicle-docs [host]"));
      if (command === "dump" && engine === "etl") assert(!/folded \[project\]|temporary-skill \[installed\]/.test(rust.stdout));
    }
  }
  const [rustDoctor, tsDoctor] = await Promise.all([native("doctor"), ts("doctor")]);
  assert.equal(rustDoctor.exit, 0, rustDoctor.stderr);
  assert.equal(tsDoctor.exit, 0, tsDoctor.stderr);
  for (const line of ["Provider: sample", "Model: test-model", "API key: available", "Harness: bundled prism-engine-v10", "Provider proxy: direct (no configured route)"]) {
    assert(rustDoctor.stdout.includes(line));
    assert(tsDoctor.stdout.includes(line));
  }
  assert(![fileKey, processKey, "query-canary", "project-dotenv-canary"].some(token => (rustDoctor.stdout + rustDoctor.stderr).includes(token)));
  assert.deepEqual(received, [], "offline diagnostics sent a network request");
  environment.http_proxy = "http://fake-user:fake-password@other-local.test:8321";
  environment.NO_PROXY = "127.0.0.1";
  const [nativeProxy, referenceProxy] = await Promise.all([native("doctor"), ts("doctor")]);
  const proxyLine = (output: string) => output.split("\n").find(line => line.startsWith("Provider proxy:"));
  assert.equal(proxyLine(nativeProxy.stdout), proxyLine(referenceProxy.stdout));
  assert.match(proxyLine(nativeProxy.stdout) ?? "", /bypassed for selected endpoint/);
  assert(!nativeProxy.stdout.includes("fake-password"));

  const discovered = await native("config", "discover-models", "sample");
  assert.equal(discovered.exit, 0, discovered.stderr);
  const referenceDiscovery = await discoverOpenAIModels(rootUrl + "/gateway?secret=query-canary", fileKey);
  assert.deepEqual(JSON.parse(discovered.stdout), referenceDiscovery);
  assert.deepEqual(received, [`/gateway/v1/models Bearer ${fileKey}`, `/gateway/v1/models Bearer ${fileKey}`]);
  environment.http_proxy = `http://127.0.0.1:${inheritedProxy.port}`;
  environment.NO_PROXY = `127.0.0.1:${loopback.port}`;
  received = [];
  mode = "gzip";
  const compressed = await native("config", "discover-models", "sample");
  assert.equal(compressed.exit, 0, compressed.stderr);
  assert.deepEqual(JSON.parse(compressed.stdout), referenceDiscovery);
  assert.equal(proxyHits, 0);
  assert.deepEqual(received, [`/gateway/v1/models Bearer ${fileKey}`]);
  received = [];
  environment.http_proxy = "synthetic-invalid-inherited-proxy";
  delete environment.NO_PROXY;
  const invalidInherited = await native("config", "discover-models", "sample");
  assert.equal(invalidInherited.exit, 1);
  assert.equal(JSON.parse(invalidInherited.stderr).error, "discovery.invalid_proxy");
  assert(!invalidInherited.stderr.includes("synthetic-invalid-inherited-proxy"));
  assert.deepEqual(received, []);
  environment.NO_PROXY = `127.0.0.1:${loopback.port}`;
  assert.equal((await native("config", "discover-models", "sample")).exit, 0);
  assert.deepEqual(received, [`/gateway/v1/models Bearer ${fileKey}`]);
  for (const [scenario, code] of [
    ["redirect", "discovery.redirect_refused"],
    ["large", "discovery.response_too_large"],
    ["auth", "discovery.authentication_rejected"],
  ] as const) {
    mode = scenario;
    received = [];
    const result = await native("config", "discover-models", "sample");
    assert.equal(result.exit, 1, result.stderr);
    assert.equal(JSON.parse(result.stderr).error, code);
    assert(!result.stderr.includes(fileKey));
    assert.equal(received.length, 1);
  }
  mode = "normal";
  received = [];
  headerKeys = [];
  await writeFile(provider, settings
    .replace("openai-chat-compatible", "openai-responses")
    .replace("    apiKeyEnv:", "    responsesProfile: mimo-subset-2026-07-30\n    authMethod: x-api-key\n    apiKeyEnv:"));
  const nativeAuth = await native("config", "discover-models", "sample");
  assert.equal(nativeAuth.exit, 0, nativeAuth.stderr);
  assert.deepEqual(received, ["/gateway/v1/models null"]);
  assert.deepEqual(headerKeys, [fileKey]);
  received = [];
  environment.VESICLE_PROVIDER_PROXY = rootUrl + "/invalid-proxy-path?token=proxy-canary";
  const badProxy = await native("config", "discover-models", "sample");
  assert.equal(badProxy.exit, 1);
  assert.equal(JSON.parse(badProxy.stderr).error, "discovery.invalid_proxy");
  assert(!badProxy.stderr.includes("proxy-canary"));
  assert.deepEqual(received, []);
  delete environment.VESICLE_PROVIDER_PROXY;
  await writeFile(provider, settings);
  const projectEngines = join(project, "assets", "engines");
  await mkdir(projectEngines);
  await writeFile(join(projectEngines, "stage.profile.yaml"), [
    "id: stage", "displayName: Synthetic limit", "protocolVersion: v10.1-prompt-assembly", "systemPrompt:",
    ...Array(257).fill("  - assets/prompts/engines/stage.md"),
    "defaultTools: []", "validators: []", "stopGates: []", "stateRoots: []", "",
  ].join("\n"));
  const tooMany = await native("prompt", "shape", "--engine", "stage");
  assert.equal(JSON.parse(tooMany.stderr).error, "prompt.too_many_sections");
  await rm(projectEngines, { recursive: true });
  await writeFile(prompt, "x".repeat(4 * 1024 * 1024 + 1));
  const tooLarge = await native("prompt", "shape", "--engine", "etl");
  assert.equal(JSON.parse(tooLarge.stderr).error, "prompt.too_large");
  await writeFile(prompt, "# Local prompt 审阅🫧\r\n");
  assert.deepEqual(await snapshot(), before);
  console.log(JSON.stringify({ promptDumpAndShape: "passed", redactedOfflineDoctor: "passed", boundedModelDiscovery: "passed" }));
} finally {
  await loopback.stop(true);
  await inheritedProxy.stop(true);
  await rm(sandbox, { recursive: true, force: true });
}
