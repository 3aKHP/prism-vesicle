import { describe, expect, test } from "bun:test";
import { readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import {
  buildRcPackageJson,
  NPM_RC_PLATFORMS,
  validateNpmTarballPaths,
} from "../../../scripts/build/build-rust-npm-rc.ts";
import {
  assertPortableEntryAllowlist,
  validateSemver,
} from "../../../scripts/build/build-rust-release.ts";

interface LauncherPlatformSpec {
  key: string;
  platform: string;
  architecture: string;
  libc: string | null;
  optionalPackage: string;
  evidenceTier: string;
}

interface ResolveNativeBinaryOptions {
  packageRoot?: string;
  platform?: string;
  arch?: string;
  libc?: string;
  platformKey?: string;
  env?: Record<string, string | undefined>;
  isFile?: (candidatePath: string) => boolean;
}

type ResolveNativeBinaryResult =
  | {
      ok: true;
      platformKey: string;
      source: "optional-package" | "vendored";
      binaryPath: string;
      packageRoot: string;
      searchedPaths: string[];
    }
  | {
      ok: false;
      reason: "unsupported-platform" | "binary-missing";
      platformKey: string;
      packageRoot: string;
      searchedPaths: string[];
      message: string;
    };

interface LauncherModule {
  SUPPORTED_PLATFORMS: readonly LauncherPlatformSpec[];
  SUPPORTED_PLATFORM_KEYS: readonly string[];
  resolveNativeBinary(options?: ResolveNativeBinaryOptions): ResolveNativeBinaryResult;
}

interface CataloguePlatformEntry {
  platform: string;
  architecture: string;
  libc: string | null;
  currentEvidence: string;
}

interface PlatformsCatalogue {
  npm: CataloguePlatformEntry[];
}

const REPO_ROOT = resolve(import.meta.dir, "..", "..", "..");
const LAUNCHER_URL = pathToFileURL(join(REPO_ROOT, "bin", "vesicle-rust-launcher.mjs")).href;

async function loadLauncher(): Promise<LauncherModule> {
  return (await import(LAUNCHER_URL)) as LauncherModule;
}

function catalogueKey(entry: CataloguePlatformEntry): string {
  if (entry.platform === "linux" && entry.libc === "musl") {
    return `linux-${entry.architecture}-musl`;
  }
  return `${entry.platform}-${entry.architecture}`;
}

describe("Rust RC thin-Node launcher resolution", () => {
  test("prefers nested optional package, then hoisted optional package, then vendored binary", async () => {
    const launcher = await loadLauncher();
    const packageRoot = resolve(REPO_ROOT, "tmp-virtual", "node_modules", "prism-vesicle");
    const nestedOptional = join(
      packageRoot,
      "node_modules",
      "@3akhp",
      "prism-vesicle-linux-x64",
      "bin",
      "prism-vesicle",
    );
    const hoistedOptional = join(
      resolve(packageRoot, ".."),
      "@3akhp",
      "prism-vesicle-linux-x64",
      "bin",
      "prism-vesicle",
    );
    const vendored = join(packageRoot, "vendor", "linux-x64", "prism-vesicle");

    // 1. All three present -> nested optional package wins.
    const nestedWin = launcher.resolveNativeBinary({
      packageRoot,
      platform: "linux",
      arch: "x64",
      libc: "glibc",
      env: {},
      isFile: (candidate) => [nestedOptional, hoistedOptional, vendored].includes(candidate),
    });
    expect(nestedWin.ok).toBe(true);
    if (nestedWin.ok) {
      expect(nestedWin.source).toBe("optional-package");
      expect(nestedWin.binaryPath).toBe(nestedOptional);
    }

    // 2. Hoisted optional package + vendored -> hoisted optional package wins.
    const hoistedWin = launcher.resolveNativeBinary({
      packageRoot,
      platform: "linux",
      arch: "x64",
      libc: "glibc",
      env: {},
      isFile: (candidate) => [hoistedOptional, vendored].includes(candidate),
    });
    expect(hoistedWin.ok).toBe(true);
    if (hoistedWin.ok) {
      expect(hoistedWin.source).toBe("optional-package");
      expect(hoistedWin.binaryPath).toBe(hoistedOptional);
    }

    // 3. Only vendored binary present -> vendored wins.
    const vendoredWin = launcher.resolveNativeBinary({
      packageRoot,
      platform: "linux",
      arch: "x64",
      libc: "glibc",
      env: {},
      isFile: (candidate) => candidate === vendored,
    });
    expect(vendoredWin.ok).toBe(true);
    if (vendoredWin.ok) {
      expect(vendoredWin.source).toBe("vendored");
      expect(vendoredWin.binaryPath).toBe(vendored);
    }
  });

  test("handles spaces, CJK package roots, Windows .exe suffix, and Linux musl keys", async () => {
    const launcher = await loadLauncher();
    const cjkRoot = resolve(REPO_ROOT, "测试 包", "prism vesicle");

    const winExpected = join(cjkRoot, "vendor", "win32-x64", "prism-vesicle.exe");
    const winRes = launcher.resolveNativeBinary({
      packageRoot: cjkRoot,
      platform: "win32",
      arch: "x64",
      env: {},
      isFile: (candidate) => candidate === winExpected,
    });
    expect(winRes.ok).toBe(true);
    if (winRes.ok) {
      expect(winRes.platformKey).toBe("win32-x64");
      expect(winRes.binaryPath).toBe(winExpected);
    }

    const muslExpected = join(cjkRoot, "vendor", "linux-arm64-musl", "prism-vesicle");
    const muslRes = launcher.resolveNativeBinary({
      packageRoot: cjkRoot,
      platform: "linux",
      arch: "arm64",
      libc: "musl",
      env: {},
      isFile: (candidate) => candidate === muslExpected,
    });
    expect(muslRes.ok).toBe(true);
    if (muslRes.ok) {
      expect(muslRes.platformKey).toBe("linux-arm64-musl");
      expect(muslRes.binaryPath).toBe(muslExpected);
    }
  });

  test("rejects unsupported platforms and blocks path injection via VESICLE_LAUNCHER_PLATFORM", async () => {
    const launcher = await loadLauncher();
    const probed: string[] = [];

    const unsupported = launcher.resolveNativeBinary({
      packageRoot: REPO_ROOT,
      platform: "freebsd",
      arch: "x64",
      env: {},
      isFile: (candidate) => {
        probed.push(candidate);
        return true;
      },
    });
    expect(unsupported.ok).toBe(false);
    if (!unsupported.ok) {
      expect(unsupported.reason).toBe("unsupported-platform");
      expect(unsupported.platformKey).toBe("freebsd-x64");
      expect(unsupported.searchedPaths).toEqual([]);
      expect(unsupported.message).toContain("freebsd-x64");
      expect(unsupported.message).toContain("linux-x64");
      expect(unsupported.message).toContain("win32-x64");
      expect(unsupported.message).not.toMatch(/at\s+file:\/\/|node:internal/);
    }
    expect(probed).toEqual([]);

    for (const malicious of ["../../bin/sh", "/usr/bin/sh", "linux-x64/../../evil", "..\\evil"]) {
      const injected = launcher.resolveNativeBinary({
        packageRoot: REPO_ROOT,
        platform: "linux",
        arch: "x64",
        libc: "glibc",
        env: { VESICLE_LAUNCHER_PLATFORM: malicious },
        isFile: (candidate) => {
          probed.push(candidate);
          return true;
        },
      });
      expect(injected.ok).toBe(false);
      if (!injected.ok) {
        expect(injected.reason).toBe("unsupported-platform");
        expect(injected.searchedPaths).toEqual([]);
      }
    }
    expect(probed).toEqual([]);
  });

  test("reports actionable binary-missing error when supported platform has no installed binary", async () => {
    const launcher = await loadLauncher();
    const missing = launcher.resolveNativeBinary({
      packageRoot: REPO_ROOT,
      platform: "darwin",
      arch: "arm64",
      env: {},
      isFile: () => false,
    });
    expect(missing.ok).toBe(false);
    if (!missing.ok) {
      expect(missing.reason).toBe("binary-missing");
      expect(missing.platformKey).toBe("darwin-arm64");
      expect(missing.searchedPaths.length).toBeGreaterThanOrEqual(2);
      expect(missing.message).toContain("@3akhp/prism-vesicle-darwin-arm64");
      expect(missing.message).toContain("portable");
    }
  });

  test("spawning node bin/vesicle-rust-launcher.mjs with unsupported platform exits 1 with actionable stderr and zero stack trace", async () => {
    const launcherPath = join(REPO_ROOT, "bin", "vesicle-rust-launcher.mjs");
    const child = Bun.spawn(["node", launcherPath, "--version"], {
      cwd: REPO_ROOT,
      env: {
        ...process.env,
        VESICLE_LAUNCHER_PLATFORM: "freebsd-x64",
      },
      stdin: "ignore",
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, exitCode] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    expect(exitCode).toBe(1);
    expect(stdout).toBe("");
    expect(stderr).toContain("freebsd-x64");
    expect(stderr).toContain("Supported platform keys:");
    expect(stderr).not.toMatch(/at\s+file:\/\/|node:internal|\n\s+at\s+/);
  });
});

describe("Rust RC platform matrix honesty", () => {
  test("accounts for every declared npm platform in platforms.json with honest evidence tiers", async () => {
    const launcher = await loadLauncher();
    const catalogueRaw = await readFile(
      join(REPO_ROOT, "tests", "fixtures", "migration", "catalogue", "platforms.json"),
      "utf8",
    );
    const catalogue = JSON.parse(catalogueRaw) as PlatformsCatalogue;
    const expectedKeys = catalogue.npm.map(catalogueKey);

    const launcherKeys = launcher.SUPPORTED_PLATFORMS.map((entry) => entry.key);
    const builderKeys = NPM_RC_PLATFORMS.map((entry) => entry.key);

    expect(launcherKeys).toEqual(expectedKeys);
    expect(builderKeys).toEqual(expectedKeys);

    for (const catalogueEntry of catalogue.npm) {
      const key = catalogueKey(catalogueEntry);
      const expectedTier =
        catalogueEntry.currentEvidence === "native CI consumer passed"
          ? "ci-native-verified"
          : "declared-target";
      const launcherEntry = launcher.SUPPORTED_PLATFORMS.find((item) => item.key === key);
      const builderEntry = NPM_RC_PLATFORMS.find((item) => item.key === key);

      expect(launcherEntry?.evidenceTier).toBe(expectedTier);
      expect(builderEntry?.evidenceTier).toBe(expectedTier);
      expect(catalogueEntry.platform).toBe(builderEntry?.platform ?? "");
      expect(catalogueEntry.architecture).toBe(builderEntry?.architecture ?? "");
      expect(catalogueEntry.libc).toBe(builderEntry?.libc ?? null);
    }
  });

  test("RC npm package.json requires pure Node >=20 with zero Bun engine and zero runtime deps", () => {
    const pkg = buildRcPackageJson("2.0.0-rc.1");
    expect(pkg.name).toBe("prism-vesicle");
    expect(pkg.version).toBe("2.0.0-rc.1");
    expect(pkg.private).toBe(false);
    expect(pkg.type).toBe("module");
    expect(pkg.engines).toEqual({ node: ">=20.0.0" });
    expect(pkg.dependencies).toEqual({});
    expect(pkg.bin).toEqual({ vesicle: "./bin/vesicle.mjs" });
    const platforms = pkg.vesiclePlatforms as Array<{ key: string; evidenceTier: string }>;
    expect(platforms.filter((p) => p.evidenceTier === "ci-native-verified").map((p) => p.key)).toEqual([
      "linux-x64",
      "win32-x64",
    ]);
  });
});

describe("Rust RC allowlist and semver validation", () => {
  test("validates strict semver strings and rejects malformed versions", () => {
    expect(validateSemver("2.0.0")).toBe("2.0.0");
    expect(validateSemver("2.0.0-rc.1")).toBe("2.0.0-rc.1");
    expect(validateSemver("2.0.0-dev.1")).toBe("2.0.0-dev.1");

    for (const invalid of ["v2.0.0", "2.0", "01.0.0", "2.0.0-rc..1", "2.0.0\n", ""]) {
      expect(() => validateSemver(invalid)).toThrow();
    }
  });

  test("portable release allowlist accepts clean layouts and rejects forbidden dev/secret paths", () => {
    const validUnix = [
      "prism-vesicle",
      "harness-manifest.json",
      "LICENSE",
      "assets/engines/etl.profile.yaml",
      "host-assets/skills/vesicle-docs/SKILL.md",
    ];
    expect(() => assertPortableEntryAllowlist(validUnix, "prism-vesicle")).not.toThrow();

    const forbiddenSamples = [
      "src/cli/main.ts",
      "rust/cli/src/main.rs",
      ".env",
      ".vesicle/sessions/session.jsonl",
      "node_modules/solid-js/index.js",
      "host-assets/skills/vesicle-docs/.references-staging-123/index.md",
    ];
    for (const badPath of forbiddenSamples) {
      expect(() => assertPortableEntryAllowlist([...validUnix, badPath], "prism-vesicle")).toThrow();
    }
  });

  test("npm RC tarball allowlist accepts clean vendored layout and rejects forbidden paths", () => {
    const validTarballPaths = [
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
      "vendor/linux-x64/prism-vesicle",
    ];
    expect(() => validateNpmTarballPaths(validTarballPaths, "linux-x64")).not.toThrow();

    const forbiddenSamples = [
      "src/cli/main.ts",
      "dist/npm/vesicle.mjs",
      "rust/Cargo.toml",
      ".env",
      ".vesicle/state.json",
      "node_modules/@3akhp/opentui-core/index.js",
    ];
    for (const badPath of forbiddenSamples) {
      expect(() => validateNpmTarballPaths([...validTarballPaths, badPath], "linux-x64")).toThrow();
    }
  });
});
