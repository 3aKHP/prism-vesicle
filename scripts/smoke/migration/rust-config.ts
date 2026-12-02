import assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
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
  const baseline = [process.execPath, "--no-install", "--no-env-file", ts, "config", "path"];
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
  console.log(JSON.stringify({ matched: cases.map(([scenario]) => scenario), invalidArgumentsRejected: true, fixtureUnchanged: true }));
} finally {
  await rm(sandbox, { recursive: true, force: true });
}
