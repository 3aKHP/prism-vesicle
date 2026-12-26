import { createHash } from "node:crypto";
import { chmod, copyFile, cp, mkdir, readdir, readFile, rm, stat, writeFile } from "node:fs/promises";
import { join, relative, resolve } from "node:path";

export type BuildProfile = "release" | "debug";

export interface BuildArtifactRecord {
  path: string;
  sha256: string;
  bytes: number;
}

export interface BuildManifest {
  version: string;
  sourceSha: string;
  platform: string;
  arch: string;
  profile: BuildProfile;
  artifacts: BuildArtifactRecord[];
}

export interface StagePortableOptions {
  repoRoot?: string;
  binaryPath: string;
  outDir: string;
  platform?: NodeJS.Platform;
  arch?: string;
}

export interface StagedPortableResult {
  portableDir: string;
  portableDirName: string;
  binaryName: string;
  stagedBinaryPath: string;
  stagedManifestPath: string;
  files: string[];
}

export interface BuildRustReleaseOptions {
  repoRoot?: string;
  version: string;
  profile: BuildProfile;
  outDir: string;
  binaryPath?: string;
  platform?: NodeJS.Platform;
  arch?: string;
}

export interface BuildRustReleaseResult {
  outDir: string;
  portableDir: string;
  stagedBinaryPath: string;
  assetsZipPath: string;
  checksumsPath: string;
  manifestPath: string;
  manifest: BuildManifest;
}

export const DEFAULT_RC_VERSION = "2.0.0-rc.1";
export const RUNTIME_ASSET_ALLOWLIST = ["assets", "host-assets", "harness-manifest.json"] as const;
export const PORTABLE_TOP_LEVEL_SHARED = ["assets", "host-assets", "harness-manifest.json", "LICENSE"] as const;

const STRICT_SEMVER_PATTERN =
  /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9]\d*|\d*[A-Za-z-][0-9A-Za-z-]*))*)?$/;

const FORBIDDEN_TOP_LEVEL_SEGMENT = /^(?:src|rust|tests|scripts|dev|dist|target|\.github)(?:\/|$)/;
const FORBIDDEN_ANY_DEPTH_SEGMENT =
  /(?:^|\/)(?:node_modules|\.vesicle|\.env(?:\.[^/]+)?|\.git)(?:\/|$)|\.references-(?:staging|old)-\d+/;

export function getRepoRoot(): string {
  return resolve(import.meta.dir, "..", "..");
}

export function validateSemver(version: string): string {
  if (!STRICT_SEMVER_PATTERN.test(version)) {
    throw new Error(
      `Invalid semver version "${version}". Expected strict X.Y.Z or X.Y.Z-prerelease (for example 2.0.0-rc.1).`,
    );
  }
  return version;
}

export function binaryFileNameForPlatform(platform: NodeJS.Platform = process.platform): string {
  return platform === "win32" ? "prism-vesicle.exe" : "prism-vesicle";
}

export function normalizePosixPath(value: string): string {
  return value.replaceAll("\\", "/");
}

export function assertPortableEntryAllowlist(relativePaths: string[], binaryName: string): void {
  const allowedTopLevel = new Set<string>([...PORTABLE_TOP_LEVEL_SHARED, binaryName]);
  const unexpectedTopLevel: string[] = [];
  const forbidden: string[] = [];

  for (const rawPath of relativePaths) {
    const posixPath = normalizePosixPath(rawPath).replace(/^\.\/+/, "");
    const topLevel = posixPath.split("/")[0] ?? "";
    if (!allowedTopLevel.has(topLevel)) {
      unexpectedTopLevel.push(posixPath);
    }
    if (FORBIDDEN_TOP_LEVEL_SEGMENT.test(posixPath) || FORBIDDEN_ANY_DEPTH_SEGMENT.test(posixPath)) {
      forbidden.push(posixPath);
    }
  }

  if (forbidden.length > 0) {
    throw new Error(`Staged portable release contains forbidden development/secret paths: ${forbidden.join(", ")}`);
  }
  if (unexpectedTopLevel.length > 0) {
    throw new Error(`Staged portable release contains non-allowlisted paths: ${unexpectedTopLevel.join(", ")}`);
  }

  const normalizedSet = new Set(relativePaths.map((entry) => normalizePosixPath(entry)));
  for (const required of [binaryName, "harness-manifest.json", "LICENSE"]) {
    if (!normalizedSet.has(required)) {
      throw new Error(`Staged portable release is missing required file: ${required}`);
    }
  }
  for (const requiredPrefix of ["assets/", "host-assets/"]) {
    if (!relativePaths.some((entry) => normalizePosixPath(entry).startsWith(requiredPrefix))) {
      throw new Error(`Staged portable release is missing required directory contents: ${requiredPrefix}`);
    }
  }
}

