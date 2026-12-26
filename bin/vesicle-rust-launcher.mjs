#!/usr/bin/env node
import { spawn } from "node:child_process";
import { existsSync, readdirSync, realpathSync, statSync } from "node:fs";
import { constants as osConstants } from "node:os";
import { basename, dirname, join, resolve } from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

export const SUPPORTED_PLATFORMS = Object.freeze([
  Object.freeze({
    key: "linux-x64",
    platform: "linux",
    architecture: "x64",
    libc: "glibc",
    optionalPackage: "@3akhp/prism-vesicle-linux-x64",
    evidenceTier: "ci-native-verified",
  }),
  Object.freeze({
    key: "linux-arm64",
    platform: "linux",
    architecture: "arm64",
    libc: "glibc",
    optionalPackage: "@3akhp/prism-vesicle-linux-arm64",
    evidenceTier: "declared-target",
  }),
  Object.freeze({
    key: "linux-x64-musl",
    platform: "linux",
    architecture: "x64",
    libc: "musl",
    optionalPackage: "@3akhp/prism-vesicle-linux-x64-musl",
    evidenceTier: "declared-target",
  }),
  Object.freeze({
    key: "linux-arm64-musl",
    platform: "linux",
    architecture: "arm64",
    libc: "musl",
    optionalPackage: "@3akhp/prism-vesicle-linux-arm64-musl",
    evidenceTier: "declared-target",
  }),
  Object.freeze({
    key: "darwin-x64",
    platform: "darwin",
    architecture: "x64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-darwin-x64",
    evidenceTier: "declared-target",
  }),
  Object.freeze({
    key: "darwin-arm64",
    platform: "darwin",
    architecture: "arm64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-darwin-arm64",
    evidenceTier: "declared-target",
  }),
  Object.freeze({
    key: "win32-x64",
    platform: "win32",
    architecture: "x64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-win32-x64",
    evidenceTier: "ci-native-verified",
  }),
  Object.freeze({
    key: "win32-arm64",
    platform: "win32",
    architecture: "arm64",
    libc: null,
    optionalPackage: "@3akhp/prism-vesicle-win32-arm64",
    evidenceTier: "declared-target",
  }),
]);

export const SUPPORTED_PLATFORM_KEYS = Object.freeze(SUPPORTED_PLATFORMS.map((entry) => entry.key));

const SUPPORTED_PLATFORM_MAP = new Map(SUPPORTED_PLATFORMS.map((entry) => [entry.key, entry]));
const SAFE_PLATFORM_KEY_PATTERN = /^[a-z0-9]+-[a-z0-9]+(?:-[a-z0-9]+)?$/;
const RELEASES_URL = "https://github.com/3aKHP/prism-vesicle/releases";

export function detectLinuxLibc(proc = process) {
  try {
    const report = typeof proc.report?.getReport === "function" ? proc.report.getReport() : null;
    const glibcVersion = report?.header?.glibcVersionRuntime;
    if (typeof glibcVersion === "string" && glibcVersion.trim().length > 0) {
      return "glibc";
    }
  } catch {
    // Fall through to filesystem probe when Node diagnostic report is unavailable.
  }

  try {
    if (existsSync("/etc/alpine-release")) {
      return "musl";
    }
    const libEntries = readdirSync("/lib");
    if (libEntries.some((entry) => entry.startsWith("ld-musl-"))) {
      return "musl";
    }
  } catch {
    // Default to glibc on standard Linux hosts when /lib cannot be inspected.
  }
  return "glibc";
}

export function computePlatformKey(options = {}) {
  const env = options.env ?? process.env;
  const overrideRaw =
    typeof options.platformKey === "string"
      ? options.platformKey.trim()
      : typeof env?.VESICLE_LAUNCHER_PLATFORM === "string"
        ? env.VESICLE_LAUNCHER_PLATFORM.trim()
        : "";

  if (overrideRaw.length > 0) {
    return overrideRaw;
  }

  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  if (platform === "linux") {
    const libc = options.libc ?? detectLinuxLibc();
    if (libc === "musl") {
      return `linux-${arch}-musl`;
    }
  }
  return `${platform}-${arch}`;
}

function defaultIsFile(candidatePath) {
  try {
    return statSync(candidatePath).isFile();
  } catch {
    return false;
  }
}

function formatActionableError({ reason, platformKey, platform, arch, optionalPackage }) {
  const supportedList = SUPPORTED_PLATFORM_KEYS.join(", ");
  if (reason === "unsupported-platform") {
    return [
      `Prism Vesicle: unsupported platform "${platformKey}" (detected ${platform}/${arch}).`,
      `Supported platform keys: ${supportedList}.`,
      `Download a standalone portable release from ${RELEASES_URL} or check proxy/offline installation docs.`,
    ].join("\n");
  }
  return [
    `Prism Vesicle: native binary for "${platformKey}" (${platform}/${arch}) was not found.`,
    `Expected optional package "${optionalPackage}" or a vendored binary inside the installed package.`,
    `Supported platform keys: ${supportedList}.`,
    `If you are behind a proxy or offline, configure npm proxy settings or use a standalone portable release from ${RELEASES_URL}.`,
  ].join("\n");
}

