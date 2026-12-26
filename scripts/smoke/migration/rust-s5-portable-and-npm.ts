import { existsSync } from "node:fs";
import { chmod, copyFile, cp, mkdir, mkdtemp, readFile, realpath, rm, stat, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { delimiter, dirname, join, resolve } from "node:path";
import { buildRustNpmRcPackage } from "../../build/build-rust-npm-rc.ts";
import {
  type BuildProfile,
  binaryFileNameForPlatform,
  buildCargoProductBinary,
  buildRustRelease,
  getRepoRoot,
  resolveCargoBinaryPath,
  validateSemver,
} from "../../build/build-rust-release.ts";

export {};

type SpawnOutput = {
  exitCode: number;
  stdout: string;
  stderr: string;
};

type ScenarioResult = {
  suite: "A" | "B" | "C";
  name: string;
  ok: boolean;
  detail: string;
};

const PASSTHROUGH_ENV_KEYS = [
  "HOME",
  "USERPROFILE",
  "APPDATA",
  "LOCALAPPDATA",
  "SystemRoot",
  "ComSpec",
  "PATHEXT",
  "WINDIR",
  "LANG",
  "LC_ALL",
  "TZ",
  "TEMP",
  "TMP",
  "TMPDIR",
] as const;

const FORBIDDEN_NPM_PACKAGE_PATTERNS: readonly { label: string; pattern: RegExp }[] = [
  { label: "@3akhp/opentui-*", pattern: /(?:^|[\s/\\])@3akhp\/opentui-[a-z0-9-]+@/ },
  { label: "@opentui/*", pattern: /(?:^|[\s/\\])@opentui\/[a-z0-9-]+@/ },
  { label: "solid-js", pattern: /(?:^|[\s/\\])solid-js@/ },
  { label: "@babel/*", pattern: /(?:^|[\s/\\])@babel\/[a-z0-9-]+@/ },
  { label: "web-tree-sitter", pattern: /(?:^|[\s/\\])web-tree-sitter@/ },
  { label: "@modelcontextprotocol/*", pattern: /(?:^|[\s/\\])@modelcontextprotocol\/[a-z0-9-]+@/ },
  { label: "bun", pattern: /(?:^|[\s/\\])bun@/ },
];

const SECRET_CANARY = "sk-s5-portable-secret-canary-do-not-print";
const URL_SECRET_CANARY = "s5-url-secret-canary";
const WINDOWS_META_CHARACTERS = /([()\][%!^"`<>&|;, *?])/g;

function assert(condition: unknown, message: string): asserts condition {
  if (!condition) {
    throw new Error(message);
  }
}

function directoryHasExecutable(directory: string, baseName: string): boolean {
  const candidates =
    process.platform === "win32"
      ? [`${baseName}.exe`, `${baseName}.cmd`, `${baseName}.bat`, baseName]
      : [baseName];
  return candidates.some((candidate) => existsSync(join(directory, candidate)));
}

function pathHasExecutable(pathValue: string, baseName: string): boolean {
  for (const segment of pathValue.split(delimiter).filter(Boolean)) {
    if (directoryHasExecutable(segment, baseName)) {
      return true;
    }
  }
  return false;
}

function isRepoTargetDir(directory: string, repoRoot: string): boolean {
  const normalizedDir = resolve(directory).toLowerCase();
  const repoTarget = resolve(repoRoot, "target").toLowerCase();
  if (normalizedDir === repoTarget || normalizedDir.startsWith(`${repoTarget}${process.platform === "win32" ? "\\" : "/"}`)) {
    return true;
  }
  const cargoTarget = process.env.CARGO_TARGET_DIR?.trim();
  if (cargoTarget) {
    const normalizedCargo = resolve(cargoTarget).toLowerCase();
    if (
      normalizedDir === normalizedCargo ||
      normalizedDir.startsWith(`${normalizedCargo}${process.platform === "win32" ? "\\" : "/"}`)
    ) {
      return true;
    }
  }
  return false;
}

function candidateOsSystemDirs(): string[] {
  if (process.platform === "win32") {
    const systemRoot = process.env.SystemRoot ?? process.env.SYSTEMROOT ?? "C:\\Windows";
    const programFiles = process.env.ProgramFiles ?? "C:\\Program Files";
    return [
      join(systemRoot, "System32"),
      join(systemRoot, "System32", "WindowsPowerShell", "v1.0"),
      join(programFiles, "PowerShell", "7"),
    ];
  }
  return ["/usr/bin", "/bin"];
}

async function buildZeroNodeBunPath(
  workRoot: string,
  repoRoot: string,
  extraDirs: string[] = [],
): Promise<string> {
  const kept: string[] = [];
  for (const dir of [...extraDirs, ...candidateOsSystemDirs()]) {
    if (!existsSync(dir)) continue;
    if (isRepoTargetDir(dir, repoRoot)) continue;
    if (directoryHasExecutable(dir, "bun") || directoryHasExecutable(dir, "node")) continue;
    if (!kept.includes(dir)) kept.push(dir);
  }

  if (process.platform !== "win32" && !kept.some((dir) => existsSync(join(dir, "sh")))) {
    const shFallback = existsSync("/bin/sh") ? "/bin/sh" : "/usr/bin/sh";
    if (existsSync(shFallback)) {
      const minimalBin = join(workRoot, "zero-node-bun-sysbin");
      await mkdir(minimalBin, { recursive: true });
      const shLink = join(minimalBin, "sh");
      if (!existsSync(shLink)) {
        await symlink(shFallback, shLink);
      }
      kept.push(minimalBin);
    }
  }

  const stripped = kept.join(delimiter);
  assert(!pathHasExecutable(stripped, "bun"), `Stripped portable PATH unexpectedly still resolves bun: ${stripped}`);
  assert(!pathHasExecutable(stripped, "node"), `Stripped portable PATH unexpectedly still resolves node: ${stripped}`);
  return stripped;
}

async function resolveRealNodeExecutable(): Promise<string> {
  const child = Bun.spawn(["node", "-p", "process.execPath"], {
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ]);
  if (exitCode !== 0 || !stdout.trim()) {
    throw new Error(`Failed to resolve real node executable (exit ${exitCode}): ${stderr}`);
  }
  return stdout.trim();
}

async function buildPureNodePath(
  workRoot: string,
  repoRoot: string,
  realNodeExe: string,
  extraDirs: string[] = [],
): Promise<string> {
  const nodeDir = dirname(realNodeExe);
  const dirs: string[] = [...extraDirs];

  if (!directoryHasExecutable(nodeDir, "bun") && !isRepoTargetDir(nodeDir, repoRoot)) {
    dirs.push(nodeDir);
  } else {
    const isolatedNodeBin = join(workRoot, "pure-node-bin");
    await mkdir(isolatedNodeBin, { recursive: true });
    const targetName = process.platform === "win32" ? "node.exe" : "node";
    const targetPath = join(isolatedNodeBin, targetName);
    if (!existsSync(targetPath)) {
      if (process.platform === "win32") {
        await copyFile(realNodeExe, targetPath);
      } else {
        await symlink(realNodeExe, targetPath);
      }
    }
    dirs.push(isolatedNodeBin);
  }

  for (const dir of candidateOsSystemDirs()) {
    if (!existsSync(dir)) continue;
    if (isRepoTargetDir(dir, repoRoot)) continue;
    if (directoryHasExecutable(dir, "bun")) continue;
    if (!dirs.includes(dir)) dirs.push(dir);
  }

  const purePath = dirs.join(delimiter);
  assert(pathHasExecutable(purePath, "node"), `Pure-Node PATH does not resolve node: ${purePath}`);
  assert(!pathHasExecutable(purePath, "bun"), `Pure-Node PATH unexpectedly resolves bun: ${purePath}`);
  return purePath;
}

function buildHermeticEnv(options: {
  pathValue: string;
  configDir: string;
  extraEnv?: Record<string, string | undefined>;
}): Record<string, string> {
  const env: Record<string, string> = {};
  for (const key of PASSTHROUGH_ENV_KEYS) {
    const value = process.env[key];
    if (value !== undefined) {
      env[key] = value;
    }
  }
  env.PATH = options.pathValue;
  env.VESICLE_CONFIG_DIR = options.configDir;
  if (options.extraEnv) {
    for (const [key, value] of Object.entries(options.extraEnv)) {
      if (value === undefined) {
        delete env[key];
      } else {
        env[key] = value;
      }
    }
  }
  return env;
}

function buildNpmCliEnv(npmCache: string): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value === undefined) continue;
    if (/^vesicle_/i.test(key)) continue;
    env[key] = value;
  }
  env.npm_config_cache = npmCache;
  env.npm_config_update_notifier = "false";
  env.npm_config_fund = "false";
  return env;
}