export async function collectRelativeFiles(rootDir: string, currentDir = rootDir): Promise<string[]> {
  const entries = await readdir(currentDir, { withFileTypes: true });
  const files: string[] = [];
  for (const entry of entries) {
    const fullPath = join(currentDir, entry.name);
    if (entry.isDirectory()) {
      files.push(...(await collectRelativeFiles(rootDir, fullPath)));
    } else {
      files.push(normalizePosixPath(relative(rootDir, fullPath)));
    }
  }
  return files.sort();
}

export async function sha256File(filePath: string): Promise<{ sha256: string; bytes: number }> {
  const content = await readFile(filePath);
  const sha256 = createHash("sha256").update(content).digest("hex");
  return { sha256, bytes: content.byteLength };
}

export async function resolveCargoBinaryPath(
  repoRoot: string,
  profile: BuildProfile,
  platform: NodeJS.Platform = process.platform,
): Promise<string> {
  const targetDir = process.env.CARGO_TARGET_DIR?.trim()
    ? resolve(process.env.CARGO_TARGET_DIR.trim())
    : join(repoRoot, "target");
  return join(targetDir, profile, binaryFileNameForPlatform(platform));
}

export async function buildCargoProductBinary(options: {
  repoRoot: string;
  version: string;
  profile: BuildProfile;
  platform?: NodeJS.Platform;
}): Promise<string> {
  const version = validateSemver(options.version);
  const command = ["cargo", "build", "--locked"];
  if (options.profile === "release") {
    command.push("--release");
  }
  command.push("-p", "vesicle-cli", "--bin", "prism-vesicle");

  const child = Bun.spawn(command, {
    cwd: options.repoRoot,
    env: {
      ...process.env,
      VESICLE_PRODUCT_VERSION: version,
    },
    stdin: "ignore",
    stdout: "inherit",
    stderr: "inherit",
  });
  const exitCode = await child.exited;
  if (exitCode !== 0) {
    throw new Error(`Cargo product binary build failed (exit ${exitCode}).`);
  }

  const binaryPath = await resolveCargoBinaryPath(options.repoRoot, options.profile, options.platform);
  const info = await stat(binaryPath).catch(() => null);
  if (!info?.isFile()) {
    throw new Error(`Expected built product binary was not found at ${binaryPath}.`);
  }
  return binaryPath;
}

export async function stagePortableRelease(options: StagePortableOptions): Promise<StagedPortableResult> {
  const repoRoot = resolve(options.repoRoot ?? getRepoRoot());
  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  const binaryName = binaryFileNameForPlatform(platform);
  const portableDirName = `portable-${platform}-${arch}`;
  const outDir = resolve(options.outDir);
  const portableDir = join(outDir, portableDirName);

  const binaryStat = await stat(options.binaryPath).catch(() => null);
  if (!binaryStat?.isFile()) {
    throw new Error(`Product binary not found at ${options.binaryPath}.`);
  }

  await mkdir(outDir, { recursive: true });
  await rm(portableDir, { recursive: true, force: true });
  await mkdir(portableDir, { recursive: true });

  const stagedBinaryPath = join(portableDir, binaryName);
  const stagedManifestPath = join(portableDir, "harness-manifest.json");

  await copyFile(options.binaryPath, stagedBinaryPath);
  if (platform !== "win32") {
    await chmod(stagedBinaryPath, 0o755);
  }
  await copyFile(join(repoRoot, "harness-manifest.json"), stagedManifestPath);
  await copyFile(join(repoRoot, "LICENSE"), join(portableDir, "LICENSE"));
  await cp(join(repoRoot, "assets"), join(portableDir, "assets"), { recursive: true });
  await cp(join(repoRoot, "host-assets"), join(portableDir, "host-assets"), { recursive: true });

  const files = await collectRelativeFiles(portableDir);
  assertPortableEntryAllowlist(files, binaryName);

  return {
    portableDir,
    portableDirName,
    binaryName,
    stagedBinaryPath,
    stagedManifestPath,
    files,
  };
}

function escapePowerShellLiteral(value: string): string {
  return value.replaceAll("'", "''");
}

async function resolveWindowsPowerShell(): Promise<string> {
  for (const candidate of ["pwsh", "powershell"]) {
    if (Bun.which(candidate)) {
      return candidate;
    }
  }
  return "powershell";
}

export async function createAssetsZip(options: { repoRoot: string; outPath: string }): Promise<void> {
  const repoRoot = resolve(options.repoRoot);
  const outPath = resolve(options.outPath);
  await rm(outPath, { force: true });

  const command =
    process.platform === "win32"
      ? [
          await resolveWindowsPowerShell(),
          "-NoLogo",
          "-NoProfile",
          "-Command",
          `Compress-Archive -Path ${RUNTIME_ASSET_ALLOWLIST.map((item) => `'${escapePowerShellLiteral(item)}'`).join(",")} -DestinationPath '${escapePowerShellLiteral(outPath)}' -Force`,
        ]
      : ["zip", "-X", "-q", "-r", outPath, ...RUNTIME_ASSET_ALLOWLIST];

  const child = Bun.spawn(command, {
    cwd: repoRoot,
    stdin: "ignore",
    stdout: "inherit",
    stderr: "inherit",
  });
  const exitCode = await child.exited;
  if (exitCode !== 0) {
    throw new Error(`Assets zip creation failed (exit ${exitCode}).`);
  }
  const info = await stat(outPath).catch(() => null);
  if (!info?.isFile()) {
    throw new Error(`Expected assets zip was not created at ${outPath}.`);
  }
}