function canonicalizePath(targetPath) {
  const nativeRealpath = realpathSync.native ?? realpathSync;
  try {
    return nativeRealpath(targetPath);
  } catch {
    return resolve(targetPath);
  }
}

export function resolveNativeBinary(options = {}) {
  const packageRoot = options.packageRoot
    ? resolve(options.packageRoot)
    : resolve(dirname(canonicalizePath(fileURLToPath(import.meta.url))), "..");
  const platform = options.platform ?? process.platform;
  const arch = options.arch ?? process.arch;
  const env = options.env ?? process.env;
  const isFile = typeof options.isFile === "function" ? options.isFile : defaultIsFile;

  const platformKey = computePlatformKey({
    platform,
    arch,
    libc: options.libc,
    platformKey: options.platformKey,
    env,
  });

  // Never allow path separators or traversal tokens from an override to touch the filesystem.
  const spec = SAFE_PLATFORM_KEY_PATTERN.test(platformKey)
    ? SUPPORTED_PLATFORM_MAP.get(platformKey)
    : undefined;

  if (!spec) {
    return {
      ok: false,
      reason: "unsupported-platform",
      platformKey,
      packageRoot,
      searchedPaths: [],
      message: formatActionableError({
        reason: "unsupported-platform",
        platformKey,
        platform,
        arch,
      }),
    };
  }

  const binaryName = spec.platform === "win32" ? "prism-vesicle.exe" : "prism-vesicle";
  const optionalSubpath = join("@3akhp", `prism-vesicle-${spec.key}`, "bin", binaryName);

  const candidates = [
    {
      source: "optional-package",
      path: join(packageRoot, "node_modules", optionalSubpath),
    },
  ];

  // npm commonly hoists optionalDependencies beside the package inside node_modules/.
  if (basename(dirname(packageRoot)) === "node_modules") {
    candidates.push({
      source: "optional-package",
      path: join(dirname(packageRoot), optionalSubpath),
    });
  }

  candidates.push({
    source: "vendored",
    path: join(packageRoot, "vendor", spec.key, binaryName),
  });

  const searchedPaths = [];
  for (const candidate of candidates) {
    searchedPaths.push(candidate.path);
    if (isFile(candidate.path)) {
      return {
        ok: true,
        platformKey: spec.key,
        source: candidate.source,
        binaryPath: candidate.path,
        packageRoot,
        searchedPaths,
      };
    }
  }

  return {
    ok: false,
    reason: "binary-missing",
    platformKey: spec.key,
    packageRoot,
    searchedPaths,
    message: formatActionableError({
      reason: "binary-missing",
      platformKey: spec.key,
      platform,
      arch,
      optionalPackage: spec.optionalPackage,
    }),
  };
}

function isExecutedDirectly() {
  const entryArg = process.argv[1];
  if (!entryArg) {
    return false;
  }
  const entryPath = canonicalizePath(entryArg);
  const modulePath = canonicalizePath(fileURLToPath(import.meta.url));
  if (process.platform === "win32") {
    return entryPath.toLowerCase() === modulePath.toLowerCase();
  }
  return entryPath === modulePath;
}

function exitCodeForSignal(signal) {
  const signalNumber = osConstants.signals?.[signal];
  return typeof signalNumber === "number" ? 128 + signalNumber : 1;
}

function runCli() {
  const resolved = resolveNativeBinary();
  if (!resolved.ok) {
    process.stderr.write(`${resolved.message}\n`);
    process.exit(1);
  }

  const childEnv = { ...process.env };
  if (!process.env.VESICLE_BUNDLE_DIR) {
    childEnv.VESICLE_BUNDLE_DIR = resolved.packageRoot;
  }
  if (!process.env.VESICLE_HOST_ASSETS_DIR) {
    childEnv.VESICLE_HOST_ASSETS_DIR = join(resolved.packageRoot, "host-assets");
  }

  const child = spawn(resolved.binaryPath, process.argv.slice(2), {
    stdio: "inherit",
    env: childEnv,
    shell: false,
  });

  const forwardSignal = (signal) => {
    try {
      child.kill(signal);
    } catch {
      // Ignore ESRCH if the child already exited.
    }
  };
  const onSigInt = () => forwardSignal("SIGINT");
  const onSigTerm = () => forwardSignal("SIGTERM");
  process.on("SIGINT", onSigInt);
  process.on("SIGTERM", onSigTerm);

  child.on("error", (error) => {
    process.off("SIGINT", onSigInt);
    process.off("SIGTERM", onSigTerm);
    const code = error && typeof error === "object" && "code" in error ? String(error.code) : "SPAWN_ERROR";
    process.stderr.write(
      `Prism Vesicle: failed to launch native binary for "${resolved.platformKey}" (${code}).\n`,
    );
    process.exit(1);
  });

  child.on("exit", (code, signal) => {
    process.off("SIGINT", onSigInt);
    process.off("SIGTERM", onSigTerm);
    if (typeof code === "number") {
      process.exit(code);
    }
    if (signal) {
      process.exit(exitCodeForSignal(signal));
    }
    process.exit(1);
  });
}

if (isExecutedDirectly()) {
  runCli();
}
