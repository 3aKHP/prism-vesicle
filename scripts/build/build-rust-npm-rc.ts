import { existsSync, readdirSync } from "node:fs";
import { chmod, copyFile, cp, mkdir, rm, stat, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import {
  DEFAULT_RC_VERSION,
  getRepoRoot,
  normalizePosixPath,
  sha256File,
  validateSemver,
} from "./build-rust-release.ts";

export type PlatformEvidenceTier = "ci-native-verified" | "declared-target";

export interface NpmRcPlatformSpec {
  key: string;
  platform: "linux" | "darwin" | "win32";
  architecture: "x64" | "arm64";
  libc: "glibc" | "musl" | null;
  optionalPackage: string;
  evidenceTier: PlatformEvidenceTier;
  evidenceSummary: string;
}

export const NPM_RC_PLATFORMS: readonly NpmRcPlatformSpec[] = [
  {
    key: "linux-x64",
    platform: "linux",
    architecture: "x64",
    libc: "glibc",
    optionalPackage: "@3akhp/prism-vesicle-linux-x64",
    evidenceTier: "ci-native-verified",
    evidenceSummary: "native CI consumer verified",
  },
  {
    key: "linux-arm64",
    platform: "linux",
    architecture: "arm64",
    libc: "glibc",
    optionalPackage: "@3akhp/prism-vesicle-linux-arm64",
    evidenceTier: "declared-target",
    evidenceSummary: "declared target; no native CI execution evidence yet",
  },
  {
    key: "linux-x64-musl",
    platform: "linux",
    architecture: "x64",
    libc: "musl",
    optionalPackage: "@3akhp/prism-vesicle-linux-x64-musl",
    evidenceTier: "declared-target",
    evidenceSummary: "declared target; no native CI execution evidence yet",
  },
  {
    key: "linux-arm64-musl",
    platform: "linux",
    architecture: "arm64",
    libc: "musl",
    optionalPackage: "@3akhp/prism-vesicle-linux-arm64-musl",
    evidenceTier: "declared-target",
    evidenceSummary: "declared target; no native CI execution evidence yet",
  },
  {
    key: "darwin-x64",
    platform: "darwin",
    architecture: "x64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-darwin-x64",
    evidenceTier: "declared-target",
    evidenceSummary: "declared target; no native CI execution evidence yet",
  },
  {
    key: "darwin-arm64",
    platform: "darwin",
    architecture: "arm64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-darwin-arm64",
    evidenceTier: "declared-target",
    evidenceSummary: "declared target; no native CI execution evidence yet",
  },
  {
    key: "win32-x64",
    platform: "win32",
    architecture: "x64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-win32-x64",
    evidenceTier: "ci-native-verified",
    evidenceSummary: "native CI consumer verified",
  },
  {
    key: "win32-arm64",
    platform: "win32",
    architecture: "arm64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-win32-arm64",
    evidenceTier: "declared-target",
    evidenceSummary: "declared target; no native CI execution evidence yet",
  },
] as const;

export interface BuildRustNpmRcOptions {
  repoRoot?: string;
  version: string;
  binaryPath: string;
  outDir: string;
  platformKey?: string;
}

export interface BuildRustNpmRcResult {
  version: string;
  platformKey: string;
  packageDir: string;
  tarballPath: string;
  tarballName: string;
  sha256: string;
  bytes: number;
  fileCount: number;
}

type NpmPackJsonEntry = {
  filename?: string;
  files?: Array<{ path: string }>;
};

const NPM_TARBALL_EXACT_FILES = new Set([
  "package.json",
  "LICENSE",
  "README.md",
  "harness-manifest.json",
  "bin/vesicle.mjs",
]);

const FORBIDDEN_TARBALL_TOP_LEVEL = /^(?:src|dist|rust|tests|scripts|dev|target|\.github)(?:\/|$)/;
const FORBIDDEN_TARBALL_ANY_DEPTH =
  /(?:^|\/)(?:node_modules|\.vesicle|\.env(?:\.[^/]+)?|\.git)(?:\/|$)|\.references-(?:staging|old)-\d+/;

const REQUIRED_TARBALL_RUNTIME_FILES = [
  "package.json",
  "LICENSE",
  "README.md",
  "bin/vesicle.mjs",
  "harness-manifest.json",
  "assets/engines/etl.profile.yaml",
  "host-assets/prompts/shared/vesicle-base.md",
  "host-assets/skills/vesicle-docs/SKILL.md",
  "host-assets/skills/vesicle-docs/references/index.md",
  "host-assets/skills/novel-outline-v3/SKILL.md",
  "host-assets/skills/skillify/SKILL.md",
  "host-assets/skills/skillify/scripts/publish_skill.sh",
  "host-assets/skills/skillify/scripts/publish_skill.ps1",
  "host-assets/skills/update-config/SKILL.md",
  "host-assets/skills/update-config/scripts/update_config.sh",
  "host-assets/skills/update-config/scripts/update_config.ps1",
] as const;

const WINDOWS_META_CHARACTERS = /([()\][%!^"`<>&|;, *?])/g;

function detectHostLinuxLibc(): "glibc" | "musl" {
  try {
    const report = process.report?.getReport?.() as
      | { header?: { glibcVersionRuntime?: unknown } }
      | undefined;
    if (typeof report?.header?.glibcVersionRuntime === "string" && report.header.glibcVersionRuntime.length > 0) {
      return "glibc";
    }
  } catch {
    // Fall through to filesystem detection.
  }
  try {
    if (existsSync("/etc/alpine-release")) {
      return "musl";
    }
    if (readdirSync("/lib").some((entry) => entry.startsWith("ld-musl-"))) {
      return "musl";
    }
  } catch {
    // Default to glibc when /lib is unreadable.
  }
  return "glibc";
}

export function detectHostPlatformKey(): string {
  if (process.platform === "linux" && detectHostLinuxLibc() === "musl") {
    return `linux-${process.arch}-musl`;
  }
  return `${process.platform}-${process.arch}`;
}

export function resolvePlatformSpec(platformKey: string): NpmRcPlatformSpec {
  const spec = NPM_RC_PLATFORMS.find((entry) => entry.key === platformKey);
  if (!spec) {
    const supported = NPM_RC_PLATFORMS.map((entry) => entry.key).join(", ");
    throw new Error(`Unsupported npm RC platform key "${platformKey}". Supported keys: ${supported}.`);
  }
  return spec;
}

export function validateNpmTarballPaths(rawPaths: string[], platformKey: string): void {
  const spec = resolvePlatformSpec(platformKey);
  const binaryName = spec.platform === "win32" ? "prism-vesicle.exe" : "prism-vesicle";
  const expectedVendorBinary = `vendor/${spec.key}/${binaryName}`;

  const paths = rawPaths.map((entry) => normalizePosixPath(entry).replace(/^\.\/+/, ""));
  if (paths.length === 0) {
    throw new Error("npm RC tarball contains no files.");
  }

  const forbidden = paths.filter(
    (entry) => FORBIDDEN_TARBALL_TOP_LEVEL.test(entry) || FORBIDDEN_TARBALL_ANY_DEPTH.test(entry),
  );
  if (forbidden.length > 0) {
    throw new Error(`npm RC tarball contains forbidden paths: ${forbidden.join(", ")}`);
  }

  const unexpected = paths.filter(
    (entry) =>
      !NPM_TARBALL_EXACT_FILES.has(entry) &&
      !entry.startsWith("assets/") &&
      !entry.startsWith("host-assets/") &&
      entry !== expectedVendorBinary,
  );
  if (unexpected.length > 0) {
    throw new Error(`npm RC tarball contains non-allowlisted paths: ${unexpected.join(", ")}`);
  }

  const pathSet = new Set(paths);
  for (const required of [...REQUIRED_TARBALL_RUNTIME_FILES, expectedVendorBinary]) {
    if (!pathSet.has(required)) {
      throw new Error(`npm RC tarball is missing required runtime file: ${required}`);
    }
  }
}

export function buildRcPackageJson(version: string): Record<string, unknown> {
  const validatedVersion = validateSemver(version);
  return {
    name: "prism-vesicle",
    version: validatedVersion,
    description: "Open-source Agent Harness host and TUI for durable Prism Engine workflows.",
    private: false,
    license: "MIT",
    repository: {
      type: "git",
      url: "git+https://github.com/3aKHP/prism-vesicle.git",
    },
    homepage: "https://github.com/3aKHP/prism-vesicle#readme",
    bugs: {
      url: "https://github.com/3aKHP/prism-vesicle/issues",
    },
    type: "module",
    engines: {
      node: ">=20.0.0",
    },
    dependencies: {},
    bin: {
      vesicle: "./bin/vesicle.mjs",
    },
    files: [
      "bin/vesicle.mjs",
      "assets/",
      "host-assets/",
      "harness-manifest.json",
      "vendor/",
      "LICENSE",
      "README.md",
    ],
    vesiclePlatforms: NPM_RC_PLATFORMS.map((entry) => ({
      key: entry.key,
      platform: entry.platform,
      architecture: entry.architecture,
      libc: entry.libc,
      optionalPackage: entry.optionalPackage,
      evidenceTier: entry.evidenceTier,
      evidenceSummary: entry.evidenceSummary,
    })),
  };
}

function escapeWindowsCommand(value: string): string {
  return value.replace(WINDOWS_META_CHARACTERS, "^$1");
}

function escapeWindowsArgument(value: string): string {
  let escaped = value.replace(/(?=(\\+?)?)\1"/g, '$1$1\\"');
  escaped = escaped.replace(/(?=(\\+?)?)\1$/g, "$1$1");
  return `"${escaped}"`.replace(WINDOWS_META_CHARACTERS, "^$1");
}

function npmCommand(args: string[]): string[] {
  if (process.platform !== "win32") {
    return ["npm", ...args];
  }
  const shellCommand = [escapeWindowsCommand("npm"), ...args.map(escapeWindowsArgument)].join(" ");
  return [process.env.ComSpec ?? "cmd.exe", "/d", "/s", "/c", `"${shellCommand}"`];
}

export async function buildRustNpmRcPackage(options: BuildRustNpmRcOptions): Promise<BuildRustNpmRcResult> {
  const repoRoot = resolve(options.repoRoot ?? getRepoRoot());
  const version = validateSemver(options.version);
  const platformKey = options.platformKey ?? detectHostPlatformKey();
  const spec = resolvePlatformSpec(platformKey);
  const outDir = resolve(options.outDir);
  const packageDir = join(outDir, "pkg");
  const binaryPath = resolve(options.binaryPath);

  const binaryInfo = await stat(binaryPath).catch(() => null);
  if (!binaryInfo?.isFile()) {
    throw new Error(`Product binary not found at ${binaryPath}.`);
  }

  await mkdir(outDir, { recursive: true });
  await rm(packageDir, { recursive: true, force: true });
  await mkdir(join(packageDir, "bin"), { recursive: true });

  const binaryName = spec.platform === "win32" ? "prism-vesicle.exe" : "prism-vesicle";
  const vendorDir = join(packageDir, "vendor", spec.key);
  await mkdir(vendorDir, { recursive: true });

  const launcherTarget = join(packageDir, "bin", "vesicle.mjs");
  const vendoredBinaryTarget = join(vendorDir, binaryName);

  await writeFile(
    join(packageDir, "package.json"),
    `${JSON.stringify(buildRcPackageJson(version), null, 2)}\n`,
    "utf8",
  );
  await copyFile(join(repoRoot, "bin", "vesicle-rust-launcher.mjs"), launcherTarget);
  await copyFile(binaryPath, vendoredBinaryTarget);
  if (process.platform !== "win32") {
    await chmod(launcherTarget, 0o755);
    await chmod(vendoredBinaryTarget, 0o755);
  }
  await copyFile(join(repoRoot, "harness-manifest.json"), join(packageDir, "harness-manifest.json"));
  await copyFile(join(repoRoot, "LICENSE"), join(packageDir, "LICENSE"));
  await copyFile(join(repoRoot, "README.md"), join(packageDir, "README.md"));
  await cp(join(repoRoot, "assets"), join(packageDir, "assets"), { recursive: true });
  await cp(join(repoRoot, "host-assets"), join(packageDir, "host-assets"), { recursive: true });

  const child = Bun.spawn(npmCommand(["pack", "--json", "--pack-destination", outDir]), {
    cwd: packageDir,
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
    windowsVerbatimArguments: process.platform === "win32",
  });
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ]);
  if (exitCode !== 0) {
    throw new Error(`npm pack failed (exit ${exitCode}):\n${stderr}\n${stdout}`);
  }

  const parsed = JSON.parse(stdout) as NpmPackJsonEntry[];
  const packResult = parsed[0];
  if (!packResult?.filename || !packResult.files) {
    throw new Error(`npm pack --json returned unexpected output: ${stdout.slice(0, 500)}`);
  }

  const packedPaths = packResult.files.map((file) => file.path);
  const tarballPath = join(outDir, packResult.filename);
  try {
    validateNpmTarballPaths(packedPaths, spec.key);
  } catch (error) {
    await rm(tarballPath, { force: true }).catch(() => undefined);
    throw error;
  }

  const tarballInfo = await stat(tarballPath).catch(() => null);
  if (!tarballInfo?.isFile()) {
    throw new Error(`Expected npm RC tarball was not found at ${tarballPath}.`);
  }

  const { sha256, bytes } = await sha256File(tarballPath);
  return {
    version,
    platformKey: spec.key,
    packageDir,
    tarballPath,
    tarballName: packResult.filename,
    sha256,
    bytes,
    fileCount: packedPaths.length,
  };
}

function parseCliArgs(argv: string[]): {
  version: string;
  binaryPath: string;
  outDir: string;
  platformKey?: string;
} {
  let version = DEFAULT_RC_VERSION;
  let binaryPath = "";
  let outDir = join(getRepoRoot(), "dist", "rust-npm-rc");
  let platformKey: string | undefined;

  for (let index = 0; index < argv.length; index += 1) {
    const token = argv[index];
    if (token === "--version") {
      const value = argv[index + 1];
      if (!value) throw new Error("--version requires a semver value.");
      version = value;
      index += 1;
    } else if (token === "--binary") {
      const value = argv[index + 1];
      if (!value) throw new Error("--binary requires a file path.");
      binaryPath = resolve(value);
      index += 1;
    } else if (token === "--out-dir") {
      const value = argv[index + 1];
      if (!value) throw new Error("--out-dir requires a directory path.");
      outDir = resolve(value);
      index += 1;
    } else if (token === "--platform-key") {
      const value = argv[index + 1];
      if (!value) throw new Error("--platform-key requires a platform key.");
      platformKey = value;
      index += 1;
    } else if (token === "--help" || token === "-h") {
      console.log(
        "Usage: bun run scripts/build/build-rust-npm-rc.ts --binary <path> [--version <semver>] [--out-dir <path>] [--platform-key <key>]",
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${token}`);
    }
  }

  if (!binaryPath) {
    throw new Error("Missing required --binary <path> option.");
  }

  return {
    version: validateSemver(version),
    binaryPath,
    outDir,
    platformKey,
  };
}

if (import.meta.main) {
  const args = parseCliArgs(process.argv.slice(2));
  const result = await buildRustNpmRcPackage(args);
  console.log(JSON.stringify(result, null, 2));
}