function escapeWindowsCommand(value: string): string {
  return value.replace(WINDOWS_META_CHARACTERS, "^$1");
}

function escapeWindowsArgument(value: string, doubleEscape: boolean): string {
  let escaped = value.replace(/(?=(\\+?)?)\1"/g, '$1$1\\"');
  escaped = escaped.replace(/(?=(\\+?)?)\1$/g, "$1$1");
  escaped = `"${escaped}"`.replace(WINDOWS_META_CHARACTERS, "^$1");
  return doubleEscape ? escaped.replace(WINDOWS_META_CHARACTERS, "^$1") : escaped;
}

function wrapCommandForWindows(command: string[]): string[] {
  const executable = command[0] ?? "";
  if (
    process.platform !== "win32" ||
    (executable !== "npm" && !executable.toLowerCase().endsWith(".cmd"))
  ) {
    return command;
  }
  const doubleEscape = /node_modules[\\/]\.bin[\\/][^\\/]+\.cmd$/i.test(executable);
  const shellCommand = [
    escapeWindowsCommand(executable),
    ...command.slice(1).map((arg) => escapeWindowsArgument(arg, doubleEscape)),
  ].join(" ");
  return [process.env.ComSpec ?? "cmd.exe", "/d", "/s", "/c", `"${shellCommand}"`];
}

async function runProcess(
  command: string[],
  options: {
    cwd: string;
    env: Record<string, string>;
    timeoutMs?: number;
  },
): Promise<SpawnOutput> {
  const timeoutMs = options.timeoutMs ?? 60_000;
  const wrapped = wrapCommandForWindows(command);
  const child = Bun.spawn(wrapped, {
    cwd: options.cwd,
    env: options.env,
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
    windowsVerbatimArguments: process.platform === "win32" && wrapped !== command,
  });

  const stdoutPromise = new Response(child.stdout).text();
  const stderrPromise = new Response(child.stderr).text();
  let timer: ReturnType<typeof setTimeout> | undefined;
  const exitCode = await Promise.race([
    child.exited,
    new Promise<undefined>((resolveTimeout) => {
      timer = setTimeout(() => resolveTimeout(undefined), timeoutMs);
    }),
  ]);
  if (timer !== undefined) {
    clearTimeout(timer);
  }
  if (exitCode === undefined) {
    child.kill();
  }
  const [stdout, stderr] = await Promise.all([stdoutPromise, stderrPromise]);
  if (exitCode === undefined) {
    return {
      exitCode: 124,
      stdout,
      stderr: `${stderr}\nCommand timed out after ${timeoutMs}ms: ${command.join(" ")}`,
    };
  }
  return { exitCode, stdout, stderr };
}

async function resolveBinaryForSmoke(repoRoot: string, explicitBinary?: string): Promise<string> {
  if (explicitBinary) {
    const resolved = resolve(explicitBinary);
    const info = await stat(resolved).catch(() => null);
    if (!info?.isFile()) {
      throw new Error(`Specified --binary does not exist: ${resolved}`);
    }
    return resolved;
  }

  for (const profile of ["debug", "release"] as const) {
    const candidate = await resolveCargoBinaryPath(repoRoot, profile);
    const info = await stat(candidate).catch(() => null);
    if (info?.isFile()) {
      return candidate;
    }
  }

  console.log("No prebuilt prism-vesicle binary found; building debug binary via cargo...");
  return buildCargoProductBinary({
    repoRoot,
    version: "2.0.0-rc.1",
    profile: "debug",
  });
}

async function readBinaryVersion(binaryPath: string): Promise<string> {
  const child = Bun.spawn([binaryPath, "--version"], {
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ]);
  if (exitCode !== 0 || !stdout.trim()) {
    throw new Error(`Failed to read --version from ${binaryPath} (exit ${exitCode}): ${stderr}`);
  }
  return validateSemver(stdout.trim());
}

async function seedIsolatedConfig(configDir: string): Promise<void> {
  await mkdir(configDir, { recursive: true });
  await writeFile(
    join(configDir, "providers.yaml"),
    [
      "default:",
      "  provider: isolated-smoke",
      "  model: smoke-model",
      "providers:",
      "  isolated-smoke:",
      "    protocol: openai-chat-compatible",
      `    baseUrl: http://127.0.0.1:9/v1?token=${URL_SECRET_CANARY}`,
      "    apiKeyEnv: SMOKE_TEST_API_KEY",
      "    models:",
      "      - smoke-model",
      "",
    ].join("\n"),
    "utf8",
  );
  await writeFile(join(configDir, ".env"), `SMOKE_TEST_API_KEY=${SECRET_CANARY}\n`, "utf8");
}

function assertNoStackTrace(text: string, label: string): void {
  assert(
    !/panicked at|stack backtrace|at file:\/\/|node:internal|\n\s+at\s+/.test(text),
    `${label} unexpectedly emitted a stack trace:\n${text.slice(0, 600)}`,
  );
}

function assertNoSecretLeak(output: SpawnOutput, label: string): void {
  const combined = `${output.stdout}\n${output.stderr}`;
  assert(!combined.includes(SECRET_CANARY), `${label} leaked API key secret canary!`);
  assert(!combined.includes(URL_SECRET_CANARY), `${label} leaked URL query secret canary!`);
}

async function resolveSkillWrapperRunner(
  scriptDir: string,
  baseName: string,
  strippedPath: string,
): Promise<{ command: string[]; scriptPath: string }> {
  if (process.platform === "win32") {
    const scriptPath = join(scriptDir, `${baseName}.ps1`);
    const psExe = pathHasExecutable(strippedPath, "pwsh") ? "pwsh" : "powershell";
    return {
      command: [psExe, "-NoLogo", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", scriptPath],
      scriptPath,
    };
  }
  const scriptPath = join(scriptDir, `${baseName}.sh`);
  return {
    command: ["sh", scriptPath],
    scriptPath,
  };
}

function npmBinPath(root: string, globalInstall: boolean): string {
  if (process.platform === "win32") {
    return globalInstall ? join(root, "vesicle.cmd") : join(root, ".bin", "vesicle.cmd");
  }
  return join(root, globalInstall ? "bin" : ".bin", "vesicle");
}

function assertCleanNpmInstall(label: string, result: SpawnOutput): void {
  const combined = `${result.stdout}${result.stderr}`;
  assert(result.exitCode === 0, `${label} failed (exit ${result.exitCode}):\n${combined.slice(-4000)}`);
  assert(
    !/npm warn|ERESOLVE|deprecated|peer dependency/i.test(combined),
    `${label} emitted npm warnings:\n${combined.slice(-4000)}`,
  );
}

function assertCleanNpmTree(label: string, result: SpawnOutput): void {
  const combined = `${result.stdout}${result.stderr}`;
  assert(
    result.exitCode === 0 && !/invalid|extraneous|ELSPROBLEMS/i.test(combined),
    `${label} is not clean (exit ${result.exitCode}):\n${combined.slice(-4000)}`,
  );
  const foundForbidden = FORBIDDEN_NPM_PACKAGE_PATTERNS.filter(({ pattern }) => pattern.test(combined)).map(
    ({ label: pkgLabel }) => pkgLabel,
  );
  assert(
    foundForbidden.length === 0,
    `${label} unexpectedly contains legacy TS/OpenTUI/Bun dependencies: ${foundForbidden.join(", ")}\n${combined.slice(-4000)}`,
  );
}

async function assertNpmCliConsumer(options: {
  label: string;
  executable: string;
  projectDir: string;
  configDir: string;
  pureNodePath: string;
  expectedVersion: string;
}): Promise<void> {
  const env = buildHermeticEnv({
    pathValue: options.pureNodePath,
    configDir: options.configDir,
  });

  for (const flag of ["--version", "-v"]) {
    const out = await runProcess([options.executable, flag], { cwd: options.projectDir, env });
    assert(out.exitCode === 0, `${options.label} ${flag} failed: ${out.stderr}`);
    assert(out.stderr.trim() === "", `${options.label} ${flag} wrote stderr: ${out.stderr}`);
    assert(
      out.stdout.trim() === options.expectedVersion,
      `${options.label} ${flag} printed "${out.stdout.trim()}", expected "${options.expectedVersion}"`,
    );
  }

  const doctor = await runProcess([options.executable, "doctor"], { cwd: options.projectDir, env });
  assert(doctor.exitCode === 0, `${options.label} doctor failed: ${doctor.stderr}`);
  assert(doctor.stdout.includes("Prism Vesicle Doctor"), `${options.label} doctor missing header`);
  assert(doctor.stdout.includes("Project:"), `${options.label} doctor missing Project line`);
  assert(doctor.stdout.includes(options.configDir), `${options.label} doctor missing isolated config dir`);
  assertNoSecretLeak(doctor, `${options.label} doctor`);

  const assets = await runProcess([options.executable, "assets", "status"], { cwd: options.projectDir, env });
  assert(assets.exitCode === 0, `${options.label} assets status failed: ${assets.stderr}`);
  assert(assets.stdout.includes("Prism Vesicle Assets"), `${options.label} assets status missing header`);

  const skills = await runProcess([options.executable, "skills", "list"], { cwd: options.projectDir, env });
  assert(skills.exitCode === 0, `${options.label} skills list failed: ${skills.stderr}`);
  for (const skillName of ["vesicle-docs", "novel-outline-v3", "skillify", "update-config"]) {
    assert(skills.stdout.includes(skillName), `${options.label} skills list missing ${skillName}`);
  }
  assert(skills.stdout.includes("[host]"), `${options.label} skills list missing [host] scope`);

  const promptShape = await runProcess([options.executable, "prompt", "shape", "--engine", "etl"], {
    cwd: options.projectDir,
    env,
  });
  assert(promptShape.exitCode === 0, `${options.label} prompt shape failed: ${promptShape.stderr}`);
  assert(promptShape.stdout.includes("Engine: etl"), `${options.label} prompt shape missing Engine: etl`);

  const markdown = await runProcess([options.executable, "debug", "markdown-runtime"], {
    cwd: options.projectDir,
    env,
  });
  assert(markdown.exitCode === 0, `${options.label} debug markdown-runtime failed: ${markdown.stderr}`);
  const markdownJson = JSON.parse(markdown.stdout.trim()) as { engine?: string; ok?: boolean };
  assert(
    markdownJson.engine === "ratatui-pulldown-cmark" && markdownJson.ok === true,
    `${options.label} debug markdown-runtime unexpected JSON: ${markdown.stdout}`,
  );

  const bootstrap = await runProcess([options.executable, "debug", "tui-bootstrap"], {
    cwd: options.projectDir,
    env,
  });
  assert(bootstrap.exitCode === 0, `${options.label} debug tui-bootstrap failed: ${bootstrap.stderr}`);
  const bootstrapJson = JSON.parse(bootstrap.stdout.trim()) as { ok?: boolean; bundle?: boolean };
  assert(
    bootstrapJson.ok === true && bootstrapJson.bundle === true,
    `${options.label} debug tui-bootstrap unexpected JSON: ${bootstrap.stdout}`,
  );
}

function inferBuildProfile(binaryPath: string): BuildProfile {
  return /(?:^|[\\/])release[\\/]/i.test(binaryPath) ? "release" : "debug";
}

function parseCliArgs(argv: string[]): { binary?: string; version?: string; profile?: BuildProfile } {
  let binary: string | undefined;
  let version: string | undefined;
  let profile: BuildProfile | undefined;
  for (let index = 0; index < argv.length; index += 1) {
    const token = argv[index];
    if (token === "--binary") {
      const value = argv[index + 1];
      if (!value) throw new Error("--binary requires a file path.");
      binary = value;
      index += 1;
    } else if (token === "--version") {
      const value = argv[index + 1];
      if (!value) throw new Error("--version requires a semver string.");
      version = validateSemver(value);
      index += 1;
    } else if (token === "--profile") {
      const value = argv[index + 1];
      if (value !== "release" && value !== "debug") {
        throw new Error(`--profile must be "release" or "debug", got "${value ?? ""}".`);
      }
      profile = value;
      index += 1;
    } else if (token === "--help" || token === "-h") {
      console.log(
        "Usage: bun run scripts/smoke/migration/rust-s5-portable-and-npm.ts [--binary <path>] [--version <semver>] [--profile release|debug]",
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${token}`);
    }
  }
  return { binary, version, profile };
}

async function main(): Promise<void> {
  const cliArgs = parseCliArgs(process.argv.slice(2));
  const repoRoot = getRepoRoot();
  const binaryPath = await resolveBinaryForSmoke(repoRoot, cliArgs.binary);
  const expectedVersion = cliArgs.version ?? (await readBinaryVersion(binaryPath));
  const realNodeExe = await resolveRealNodeExecutable();

  const workRoot = await mkdtemp(join(tmpdir(), "prism-vesicle-s5-smoke-"));
  const results: ScenarioResult[] = [];
  const runScenario = async (suite: "A" | "B" | "C", name: string, fn: () => Promise<void>): Promise<void> => {
    try {
      await fn();
      results.push({ suite, name, ok: true, detail: "ok" });
    } catch (error) {
      results.push({
        suite,
        name,
        ok: false,
        detail: error instanceof Error ? error.message : String(error),
      });
    }
  };

  try {
    const cjkProject = join(workRoot, "项目 空间");
    const configDir = join(workRoot, "config");
    await mkdir(cjkProject, { recursive: true });
    await seedIsolatedConfig(configDir);

    const zeroNodeBunPath = await buildZeroNodeBunPath(workRoot, repoRoot);
    const portableEnv = buildHermeticEnv({ pathValue: zeroNodeBunPath, configDir });

    // =========================================================================
    // Suite A — Isolated Portable Directory (ZERO Node/Bun on PATH)
    // =========================================================================
    const releaseOutDir = join(workRoot, "rust-rc-release");
    const release = await buildRustRelease({
      repoRoot,
      version: expectedVersion,
      profile: cliArgs.profile ?? inferBuildProfile(binaryPath),
      outDir: releaseOutDir,
      binaryPath,
    });
    const portableBin = release.stagedBinaryPath;

    await runScenario("A", "release staging wrote checksums.txt, build-manifest.json, and assets zip", async () => {
      const checksums = await readFile(release.checksumsPath, "utf8");
      const manifestRaw = await readFile(release.manifestPath, "utf8");
      const manifest = JSON.parse(manifestRaw) as { version: string; artifacts: Array<{ path: string; sha256: string }> };
      assert(manifest.version === expectedVersion, `Manifest version mismatch: ${manifest.version}`);
      assert(manifest.artifacts.length === 3, `Expected 3 manifest artifacts, got ${manifest.artifacts.length}`);
      for (const item of manifest.artifacts) {
        assert(checksums.includes(`${item.sha256}  ${item.path}`), `checksums.txt missing ${item.path}`);
      }
      assert(existsSync(release.assetsZipPath), `Assets zip missing at ${release.assetsZipPath}`);
    });

    await runScenario("A", "--version and -v print exact bare version (zero Node/Bun PATH)", async () => {
      for (const flag of ["--version", "-v"]) {
        const out = await runProcess([portableBin, flag], { cwd: cjkProject, env: portableEnv });
        assert(out.exitCode === 0, `${flag} exited ${out.exitCode}: ${out.stderr}`);
        assert(out.stderr === "", `${flag} emitted stderr: ${out.stderr}`);
        assert(out.stdout.trim() === expectedVersion, `${flag} printed "${out.stdout.trim()}", expected "${expectedVersion}"`);
      }
    });

    await runScenario("A", "-- -nope classifies dash token as path and reports missing directory", async () => {
      const out = await runProcess([portableBin, "--", "-nope"], { cwd: cjkProject, env: portableEnv });
      assert(out.exitCode !== 0, "Expected non-zero exit for missing directory");
      assert(out.stderr.includes("does not exist"), `Expected 'does not exist', got: ${out.stderr}`);
      assert(!out.stderr.includes("Unknown option"), `Unexpected option error: ${out.stderr}`);
    });

    await runScenario("A", "--unknown-flag exits 2 with Unknown option", async () => {
      const out = await runProcess([portableBin, "--unknown-flag"], { cwd: cjkProject, env: portableEnv });
      assert(out.exitCode === 2, `Expected exit 2, got ${out.exitCode}: ${out.stderr}`);
      assert(out.stderr.includes("Unknown option"), `Expected 'Unknown option', got: ${out.stderr}`);
    });

    await runScenario("A", "debug markdown-runtime reports ratatui-pulldown-cmark ok=true", async () => {
      const out = await runProcess([portableBin, "debug", "markdown-runtime"], { cwd: cjkProject, env: portableEnv });
      assert(out.exitCode === 0, `Exit ${out.exitCode}: ${out.stderr}`);
      const parsed = JSON.parse(out.stdout.trim()) as { engine?: string; ok?: boolean };
      assert(parsed.engine === "ratatui-pulldown-cmark", `Unexpected engine: ${out.stdout}`);
      assert(parsed.ok === true, `Expected ok=true: ${out.stdout}`);
    });

    await runScenario("A", "debug tui-bootstrap reports ok=true from isolated portable layout", async () => {
      const out = await runProcess([portableBin, "debug", "tui-bootstrap"], { cwd: cjkProject, env: portableEnv });
      assert(out.exitCode === 0, `Exit ${out.exitCode}: ${out.stderr}`);
      const parsed = JSON.parse(out.stdout.trim()) as { ok?: boolean; bundle?: boolean };
      assert(parsed.ok === true && parsed.bundle === true, `Unexpected bootstrap output: ${out.stdout}`);
    });

    await runScenario("A", "assets status and assets materialize work inside CJK+space project dir", async () => {
      const statusOut = await runProcess([portableBin, "assets", "status"], { cwd: cjkProject, env: portableEnv });
      assert(statusOut.exitCode === 0, `assets status exit ${statusOut.exitCode}: ${statusOut.stderr}`);
      assert(statusOut.stdout.includes("Prism Vesicle Assets"), `Missing header: ${statusOut.stdout}`);

      const matOut = await runProcess(
        [portableBin, "assets", "materialize", "assets/prompts/shared/vesicle-base.md"],
        { cwd: cjkProject, env: portableEnv },
      );
      assert(matOut.exitCode === 0, `assets materialize exit ${matOut.exitCode}: ${matOut.stderr}`);
      const materializedFile = join(cjkProject, "assets", "prompts", "shared", "vesicle-base.md");
      assert(existsSync(materializedFile), `Materialized file missing at ${materializedFile}`);
    });

    await runScenario("A", "doctor reports CJK+space Project and isolated config with zero secret leak", async () => {
      const out = await runProcess([portableBin, "doctor"], { cwd: cjkProject, env: portableEnv });
      assert(out.exitCode === 0, `doctor exit ${out.exitCode}: ${out.stderr}`);
      assert(out.stdout.includes("Prism Vesicle Doctor"), `Missing doctor header: ${out.stdout}`);
      const projectLine = out.stdout
        .split(/\r?\n/)
        .find((line) => line.startsWith("Project: "));
      assert(projectLine !== undefined, `Missing Project: line in doctor output:\n${out.stdout}`);
      const reportedProject = await realpath(projectLine.slice("Project: ".length).trim());
      const expectedProject = await realpath(cjkProject);
      assert(
        reportedProject === expectedProject,
        `doctor reported Project "${reportedProject}", expected "${expectedProject}"`,
      );
      assert(out.stdout.includes(configDir), `doctor missing isolated config dir ${configDir}`);
      assertNoSecretLeak(out, "portable doctor");
    });

    await runScenario("A", "prompt shape --engine etl succeeds from isolated portable layout", async () => {
      const out = await runProcess([portableBin, "prompt", "shape", "--engine", "etl"], {
        cwd: cjkProject,
        env: portableEnv,
      });
      assert(out.exitCode === 0, `prompt shape exit ${out.exitCode}: ${out.stderr}`);
      assert(out.stdout.includes("Engine: etl"), `Unexpected prompt shape output: ${out.stdout}`);
    });

    await runScenario("A", "skills list and skills inspect vesicle-docs discover bundled host skills", async () => {
      const listOut = await runProcess([portableBin, "skills", "list"], { cwd: cjkProject, env: portableEnv });
      assert(listOut.exitCode === 0, `skills list exit ${listOut.exitCode}: ${listOut.stderr}`);
      assert(listOut.stdout.includes("vesicle-docs"), `vesicle-docs missing:\n${listOut.stdout}`);
      assert(listOut.stdout.includes("[host]"), `[host] scope missing:\n${listOut.stdout}`);

      const inspectOut = await runProcess([portableBin, "skills", "inspect", "vesicle-docs"], {
        cwd: cjkProject,
        env: portableEnv,
      });
      assert(inspectOut.exitCode === 0, `skills inspect exit ${inspectOut.exitCode}: ${inspectOut.stderr}`);
      assert(inspectOut.stdout.includes("Name: vesicle-docs"), `Missing Name:\n${inspectOut.stdout}`);
      assert(inspectOut.stdout.includes("Scope: host"), `Missing Scope:\n${inspectOut.stdout}`);
      assert(inspectOut.stdout.includes("Resources:"), `Missing Resources:\n${inspectOut.stdout}`);
    });

    await runScenario("A", "non-TTY bare launch exits non-zero with empty stdout and stderr diagnostic", async () => {
      const out = await runProcess([portableBin], { cwd: cjkProject, env: portableEnv });
      assert(out.exitCode !== 0, "Expected non-zero exit for non-TTY bare launch");
      assert(out.stdout === "", `Expected empty stdout on non-TTY launch, got: ${out.stdout}`);
      assert(out.stderr.trim().length > 0, "Expected diagnostic on stderr for non-TTY launch");
      assertNoStackTrace(out.stderr, "non-TTY launch");
    });

    await runScenario("A", "corrupt harness-manifest.json fails closed on assets status and debug tui-bootstrap", async () => {
      const corruptDir = join(workRoot, "portable-corrupt");
      await cp(release.portableDir, corruptDir, { recursive: true });
      await writeFile(join(corruptDir, "harness-manifest.json"), "{ invalid json manifest }}}", "utf8");
      const corruptBin = join(corruptDir, binaryFileNameForPlatform());

      const statusOut = await runProcess([corruptBin, "assets", "status"], { cwd: cjkProject, env: portableEnv });
      assert(statusOut.exitCode !== 0, "assets status must fail closed on corrupt manifest");
      assert(statusOut.stdout === "", `assets status wrote stdout on corrupt manifest: ${statusOut.stdout}`);
      assert(/manifest/i.test(statusOut.stderr), `Expected manifest error in stderr: ${statusOut.stderr}`);
      assertNoStackTrace(statusOut.stderr, "corrupt assets status");

      const bootstrapOut = await runProcess([corruptBin, "debug", "tui-bootstrap"], {
        cwd: cjkProject,
        env: portableEnv,
      });
      assert(bootstrapOut.exitCode !== 0, "debug tui-bootstrap must fail closed on corrupt manifest");
      const parsed = JSON.parse(bootstrapOut.stdout.trim()) as { ok?: boolean; bundle?: boolean };
      assert(parsed.ok === false && parsed.bundle === false, `Unexpected corrupt bootstrap JSON: ${bootstrapOut.stdout}`);
      assertNoStackTrace(bootstrapOut.stderr, "corrupt debug tui-bootstrap");
    });

    // =========================================================================
    // Suite B — All 4 Bundled First-Party Skills Self-Invoking Installed Binary
    // =========================================================================
    const installedPortableDir = join(workRoot, "installed-portable");
    await cp(release.portableDir, installedPortableDir, { recursive: true });
    const installedVesicleName = process.platform === "win32" ? "vesicle.exe" : "vesicle";
    const installedVesiclePath = join(installedPortableDir, installedVesicleName);
    await copyFile(join(installedPortableDir, binaryFileNameForPlatform()), installedVesiclePath);
    if (process.platform !== "win32") {
      await chmod(installedVesiclePath, 0o755);
    }

    const skillsPath = await buildZeroNodeBunPath(workRoot, repoRoot, [installedPortableDir]);
    const skillsBaseEnv = buildHermeticEnv({ pathValue: skillsPath, configDir });
    const skillsProject = join(workRoot, "技能 项目");
    await mkdir(skillsProject, { recursive: true });

    await runScenario("B", "installed portable `vesicle` resolves on stripped PATH with zero Node/Bun", async () => {
      const out = await runProcess([installedVesicleName, "--version"], {
        cwd: skillsProject,
        env: skillsBaseEnv,
      });
      assert(out.exitCode === 0, `vesicle --version failed: ${out.stderr}`);
      assert(out.stdout.trim() === expectedVersion, `Unexpected version "${out.stdout.trim()}"`);
    });

    await runScenario("B", "vesicle-docs skill loads from installed portable host-assets", async () => {
      const out = await runProcess([installedVesicleName, "skills", "inspect", "vesicle-docs", "--json"], {
        cwd: skillsProject,
        env: skillsBaseEnv,
      });
      assert(out.exitCode === 0, `inspect vesicle-docs failed: ${out.stderr}`);
      const parsed = JSON.parse(out.stdout) as {
        valid?: boolean;
        scope?: string;
        path?: string;
        resources?: Array<{ path: string }>;
      };
      assert(parsed.valid === true && parsed.scope === "host", `Invalid vesicle-docs metadata: ${out.stdout}`);
      const expectedRoot = await realpath(installedPortableDir);
      const actualSkillPath = await realpath(parsed.path ?? "");
      assert(
        actualSkillPath.startsWith(expectedRoot),
        `vesicle-docs resolved outside installed portable dir: ${actualSkillPath}`,
      );
      assert(
        parsed.resources?.some((r) => r.path === "references/index.md"),
        `vesicle-docs missing references/index.md`,
      );
    });

    await runScenario("B", "novel-outline-v3 skill inspects and copies template via installed portable binary", async () => {
      const inspectOut = await runProcess([installedVesicleName, "skills", "inspect", "novel-outline-v3", "--json"], {
        cwd: skillsProject,
        env: skillsBaseEnv,
      });
      assert(inspectOut.exitCode === 0, `inspect novel-outline-v3 failed: ${inspectOut.stderr}`);
      const parsed = JSON.parse(inspectOut.stdout) as { valid?: boolean; scope?: string; resources?: Array<{ path: string }> };
      assert(parsed.valid === true && parsed.scope === "host", `Invalid novel-outline-v3 metadata: ${inspectOut.stdout}`);
      assert(
        parsed.resources?.some((r) => r.path === "references/templates.md"),
        "novel-outline-v3 missing references/templates.md",
      );

      const copyOut = await runProcess(
        [installedVesicleName, "skills", "copy-template", "novel-outline-v3", "references/templates.md", "workspace/outline-template.md"],
        { cwd: skillsProject, env: skillsBaseEnv },
      );
      assert(copyOut.exitCode === 0, `copy-template failed: ${copyOut.stderr}`);
      assert(
        existsSync(join(skillsProject, "workspace", "outline-template.md")),
        "Copied novel-outline-v3 template missing in workspace/outline-template.md",
      );
    });

    await runScenario("B", "skillify wrapper self-invokes installed portable binary (validate, publish, fail-closed)", async () => {
      const inspectOut = await runProcess([installedVesicleName, "skills", "inspect", "skillify", "--json"], {
        cwd: skillsProject,
        env: skillsBaseEnv,
      });
      assert(inspectOut.exitCode === 0, `inspect skillify failed: ${inspectOut.stderr}`);

      const draftDir = join(skillsProject, "tmp", "skillify", "s5-smoke-skill");
      await mkdir(draftDir, { recursive: true });
      await writeFile(
        join(draftDir, "SKILL.md"),
        [
          "---",
          "name: s5-smoke-skill",
          "description: Temporary draft published by S5 portable skillify smoke check.",
          "---",
          "",
          "# S5 Smoke Skill",
          "",
          "Verify self-invocation through the installed Rust binary.",
          "",
        ].join("\n"),
        "utf8",
      );

      const scriptsDir = join(installedPortableDir, "host-assets", "skills", "skillify", "scripts");
      const { command } = await resolveSkillWrapperRunner(scriptsDir, "publish_skill", skillsPath);
      const selfInvokeEnv = buildHermeticEnv({
        pathValue: skillsPath,
        configDir,
        extraEnv: { VESICLE_SELF_EXECUTABLE: installedVesiclePath },
      });

      const validateOut = await runProcess([...command, "validate", "tmp/skillify/s5-smoke-skill"], {
        cwd: skillsProject,
        env: selfInvokeEnv,
      });
      assert(validateOut.exitCode === 0, `skillify validate failed (exit ${validateOut.exitCode}): ${validateOut.stdout}\n${validateOut.stderr}`);
      const validateJson = JSON.parse(validateOut.stdout.trim()) as { schema?: string; operation?: string; ok?: boolean };
      assert(
        validateJson.schema === "vesicle.skill-draft/v1" &&
          validateJson.operation === "validate" &&
          validateJson.ok === true,
        `Unexpected skillify validate JSON: ${validateOut.stdout}`,
      );

      const publishOut = await runProcess([...command, "publish", "tmp/skillify/s5-smoke-skill", "project"], {
        cwd: skillsProject,
        env: selfInvokeEnv,
      });
      assert(publishOut.exitCode === 0, `skillify publish failed (exit ${publishOut.exitCode}): ${publishOut.stdout}\n${publishOut.stderr}`);
      const publishJson = JSON.parse(publishOut.stdout.trim()) as {
        operation?: string;
        ok?: boolean;
        destination?: string;
      };
      assert(
        publishJson.operation === "publish" &&
          publishJson.ok === true &&
          publishJson.destination === ".agents/skills/s5-smoke-skill",
        `Unexpected publish JSON: ${publishOut.stdout}`,
      );
      assert(
        existsSync(join(skillsProject, ".agents", "skills", "s5-smoke-skill", "SKILL.md")),
        "Published skill file missing under .agents/skills/s5-smoke-skill/SKILL.md",
      );

      // Fail-closed check when VESICLE_SELF_EXECUTABLE is absent.
      const unconfigured = await runProcess([...command, "validate", "tmp/skillify/s5-smoke-skill"], {
        cwd: skillsProject,
        env: skillsBaseEnv,
      });
      assert(unconfigured.exitCode === 1, `Expected exit 1 without VESICLE_SELF_EXECUTABLE, got ${unconfigured.exitCode}`);
      const failJson = JSON.parse(unconfigured.stdout.trim()) as { ok?: boolean };
      assert(failJson.ok === false, `Expected ok=false without VESICLE_SELF_EXECUTABLE: ${unconfigured.stdout}`);
    });

    await runScenario("B", "update-config wrapper self-invokes installed portable binary (path, show, validate, fail-closed)", async () => {
      const inspectOut = await runProcess([installedVesicleName, "skills", "inspect", "update-config", "--json"], {
        cwd: skillsProject,
        env: skillsBaseEnv,
      });
      assert(inspectOut.exitCode === 0, `inspect update-config failed: ${inspectOut.stderr}`);

      const scriptsDir = join(installedPortableDir, "host-assets", "skills", "update-config", "scripts");
      const { command } = await resolveSkillWrapperRunner(scriptsDir, "update_config", skillsPath);
      const selfInvokeEnv = buildHermeticEnv({
        pathValue: skillsPath,
        configDir,
        extraEnv: { VESICLE_SELF_EXECUTABLE: installedVesiclePath },
      });

      const pathOut = await runProcess([...command, "path"], { cwd: skillsProject, env: selfInvokeEnv });
      assert(pathOut.exitCode === 0, `update_config path failed: ${pathOut.stderr}`);
      assert(pathOut.stdout.includes(configDir), `update_config path did not return ${configDir}: ${pathOut.stdout}`);

      const showOut = await runProcess([...command, "show", "providers"], { cwd: skillsProject, env: selfInvokeEnv });
      assert(showOut.exitCode === 0, `update_config show providers failed: ${showOut.stderr}`);
      assert(showOut.stdout.includes("isolated-smoke"), `update_config show providers missing provider: ${showOut.stdout}`);
      assert(!showOut.stdout.includes(SECRET_CANARY), "update_config show providers leaked .env secret canary!");

      const envShowOut = await runProcess([...command, "show", "env"], { cwd: skillsProject, env: selfInvokeEnv });
      assert(envShowOut.exitCode === 0, `update_config show env failed: ${envShowOut.stderr}`);
      assert(envShowOut.stdout.includes("SMOKE_TEST_API_KEY=<set>"), `update_config show env did not mask secret: ${envShowOut.stdout}`);
      assert(!envShowOut.stdout.includes(SECRET_CANARY), "update_config show env leaked .env secret canary!");

      const validateOut = await runProcess([...command, "validate"], { cwd: skillsProject, env: selfInvokeEnv });
      assert(validateOut.exitCode === 0, `update_config validate failed: ${validateOut.stderr}`);
      const validateJson = JSON.parse(validateOut.stdout.trim()) as { ok?: boolean };
      assert(validateJson.ok === true, `update_config validate expected ok=true: ${validateOut.stdout}`);

      const unconfigured = await runProcess([...command, "path"], { cwd: skillsProject, env: skillsBaseEnv });
      assert(unconfigured.exitCode === 1, `Expected exit 1 without VESICLE_SELF_EXECUTABLE, got ${unconfigured.exitCode}`);
      const failJson = JSON.parse(unconfigured.stdout.trim()) as { ok?: boolean };
      assert(failJson.ok === false, `Expected ok=false without VESICLE_SELF_EXECUTABLE: ${unconfigured.stdout}`);
    });

    // =========================================================================
    // Suite C — Pure-Node Thin npm RC Consumer
    // =========================================================================
    const npmOutDir = join(workRoot, "rust-npm-rc");
    const globalPrefix = join(workRoot, "npm-global-prefix");
    const localProject = join(workRoot, "npm-local-consumer");
    const npmCache = join(workRoot, "npm-cache");
    await mkdir(globalPrefix, { recursive: true });
    await mkdir(localProject, { recursive: true });
    await mkdir(npmCache, { recursive: true });

    const packed = await buildRustNpmRcPackage({
      repoRoot,
      version: expectedVersion,
      binaryPath,
      outDir: npmOutDir,
    });
    const pureNodePath = await buildPureNodePath(workRoot, repoRoot, realNodeExe);

    // npm CLI preserves proxy/CA/registry/Windows SystemDrive env (minus VESICLE_*);
    // installed `vesicle` execution stays strictly under buildHermeticEnv + pureNodePath.
    const npmCliEnv = buildNpmCliEnv(npmCache);

    const globalExecutable = npmBinPath(globalPrefix, true);
    const localExecutable = npmBinPath(join(localProject, "node_modules"), false);

    await runScenario("C", "npm install -g produces clean tree with zero legacy TS/OpenTUI/Bun deps", async () => {
      const installOut = await runProcess(
        ["npm", "install", "-g", "--prefix", globalPrefix, packed.tarballPath],
        { cwd: cjkProject, env: npmCliEnv, timeoutMs: 120_000 },
      );
      assertCleanNpmInstall("global npm install", installOut);

      const lsOut = await runProcess(
        ["npm", "ls", "-g", "--prefix", globalPrefix, "--all"],
        { cwd: cjkProject, env: npmCliEnv },
      );
      assertCleanNpmTree("global npm ls", lsOut);
      assert(existsSync(globalExecutable), `Global vesicle shim missing at ${globalExecutable}`);
    });

    await runScenario("C", "local npm install + npm ls + npm audit pass with 0 vulnerabilities and 0 runtime deps", async () => {
      await writeFile(
        join(localProject, "package.json"),
        '{"name":"vesicle-rust-rc-consumer","version":"1.0.0","private":true}\n',
        "utf8",
      );
      const installOut = await runProcess(["npm", "install", packed.tarballPath], {
        cwd: localProject,
        env: npmCliEnv,
        timeoutMs: 120_000,
      });
      assertCleanNpmInstall("local npm install", installOut);

      const lsOut = await runProcess(["npm", "ls", "--all"], { cwd: localProject, env: npmCliEnv });
      assertCleanNpmTree("local npm ls", lsOut);

      const auditOut = await runProcess(["npm", "audit", "--omit=dev", "--audit-level=low"], {
        cwd: localProject,
        env: npmCliEnv,
        timeoutMs: 120_000,
      });
      const auditText = `${auditOut.stdout}${auditOut.stderr}`;
      assert(
        auditOut.exitCode === 0 && /found 0 vulnerabilities/i.test(auditText),
        `npm audit failed (exit ${auditOut.exitCode}):\n${auditText.slice(-3000)}`,
      );
      assert(existsSync(localExecutable), `Local vesicle shim missing at ${localExecutable}`);
    });

    await runScenario("C", "global npm `vesicle` runs all commands on pure Node (zero Bun on PATH) in CJK+space cwd", async () => {
      await assertNpmCliConsumer({
        label: "global npm vesicle",
        executable: globalExecutable,
        projectDir: cjkProject,
        configDir,
        pureNodePath,
        expectedVersion,
      });
    });

    await runScenario("C", "local npm `vesicle` runs all commands on pure Node (zero Bun on PATH) in CJK+space cwd", async () => {
      await assertNpmCliConsumer({
        label: "local npm vesicle",
        executable: localExecutable,
        projectDir: cjkProject,
        configDir,
        pureNodePath,
        expectedVersion,
      });
    });

    await runScenario("C", "VESICLE_LAUNCHER_PLATFORM=freebsd-x64 exits non-zero with actionable message and zero stack trace", async () => {
      const unsupportedEnv = buildHermeticEnv({
        pathValue: pureNodePath,
        configDir,
        extraEnv: { VESICLE_LAUNCHER_PLATFORM: "freebsd-x64" },
      });
      const out = await runProcess([globalExecutable, "--version"], {
        cwd: cjkProject,
        env: unsupportedEnv,
      });
      assert(out.exitCode === 1, `Expected exit 1 for unsupported platform, got ${out.exitCode}`);
      assert(out.stdout === "", `Expected empty stdout for unsupported platform, got: ${out.stdout}`);
      assert(out.stderr.includes("freebsd-x64"), `stderr must name freebsd-x64: ${out.stderr}`);
      assert(
        out.stderr.includes("Supported platform keys:") && /portable/i.test(out.stderr),
        `stderr must include supported platform keys and portable guidance: ${out.stderr}`,
      );
      assertNoStackTrace(out.stderr, "unsupported platform launcher error");
    });
  } finally {
    await rm(workRoot, {
      recursive: true,
      force: true,
      maxRetries: process.platform === "win32" ? 5 : 0,
      retryDelay: 100,
    }).catch(() => undefined);
  }

  for (const item of results) {
    const tag = item.ok ? "PASS" : "FAIL";
    console.log(`[${tag}] [Suite ${item.suite}] ${item.name}${item.ok ? "" : ` — ${item.detail}`}`);
  }
  const failed = results.filter((item) => !item.ok);
  console.log(`\nS5 portable + skills + pure-Node npm RC smoke: ${results.length - failed.length}/${results.length} passed.`);
  if (failed.length > 0) {
    throw new Error(`${failed.length} S5 smoke scenario(s) failed.`);
  }
}

await main();
