import { createHash } from "node:crypto";
import { access, cp, mkdir, readdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { basename, dirname, join, resolve, sep } from "node:path";
import { innoCompilerCandidates } from "./build-installer";
import { numericFileVersion } from "./windows-version";

export const DEFAULT_RUST_RC_VERSION = "2.0.0-rc.1";
export const DEFAULT_RUST_INSTALLER_OUT_DIR = "dist/rust-rc";
export const RUST_INSTALLER_STAGE_DIR = "dist/rust-installer-stage";
export const RUST_INSTALLER_EXE_NAME = "prism-vesicle.exe";

const REQUIRED_ROOT_FILES = ["harness-manifest.json", "LICENSE"] as const;
const REQUIRED_ROOT_DIRS = ["assets", "host-assets"] as const;
const REQUIRED_BRAND_FILES = [
  "brand/windows/prism-vesicle.ico",
  "brand/windows/prism-vesicle-wizard.png",
] as const;

const ALLOWED_STAGE_ROOT_ENTRIES = [
  "LICENSE",
  "assets",
  "brand",
  "harness-manifest.json",
  "host-assets",
  RUST_INSTALLER_EXE_NAME,
].sort();

const ALLOWED_BRAND_WINDOWS_ENTRIES = [
  "prism-vesicle-wizard.png",
  "prism-vesicle.ico",
].sort();

const SEMVER_PATTERN = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?$/;

export type RustInstallerProfile = "release" | "debug";

export interface StageRustWindowsInstallerOptions {
  rootDir?: string;
  binaryPath: string;
  stageDir?: string;
}

export interface BuildRustInstallerOptions {
  version: string;
  profile: RustInstallerProfile;
  binary?: string;
  outDir: string;
  smoke: boolean;
  help: boolean;
}

const USAGE = `Usage: bun scripts/build/build-rust-installer.ts [options]

Options:
  --version <semver>        Product version to build/verify (default: ${DEFAULT_RUST_RC_VERSION})
  --profile <release|debug> Cargo profile when building locally (default: release)
  --binary <path>           Prebuilt prism-vesicle.exe path (skips cargo build)
  --out-dir <path>          Output directory for installer and checksum (default: ${DEFAULT_RUST_INSTALLER_OUT_DIR})
  --smoke                   Run smoke-windows-installer.ps1 against the built installer
  -h, --help                Show this usage`;

export function rustInstallerFilename(version: string): string {
  const trimmed = version.trim();
  if (!SEMVER_PATTERN.test(trimmed)) {
    throw new Error(`Invalid Rust RC semver version: ${version}`);
  }
  numericFileVersion(trimmed);
  return `PrismVesicleSetup-${trimmed}-windows-x64.exe`;
}

async function assertPathKind(target: string, kind: "file" | "dir", label: string): Promise<void> {
  let info: Awaited<ReturnType<typeof stat>>;
  try {
    info = await stat(target);
  } catch {
    throw new Error(`Missing required ${label}: ${target}`);
  }
  if (kind === "file" && !info.isFile()) {
    throw new Error(`Expected file for ${label}: ${target}`);
  }
  if (kind === "dir" && !info.isDirectory()) {
    throw new Error(`Expected directory for ${label}: ${target}`);
  }
}

export async function assertRustInstallerPayload(stageDir: string): Promise<void> {
  const resolvedStage = resolve(stageDir);
  await assertPathKind(resolvedStage, "dir", "installer stage directory");

  for (const relative of [RUST_INSTALLER_EXE_NAME, ...REQUIRED_ROOT_FILES, ...REQUIRED_BRAND_FILES]) {
    await assertPathKind(join(resolvedStage, relative), "file", `staged installer payload file (${relative})`);
  }
  for (const relative of REQUIRED_ROOT_DIRS) {
    await assertPathKind(join(resolvedStage, relative), "dir", `staged installer payload directory (${relative})`);
  }

  const manifestPath = join(resolvedStage, "harness-manifest.json");
  let manifest: unknown;
  try {
    manifest = JSON.parse(await readFile(manifestPath, "utf8")) as unknown;
  } catch (error) {
    throw new Error(
      `Staged harness-manifest.json is not valid JSON: ${error instanceof Error ? error.message : String(error)}`,
    );
  }
  if (!manifest || typeof manifest !== "object" || Array.isArray(manifest)) {
    throw new Error("Staged harness-manifest.json must be a JSON object.");
  }

  const rootEntries = (await readdir(resolvedStage)).sort();
  if (JSON.stringify(rootEntries) !== JSON.stringify(ALLOWED_STAGE_ROOT_ENTRIES)) {
    throw new Error(
      `Staged installer root entries do not match the allowlist. Found: ${rootEntries.join(", ")}`,
    );
  }

  const brandEntries = (await readdir(join(resolvedStage, "brand"))).sort();
  if (JSON.stringify(brandEntries) !== JSON.stringify(["windows"])) {
    throw new Error(`Staged brand directory contains unexpected entries: ${brandEntries.join(", ")}`);
  }

  const brandWindowsEntries = (await readdir(join(resolvedStage, "brand", "windows"))).sort();
  if (JSON.stringify(brandWindowsEntries) !== JSON.stringify(ALLOWED_BRAND_WINDOWS_ENTRIES)) {
    throw new Error(
      `Staged brand/windows directory does not match the allowlist. Found: ${brandWindowsEntries.join(", ")}`,
    );
  }
}

function isPathInsideDirectory(candidate: string, directory: string): boolean {
  const normalize = (value: string): string =>
    process.platform === "win32" ? value.toLowerCase() : value;
  const normalizedCandidate = normalize(candidate);
  const normalizedDirectory = normalize(directory);
  const prefix = normalizedDirectory.endsWith(sep) ? normalizedDirectory : `${normalizedDirectory}${sep}`;
  return normalizedCandidate === normalizedDirectory || normalizedCandidate.startsWith(prefix);
}

export async function stageRustWindowsInstaller(options: StageRustWindowsInstallerOptions): Promise<string> {
  const rootDir = resolve(options.rootDir ?? process.cwd());
  const sourceBinary = resolve(rootDir, options.binaryPath);
  const stageDir = options.stageDir
    ? resolve(rootDir, options.stageDir)
    : resolve(rootDir, RUST_INSTALLER_STAGE_DIR);

  await assertPathKind(sourceBinary, "file", "Rust Windows executable");
  if (isPathInsideDirectory(sourceBinary, stageDir)) {
    throw new Error(`Source binary cannot reside inside stage directory: ${sourceBinary}`);
  }

  for (const relative of [...REQUIRED_ROOT_FILES, ...REQUIRED_BRAND_FILES]) {
    await assertPathKind(resolve(rootDir, relative), "file", `installer payload file (${relative})`);
  }
  for (const relative of REQUIRED_ROOT_DIRS) {
    await assertPathKind(resolve(rootDir, relative), "dir", `installer payload directory (${relative})`);
  }

  await rm(stageDir, { recursive: true, force: true });
  await mkdir(stageDir, { recursive: true });

  await cp(sourceBinary, join(stageDir, RUST_INSTALLER_EXE_NAME), { force: true });
  for (const relative of REQUIRED_ROOT_FILES) {
    await cp(resolve(rootDir, relative), join(stageDir, relative), { force: true });
  }
  for (const relative of REQUIRED_ROOT_DIRS) {
    await cp(resolve(rootDir, relative), join(stageDir, relative), { recursive: true, force: true });
  }
  for (const relative of REQUIRED_BRAND_FILES) {
    const dest = join(stageDir, relative);
    await mkdir(dirname(dest), { recursive: true });
    await cp(resolve(rootDir, relative), dest, { force: true });
  }

  await assertRustInstallerPayload(stageDir);
  return stageDir;
}

export function parseBuildRustInstallerArgs(argv: string[]): BuildRustInstallerOptions {
  let version = DEFAULT_RUST_RC_VERSION;
  let profile: "release" | "debug" = "release";
  let binary: string | undefined;
  let outDir = DEFAULT_RUST_INSTALLER_OUT_DIR;
  let smoke = false;
  let help = false;

  const takeValue = (flag: string, inlineValue: string | undefined, index: number): { value: string; nextIndex: number } => {
    if (inlineValue !== undefined) {
      if (!inlineValue) throw new Error(`${flag} requires a value.`);
      return { value: inlineValue, nextIndex: index };
    }
    const next = argv[index + 1];
    if (!next || next.startsWith("-")) {
      throw new Error(`${flag} requires a value.`);
    }
    return { value: next, nextIndex: index + 1 };
  };

  for (let i = 0; i < argv.length; i += 1) {
    const token = argv[i];
    if (token === "-h" || token === "--help") {
      help = true;
      continue;
    }
    if (token === "--smoke") {
      smoke = true;
      continue;
    }
    const eqIndex = token.indexOf("=");
    const flag = eqIndex >= 0 ? token.slice(0, eqIndex) : token;
    const inlineValue = eqIndex >= 0 ? token.slice(eqIndex + 1) : undefined;

    if (flag === "--version") {
      const parsed = takeValue(flag, inlineValue, i);
      rustInstallerFilename(parsed.value);
      version = parsed.value.trim();
      i = parsed.nextIndex;
      continue;
    }
    if (flag === "--profile") {
      const parsed = takeValue(flag, inlineValue, i);
      if (parsed.value !== "release" && parsed.value !== "debug") {
        throw new Error(`Invalid --profile value '${parsed.value}'. Expected 'release' or 'debug'.`);
      }
      profile = parsed.value;
      i = parsed.nextIndex;
      continue;
    }
    if (flag === "--binary") {
      const parsed = takeValue(flag, inlineValue, i);
      binary = parsed.value;
      i = parsed.nextIndex;
      continue;
    }
    if (flag === "--out-dir") {
      const parsed = takeValue(flag, inlineValue, i);
      outDir = parsed.value;
      i = parsed.nextIndex;
      continue;
    }
    throw new Error(`Unknown option: ${token}`);
  }

  return { version, profile, binary, outDir, smoke, help };
}

export async function writeInstallerChecksum(installerPath: string, outDir: string): Promise<string> {
  const bytes = await readFile(installerPath);
  const digest = createHash("sha256").update(bytes).digest("hex");
  const checksumPath = join(resolve(outDir), "installer-checksum.sha256");
  await writeFile(checksumPath, `${digest}  ${basename(installerPath)}\n`, "utf8");
  return checksumPath;
}

async function run(command: string[], options?: { cwd?: string; env?: Record<string, string | undefined> }): Promise<void> {
  const child = Bun.spawn(command, {
    cwd: options?.cwd,
    env: options?.env,
    stdin: "inherit",
    stdout: "inherit",
    stderr: "inherit",
  });
  const exitCode = await child.exited;
  if (exitCode !== 0) {
    throw new Error(`${command[0]} failed with exit code ${exitCode}.`);
  }
}

async function findInnoCompiler(): Promise<string> {
  for (const candidate of innoCompilerCandidates()) {
    if (await access(candidate).then(() => true).catch(() => false)) {
      return candidate;
    }
  }
  throw new Error("Inno Setup 6 compiler not found. Install it or set INNO_SETUP_COMPILER to ISCC.exe.");
}

export function resolveCargoBinaryPath(
  rootDir: string,
  profile: RustInstallerProfile,
  env: NodeJS.ProcessEnv = process.env,
): string {
  const trimmedTargetDir = env.CARGO_TARGET_DIR?.trim();
  const targetDir = trimmedTargetDir ? resolve(rootDir, trimmedTargetDir) : resolve(rootDir, "target");
  const targetTriple = env.CARGO_BUILD_TARGET?.trim();
  return targetTriple
    ? join(targetDir, targetTriple, profile, RUST_INSTALLER_EXE_NAME)
    : join(targetDir, profile, RUST_INSTALLER_EXE_NAME);
}

async function buildOrResolveBinary(rootDir: string, options: BuildRustInstallerOptions): Promise<string> {
  if (options.binary) {
    const resolved = resolve(options.binary);
    await assertPathKind(resolved, "file", "prebuilt Rust Windows executable");
    return resolved;
  }

  const cargoArgs = ["build", "--locked"];
  if (options.profile === "release") {
    cargoArgs.push("--release");
  }
  cargoArgs.push("-p", "vesicle-cli", "--bin", "prism-vesicle");

  await run(["cargo", ...cargoArgs], {
    cwd: rootDir,
    env: { ...process.env, VESICLE_PRODUCT_VERSION: options.version },
  });

  const builtBinary = resolveCargoBinaryPath(rootDir, options.profile);
  await assertPathKind(builtBinary, "file", "built Rust Windows executable");
  return builtBinary;
}

async function main(): Promise<void> {
  const options = parseBuildRustInstallerArgs(process.argv.slice(2));
  if (options.help) {
    console.log(USAGE);
    return;
  }
  if (process.platform !== "win32") {
    throw new Error(
      "Building the native Windows Rust RC installer requires native Windows (win32). " +
        "On Linux/WSL, verify its contract with: bun test tests/contract/release/rust-rc-installer.test.ts",
    );
  }

  const rootDir = process.cwd();
  const powershell = Bun.which("pwsh") ?? "powershell.exe";
  const binaryPath = await buildOrResolveBinary(rootDir, options);
  const stageDir = await stageRustWindowsInstaller({ rootDir, binaryPath });
  const stagedExe = join(stageDir, RUST_INSTALLER_EXE_NAME);
  const canonicalIcon = resolve(rootDir, "brand/windows/prism-vesicle.ico");
  const brandVerifier = resolve(rootDir, "scripts/check/check-windows-brand.ps1");

  await run([
    powershell,
    "-NoLogo",
    "-NoProfile",
    "-File",
    brandVerifier,
    "-CanonicalIcon",
    canonicalIcon,
    "-Executable",
    stagedExe,
    "-ExpectedVersion",
    options.version,
  ]);

  const outDir = resolve(rootDir, options.outDir);
  await mkdir(outDir, { recursive: true });
  const installerPath = join(outDir, rustInstallerFilename(options.version));
  const checksumPath = join(outDir, "installer-checksum.sha256");
  await Promise.all([rm(installerPath, { force: true }), rm(checksumPath, { force: true })]);

  const compiler = await findInnoCompiler();
  await run([
    compiler,
    "/Qp",
    `/DAppVersion=${options.version}`,
    `/DFileVersion=${numericFileVersion(options.version)}`,
    `/DSourceRoot=${stageDir}`,
    `/DOutputDir=${outDir}`,
    resolve(rootDir, "installer/PrismVesicle.iss"),
  ]);

  await assertPathKind(installerPath, "file", "compiled Windows installer");

  await run([
    powershell,
    "-NoLogo",
    "-NoProfile",
    "-File",
    brandVerifier,
    "-CanonicalIcon",
    canonicalIcon,
    "-Executable",
    stagedExe,
    "-Installer",
    installerPath,
    "-ExpectedVersion",
    options.version,
  ]);

  await writeInstallerChecksum(installerPath, outDir);
  console.log(`Built Windows Rust RC installer: ${installerPath}`);
  console.log(`Wrote SHA-256 checksum: ${checksumPath}`);

  if (options.smoke) {
    await run([
      powershell,
      "-NoLogo",
      "-NoProfile",
      "-File",
      resolve(rootDir, "scripts/smoke/smoke-windows-installer.ps1"),
      "-InstallerPath",
      installerPath,
      "-CanonicalIcon",
      canonicalIcon,
      "-ExpectedVersion",
      options.version,
    ]);
  }
}

if (import.meta.main) {
  main().catch((error) => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exit(1);
  });
}

export { numericFileVersion } from "./windows-version";