async function readGitHeadSha(repoRoot: string): Promise<string> {
  try {
    const child = Bun.spawn(["git", "rev-parse", "HEAD"], {
      cwd: repoRoot,
      stdin: "ignore",
      stdout: "pipe",
      stderr: "ignore",
    });
    const [stdout, exitCode] = await Promise.all([new Response(child.stdout).text(), child.exited]);
    if (exitCode === 0 && /^[0-9a-f]{7,40}$/i.test(stdout.trim())) {
      return stdout.trim();
    }
  } catch {
    // Fall back to "unknown" when building outside a Git worktree.
  }
  return "unknown";
}

export async function buildRustRelease(options: BuildRustReleaseOptions): Promise<BuildRustReleaseResult> {
  const repoRoot = resolve(options.repoRoot ?? getRepoRoot());
  const version = validateSemver(options.version);
  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  const outDir = resolve(options.outDir);

  const binaryPath = options.binaryPath
    ? resolve(options.binaryPath)
    : await buildCargoProductBinary({ repoRoot, version, profile: options.profile, platform });

  const staged = await stagePortableRelease({
    repoRoot,
    binaryPath,
    outDir,
    platform,
    arch,
  });

  const assetsZipName = `prism-vesicle-assets-${version}.zip`;
  const assetsZipPath = join(outDir, assetsZipName);
  await createAssetsZip({ repoRoot, outPath: assetsZipPath });

  const artifactTargets = [
    staged.stagedBinaryPath,
    assetsZipPath,
    staged.stagedManifestPath,
  ];
  const artifacts: BuildArtifactRecord[] = [];
  for (const targetPath of artifactTargets) {
    const { sha256, bytes } = await sha256File(targetPath);
    artifacts.push({
      path: normalizePosixPath(relative(outDir, targetPath)),
      sha256,
      bytes,
    });
  }

  const checksumsPath = join(outDir, "checksums.txt");
  const checksumLines = artifacts.map((item) => `${item.sha256}  ${item.path}`).join("\n");
  await writeFile(checksumsPath, `${checksumLines}\n`, "utf8");

  const manifest: BuildManifest = {
    version,
    sourceSha: await readGitHeadSha(repoRoot),
    platform,
    arch,
    profile: options.profile,
    artifacts,
  };
  const manifestPath = join(outDir, "build-manifest.json");
  await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");

  return {
    outDir,
    portableDir: staged.portableDir,
    stagedBinaryPath: staged.stagedBinaryPath,
    assetsZipPath,
    checksumsPath,
    manifestPath,
    manifest,
  };
}

function parseCliArgs(argv: string[]): { version: string; profile: BuildProfile; outDir: string } {
  let version = DEFAULT_RC_VERSION;
  let profile: BuildProfile = "release";
  let outDir = join(getRepoRoot(), "dist", "rust-rc");

  for (let index = 0; index < argv.length; index += 1) {
    const token = argv[index];
    if (token === "--version") {
      const value = argv[index + 1];
      if (!value) throw new Error("--version requires a semver value.");
      version = value;
      index += 1;
    } else if (token === "--profile") {
      const value = argv[index + 1];
      if (value !== "release" && value !== "debug") {
        throw new Error(`--profile must be "release" or "debug", got "${value ?? ""}".`);
      }
      profile = value;
      index += 1;
    } else if (token === "--out-dir") {
      const value = argv[index + 1];
      if (!value) throw new Error("--out-dir requires a directory path.");
      outDir = resolve(value);
      index += 1;
    } else if (token === "--help" || token === "-h") {
      console.log(
        "Usage: bun run scripts/build/build-rust-release.ts [--version <semver>] [--profile release|debug] [--out-dir <path>]",
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${token}`);
    }
  }

  return { version: validateSemver(version), profile, outDir };
}

if (import.meta.main) {
  const args = parseCliArgs(process.argv.slice(2));
  const result = await buildRustRelease(args);
  console.log(
    JSON.stringify(
      {
        version: result.manifest.version,
        profile: result.manifest.profile,
        portableDir: result.portableDir,
        assetsZip: result.assetsZipPath,
        checksums: result.checksumsPath,
        buildManifest: result.manifestPath,
        artifacts: result.manifest.artifacts,
      },
      null,
      2,
    ),
  );
}
