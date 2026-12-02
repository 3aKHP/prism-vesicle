import assert from "node:assert/strict";
import { chmod, mkdir, mkdtemp, readFile, readdir, rename, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";
import { treeManifest } from "./harness";

const windows = process.platform === "win32";
const binary = resolve("target/debug", windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev");
const ts = resolve(process.argv[2] ?? ".", "src/cli/main.ts");
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-config-"));

async function capture(command: string[], cwd: string, env: NodeJS.ProcessEnv) {
  const child = Bun.spawn(command, { cwd, env, stdout: "pipe", stderr: "pipe" });
  let timedOut = false;
  const timer = setTimeout(() => { timedOut = true; child.kill(); }, 5_000);
  try {
    const [exit, stdout, stderr] = await Promise.all([
      child.exited, new Response(child.stdout).text(), new Response(child.stderr).text(),
    ]);
    assert.equal(timedOut, false, "config command timed out");
    return { exit, stdout, stderr };
  } finally {
    clearTimeout(timer);
  }
}

try {
  const cwd = join(sandbox, "project");
  await mkdir(cwd);
  const canary = "project-dotenv-must-not-be-selected";
  await writeFile(join(cwd, ".env"), 'VESICLE_PROVIDERS_FILE="' + canary + '/providers.yaml"\n');
  const before = await treeManifest(sandbox);
  const home = join(sandbox, "home");
  const env: NodeJS.ProcessEnv = { HOME: home, USERPROFILE: home };
  for (const key of ["PATH", "SystemRoot", "SYSTEMROOT", "TEMP", "TMP", "TMPDIR"]) {
    if (process.env[key]) env[key] = process.env[key];
  }
  const appData = join(sandbox, "appdata");
  const xdg = join(sandbox, "xdg");
  const host = join(sandbox, "host-inherited");
  const explicit = join(sandbox, "配置 space") + sep;
  const providerParent = join(sandbox, "provider-override");
  const provider = join(providerParent, "custom.yaml");
  const appOverrides = { APPDATA: appData, XDG_CONFIG_HOME: xdg };
  const hostOverrides = { ...appOverrides, VESICLE_HOST_CONFIG_DIR: host };
  const directoryOverrides = { ...hostOverrides, VESICLE_CONFIG_DIR: explicit };
  const cases: Array<[string, NodeJS.ProcessEnv, string]> = [
    ["provider-over-directory", { ...directoryOverrides, VESICLE_PROVIDERS_FILE: provider }, providerParent],
    ["explicit-over-host", directoryOverrides, explicit],
    ["host-over-appdata", hostOverrides, host],
    ["appdata-over-xdg", appOverrides, join(appData, "prism-vesicle")],
    ["xdg", { XDG_CONFIG_HOME: xdg }, join(xdg, "prism-vesicle")],
    ["home", {}, join(home, ".config", "prism-vesicle")],
    ["empty-overrides", { VESICLE_PROVIDERS_FILE: "", VESICLE_CONFIG_DIR: "", VESICLE_HOST_CONFIG_DIR: "", APPDATA: "", XDG_CONFIG_HOME: "" }, join(home, ".config", "prism-vesicle")],
    ["relative-provider", { ...directoryOverrides, VESICLE_PROVIDERS_FILE: "local/./custom.yaml" }, "local/."],
    ["filename-provider", { VESICLE_PROVIDERS_FILE: "custom.yaml" }, "."],
    ["normalized-platform-default", { APPDATA: appData + sep + "unused" + sep + ".." }, join(appData, "prism-vesicle")],
    ["relative-platform-default", { APPDATA: ".." + sep + "unused" + sep + ".." }, join("..", "prism-vesicle")],
    windows
      ? ["unc-provider", { VESICLE_PROVIDERS_FILE: "\\\\server\\share\\custom.yaml" }, "\\\\server\\share\\"]
      : ["double-slash-provider", { VESICLE_PROVIDERS_FILE: "//custom.yaml" }, "//"],
  ];
  if (windows) cases.push(
    ["unc-platform-default", { APPDATA: "//server//share/config" }, "\\\\server\\share\\config\\prism-vesicle"],
    ["drive-relative-platform-default", { APPDATA: "C:config\\.." }, "C:prism-vesicle"],
  );
  const tsConfig = [process.execPath, "--no-install", "--no-env-file", ts, "config"];
  const baseline = [...tsConfig, "path"];
  for (const [scenario, overrides, directory] of cases) {
    const fixture = { ...env, ...overrides };
    const [reference, native] = await Promise.all([
      capture(baseline, cwd, fixture), capture([binary, "config", "path"], cwd, fixture),
    ]);
    assert.deepEqual(reference, { exit: 0, stdout: directory + "\n", stderr: "" }, scenario);
    assert.deepEqual(native, reference, scenario);
  }
  const [reference, native] = await Promise.all([
    capture([...baseline, "extra"], cwd, env), capture([binary, "config", "path", "extra"], cwd, env),
  ]);
  for (const result of [reference, native]) {
    assert.equal(result.exit, 1);
    assert.equal(result.stdout, "");
    assert.notEqual(result.stderr, "");
  }
  assert.deepEqual(await treeManifest(sandbox), before, "config inspection changed the fixture tree");
  const file = join(providerParent, ".env");
  const providerEnv = { ...env, ...directoryOverrides, VESICLE_PROVIDERS_FILE: provider };
  const runNative = (...args: string[]) => capture([binary, "config", ...args], cwd, providerEnv);
  const runReference = (...args: string[]) => capture([...tsConfig, ...args], cwd, providerEnv);
  await mkdir(providerParent);
  const nativeMissing = await runNative("show", "env");
  assert.deepEqual(nativeMissing, await runReference("show", "env"));
  assert.match(nativeMissing.stdout, /not configured/);

  const view = [
    "# ordinary comment",
    "# OLD_KEY=commented-secret",
    "SYNTHETIC_API_KEY=active-secret",
    "legacy-bare-secret",
    'EMPTY=""',
    "VESICLE_PROVIDER_PROXY=http://fake-user:fake-password@proxy.example.test:8888/",
    "",
  ].join("\n");
  await writeFile(file, view);
  const nativeView = await runNative("show", "env");
  assert.deepEqual(nativeView, await runReference("show", "env"));
  assert.equal(nativeView.exit, 0, nativeView.stderr);
  for (const canary of ["commented-secret", "active-secret", "legacy-bare-secret", "fake-password", "fake-user"]) {
    assert(!nativeView.stdout.includes(canary) && !nativeView.stderr.includes(canary));
  }
  assert.match(nativeView.stdout, /SYNTHETIC_API_KEY=<set>/);
  assert.match(nativeView.stdout, /EMPTY=<empty>/);
  assert.equal(await readFile(file, "utf8"), view);

  await writeFile(file, "VESICLE_PROVIDER_PROXY=synthetic-private-token:rest\n");
  const invalidProxy = await runNative("show", "env");
  assert.equal(invalidProxy.exit, 0);
  assert.match(invalidProxy.stdout, /VESICLE_PROVIDER_PROXY=<invalid-url>/);
  assert(!invalidProxy.stdout.includes("synthetic-private-token"));

  await writeFile(file, "\uFEFFBOM_KEY=bom-fixture\r\n# retained\r\n");
  const bomView = await runNative("show", "env");
  assert.deepEqual(bomView, await runReference("show", "env"));
  assert.match(bomView.stdout, /BOM_KEY=<set>/);
  const noOpBefore = await treeManifest(providerParent);
  assert.equal((await runNative("env-remove", "ABSENT_KEY")).exit, 0);
  assert.deepEqual(await treeManifest(providerParent), noOpBefore);
  const removeBomKey = await runNative("env-remove", "BOM_KEY");
  assert.equal(removeBomKey.exit, 0, removeBomKey.stderr);
  assert.equal(JSON.parse(removeBomKey.stdout).restartRequired, true);
  assert.equal(await readFile(file, "utf8"), "\uFEFF# retained\r\n");
  const addBomKey = await runNative("env-set-empty", "BOM_SLOT");
  assert.equal(addBomKey.exit, 0, addBomKey.stderr);
  assert.equal(await readFile(file, "utf8"), '\uFEFF# retained\r\nBOM_SLOT=""\r\n');

  const original = "# existing note\r\nEXISTING=pretend-value\r\nexport REMOVE_ME=former-value\r\n";
  await writeFile(file, original);
  for (const [args, expected] of [
    [["env-set-empty", "EXISTING"], "config.env_value_exists"],
    [["env-set-proxy", "http://fake-user:fake-password@proxy.example.test"], "config.proxy_credentials"],
  ] as const) {
    const failure = await runNative(...args);
    assert.equal(failure.exit, 1);
    assert.equal(failure.stdout, "");
    assert.equal(JSON.parse(failure.stderr).error, expected);
    assert.equal((await runReference(...args)).exit, 1);
    assert.equal(await readFile(file, "utf8"), original);
  }

  if (process.platform === "linux") {
    const script = [
      "import os, resource, signal, sys",
      "signal.signal(signal.SIGXFSZ, signal.SIG_IGN)",
      "resource.setrlimit(resource.RLIMIT_FSIZE, (32, 32))",
      "os.execv(sys.argv[1], sys.argv[1:])",
    ].join("\n");
    const failedWrite = await capture(["python3", "-c", script, binary, "config", "env-set-empty", "UNPUBLISHED"], cwd, providerEnv);
    assert.equal(failedWrite.exit, 1);
    assert.equal(failedWrite.stdout, "");
    assert.equal(JSON.parse(failedWrite.stderr).error, "config.write_failed");
    assert.equal(await readFile(file, "utf8"), original);
    assert(!(await readdir(providerParent)).some(name => name.startsWith(".vesicle-config-staging-")));
  }

  for (const [args, assignment] of [
    [["env-set-empty", "NEW_SLOT"], 'NEW_SLOT=""'],
    [["env-set-proxy", "http://proxy.example.test:8888"], "VESICLE_PROVIDER_PROXY=http://proxy.example.test:8888"],
    [["env-remove", "REMOVE_ME"], ""],
  ] as const) {
    const native = await runNative(...args);
    assert.equal(native.exit, 0, native.stderr);
    const nativeContent = await readFile(file, "utf8");
    const expectedBefore = args[0] === "env-set-empty" ? original
      : args[0] === "env-set-proxy" ? original + 'NEW_SLOT=""\r\n'
      : original + 'NEW_SLOT=""\r\nVESICLE_PROVIDER_PROXY=http://proxy.example.test:8888\r\n';
    await writeFile(file, expectedBefore);
    const reference = await runReference(...args);
    assert.equal(reference.exit, 0, reference.stderr);
    assert.deepEqual(JSON.parse(native.stdout), JSON.parse(reference.stdout));
    assert.equal(nativeContent.replaceAll("\r\n", "\n"), await readFile(file, "utf8"));
    assert(nativeContent.startsWith("# existing note\r\nEXISTING=pretend-value\r\n"));
    if (assignment) assert(nativeContent.includes(assignment + "\r\n"));
    else assert(!nativeContent.includes("REMOVE_ME"));
    await writeFile(file, nativeContent);
  }
  assert.equal(await readFile(join(cwd, ".env"), "utf8"), 'VESICLE_PROVIDERS_FILE="' + canary + '/providers.yaml"\n');
  const permissionsPath = join(sandbox, "custom-permissions.yaml");
  const qualityPath = join(sandbox, "custom-quality.yaml");
  const preferencesDirectory = join(cwd, ".vesicle");
  await mkdir(preferencesDirectory);
  const viewEnv = {
    ...providerEnv, VESICLE_PERMISSIONS_FILE: permissionsPath, VESICLE_QUALITY_FILE: qualityPath,
  };
  for (const [target, path] of [
    ["providers", provider],
    ["mcp", join(providerParent, "mcp.yaml")],
    ["permissions", permissionsPath],
    ["quality", qualityPath],
    ["settings", join(providerParent, "settings.yaml")],
    ["preferences", join(preferencesDirectory, "preferences.yaml")],
  ]) {
    const args = ["show", target!];
    const [nativeMissing, tsMissing] = await Promise.all([
      capture([binary, "config", ...args], cwd, viewEnv), capture([...tsConfig, ...args], cwd, viewEnv),
    ]);
    assert.deepEqual(nativeMissing, tsMissing, target);
    assert.match(nativeMissing.stdout, /not configured/);
    const raw = '# retain comment\r\nsample: "用户配置"\r\n';
    await writeFile(path!, raw);
    const [native, ref] = await Promise.all([
      capture([binary, "config", ...args], cwd, viewEnv), capture([...tsConfig, ...args], cwd, viewEnv),
    ]);
    assert.deepEqual(native, ref, target);
    assert.equal(native.exit, 0);
    assert.equal(await readFile(path!, "utf8"), raw);
  }
  const savedPreferences = join(cwd, "saved-preferences");
  await rename(preferencesDirectory, savedPreferences);
  await writeFile(join(providerParent, "preferences.yaml"), "synthetic-external-private-data");
  await symlink(providerParent, preferencesDirectory, windows ? "junction" : "dir");
  const linked = await runNative("show", "preferences");
  assert.equal(linked.exit, 1);
  assert.equal(linked.stdout, "");
  assert.equal(JSON.parse(linked.stderr).error, "config.preferences_redirected");
  assert(!linked.stderr.includes("synthetic-external-private-data"));
  await rm(preferencesDirectory, { recursive: true });
  await rename(savedPreferences, preferencesDirectory);
  if (process.platform === "linux") {
    await chmod(preferencesDirectory, 0o111);
    try {
      const lookupOnly = await runNative("show", "preferences");
      assert.equal(lookupOnly.exit, 0, lookupOnly.stderr);
      assert.match(lookupOnly.stdout, /retain comment/);
    } finally {
      await chmod(preferencesDirectory, 0o755);
    }
  }
  await writeFile(provider, [
    "default:", "  provider: sample", "  model: test-model", "providers:", "  sample:",
    "    protocol: openai-chat-compatible", "    baseUrl: http://127.0.0.1:1",
    "    apiKeyEnv: SAMPLE_FAKE_KEY", "    models:", "      - test-model", "",
  ].join("\n"));
  await writeFile(file, "SAMPLE_FAKE_KEY=fake-value-do-not-print\n");
  const mcpPath = join(providerParent, "mcp.yaml");
  const mcpSource = [
    "enabled: true", "servers:", "  example:",
    "    url: http://127.0.0.1:1/mcp", "    negotiation: auto", "    timeoutSeconds: 0x1e",
    `    transport: '"http"'`,
    "    supportedProtocolVersions: [2026-07-28, 2025-03-26]",
    "    enabledEngines:", "      - etl", "    headers:",
    '      Authorization: "Bearer ' + "$" + '{SAMPLE_FAKE_KEY}"', "",
  ].join("\n");
  await writeFile(mcpPath, mcpSource);
  const validPermissions = "version: 1\ndefaultMode: MANUAL\nshellExec: false\nshellInterpreter: auto\n";
  await writeFile(permissionsPath, validPermissions);
  await writeFile(qualityPath, "version: 2\nmode: off\n");
  await writeFile(join(providerParent, "settings.yaml"), "version: 1\nsessionTitle: off\n");
  await writeFile(join(preferencesDirectory, "preferences.yaml"), "version: 1\ntheme: dark\nmcpOutputPersistence: true\n");
  const validate = () => Promise.all([
    capture([binary, "config", "validate"], cwd, viewEnv),
    capture([...tsConfig, "validate"], cwd, viewEnv),
  ]);
  const configBefore = await treeManifest(sandbox);
  const [validNative, validReference] = await validate();
  assert.equal(validNative.exit, 0, validNative.stderr);
  assert.equal(validReference.exit, 0, validReference.stderr);
  assert.deepEqual(JSON.parse(validNative.stdout), JSON.parse(validReference.stdout));
  assert(!validNative.stdout.includes("fake-value-do-not-print"));
  assert.deepEqual(await treeManifest(sandbox), configBefore);
  await writeFile(permissionsPath, validPermissions.replace("MANUAL", "YOLO"));
  await writeFile(mcpPath, mcpSource.replace("SAMPLE_FAKE_KEY", "UNSET_SYNTHETIC_MCP_KEY"));
  const invalidBefore = await treeManifest(sandbox);
  const [invalidNative, invalidReference] = await validate();
  for (const result of [invalidNative, invalidReference]) {
    assert.equal(result.exit, 1);
    const report = JSON.parse(result.stdout);
    assert.equal(report.ok, false);
    assert.equal(report.failedCount, 2);
    assert.deepEqual(report.results.filter((entry: { ok: boolean }) => !entry.ok).map((entry: { file: string }) => entry.file), ["permissions.yaml", "mcp.yaml"]);
  }
  assert(!invalidNative.stdout.includes("fake-value-do-not-print"));
  assert.deepEqual(await treeManifest(sandbox), invalidBefore);
  await writeFile(permissionsPath, validPermissions.replace("auto", windows ? "posix-sh" : "cmd"));
  await writeFile(mcpPath, mcpSource.replace(`    transport: '"http"'`, "    transport: " + "$" + "{SAMPLE_FAKE_KEY}"));
  const [redacted, invalidTransport] = await validate();
  assert.equal(redacted.exit, 1);
  assert.equal(invalidTransport.exit, 1);
  const rows = JSON.parse(redacted.stdout).results;
  const referenceRows = JSON.parse(invalidTransport.stdout).results;
  assert.deepEqual(rows[2], referenceRows[2]);
  assert.match(rows[2].detail, /runtime unavailable/);
  assert.match(rows[3].detail, /unsupported_mcp_transport on line 7/);
  assert(!(redacted.stdout + redacted.stderr).includes("fake-value-do-not-print"));
  const placeholder = "$" + "{SAMPLE_FAKE_KEY}";
  await writeFile(file, "SAMPLE_FAKE_KEY=" + "s".repeat(262_144) + "\n");
  await writeFile(mcpPath, [
    "servers:", "  example:", "    url: http://127.0.0.1:1/mcp", "    headers:",
    ...Array.from({ length: 17 }, (_, index) => `      X-Sample-${index}: ${placeholder}`), "",
  ].join("\n"));
  const aggregate = await capture([binary, "config", "validate"], cwd, viewEnv);
  assert.equal(aggregate.exit, 1);
  assert.match(JSON.parse(aggregate.stdout).results[3].detail, /mcp_expansion_too_large on line/);
  await writeFile(mcpPath, mcpSource.replace("      - etl", "      - etl\n      - unsupported-engine"));
  const nested = await capture([binary, "config", "validate"], cwd, viewEnv);
  assert.match(JSON.parse(nested.stdout).results[3].detail, /unknown_mcp_engine on line 11/);
  await rm(provider);
  await writeFile(file, "malformed env\n");
  const missingProvider = await capture([binary, "config", "validate"], cwd, viewEnv);
  assert.equal(JSON.parse(missingProvider.stdout).results[0].detail, "config.providers_missing");
  console.log(JSON.stringify({
    matched: cases.map(([scenario]) => scenario), invalidArgumentsRejected: true, fixtureUnchanged: true,
    sanitizedEnvironment: "passed", secretSlotEdits: "passed", configViews: "passed", configValidation: "passed",
    injectedWriteFailure: process.platform === "linux" ? "passed" : "unavailable",
  }));
} finally {
  await rm(sandbox, { recursive: true, force: true });
}
