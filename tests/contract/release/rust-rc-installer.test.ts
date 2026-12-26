import { afterEach, describe, expect, test } from "bun:test";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  assertRustInstallerPayload,
  numericFileVersion,
  parseBuildRustInstallerArgs,
  RUST_INSTALLER_STAGE_DIR,
  rustInstallerFilename,
  stageRustWindowsInstaller,
  writeInstallerChecksum,
} from "../../../scripts/build/build-rust-installer";

const REPO_ROOT = join(import.meta.dir, "..", "..", "..");
const roots: string[] = [];

afterEach(async () => Promise.all(roots.splice(0).map((root) => rm(root, { recursive: true, force: true }))));

async function createMinimalSourceTree(options?: {
  omit?: Array<"binary" | "manifest" | "license" | "ico" | "wizard" | "assets" | "host-assets">;
  manifestContent?: string;
}): Promise<{ root: string; binaryPath: string; stageDir: string }> {
  const omit = new Set(options?.omit ?? []);
  const root = await mkdtemp(join(tmpdir(), "vesicle-rust-installer-"));
  roots.push(root);

  const binaryDir = join(root, "target", "release");
  const binaryPath = join(binaryDir, "prism-vesicle.exe");
  if (!omit.has("binary")) {
    await mkdir(binaryDir, { recursive: true });
    await writeFile(binaryPath, "MZ-rust-pe");
  }
  if (!omit.has("manifest")) {
    await writeFile(join(root, "harness-manifest.json"), options?.manifestContent ?? '{"packId":"prism-engine-v10"}');
  }
  if (!omit.has("license")) {
    await writeFile(join(root, "LICENSE"), "MIT License\n");
  }
  if (!omit.has("ico") || !omit.has("wizard")) {
    await mkdir(join(root, "brand", "windows"), { recursive: true });
    if (!omit.has("ico")) {
      await writeFile(join(root, "brand", "windows", "prism-vesicle.ico"), "ico-bytes");
    }
    if (!omit.has("wizard")) {
      await writeFile(join(root, "brand", "windows", "prism-vesicle-wizard.png"), "png-bytes");
    }
  }
  if (!omit.has("assets")) {
    await mkdir(join(root, "assets", "prompts"), { recursive: true });
    await writeFile(join(root, "assets", "prompts", "etl.md"), "# etl\n");
  }
  if (!omit.has("host-assets")) {
    await mkdir(join(root, "host-assets", "skills", "vesicle-docs"), { recursive: true });
    await writeFile(join(root, "host-assets", "skills", "vesicle-docs", "SKILL.md"), "# vesicle-docs\n");
  }

  // Unrelated repo files that must never leak into the staged installer allowlist.
  await writeFile(join(root, ".env"), "SECRET_KEY=must-not-stage\n");
  await mkdir(join(root, "src"), { recursive: true });
  await writeFile(join(root, "src", "leak.ts"), "export const leak = true;\n");

  return { root, binaryPath, stageDir: join(root, RUST_INSTALLER_STAGE_DIR) };
}

describe("Rust RC Windows installer contract", () => {
  test("formats the versioned Rust RC installer filename and 4-part PE FileVersion", () => {
    expect(rustInstallerFilename("2.0.0-rc.1")).toBe("PrismVesicleSetup-2.0.0-rc.1-windows-x64.exe");
    expect(numericFileVersion("2.0.0-rc.1")).toBe("2.0.0.0");
    expect(rustInstallerFilename("2.0.0")).toBe("PrismVesicleSetup-2.0.0-windows-x64.exe");
    expect(numericFileVersion("2.0.0")).toBe("2.0.0.0");

    expect(() => rustInstallerFilename("../2.0.0-rc.1")).toThrow(/Invalid Rust RC semver/);
    expect(() => numericFileVersion("not-a-version")).toThrow(/Cannot derive a Windows file version/);
  });

  test("stages the exact Rust RC allowlist and rejects unrelated files", async () => {
    const { root, binaryPath, stageDir } = await createMinimalSourceTree();

    const staged = await stageRustWindowsInstaller({ rootDir: root, binaryPath, stageDir });
    expect(staged).toBe(stageDir);
    await expect(assertRustInstallerPayload(stageDir)).resolves.toBeUndefined();

    const files = (await Array.fromAsync(new Bun.Glob("**/*").scan({ cwd: stageDir, onlyFiles: true })))
      .map((path) => path.replaceAll("\\", "/"))
      .sort();
    expect(files).toEqual([
      "LICENSE",
      "assets/prompts/etl.md",
      "brand/windows/prism-vesicle-wizard.png",
      "brand/windows/prism-vesicle.ico",
      "harness-manifest.json",
      "host-assets/skills/vesicle-docs/SKILL.md",
      "prism-vesicle.exe",
    ]);

    // Introducing an unlisted file into the stage directory must fail closed.
    await writeFile(join(stageDir, ".env"), "SHOULD_FAIL=1\n");
    await expect(assertRustInstallerPayload(stageDir)).rejects.toThrow(/do not match the allowlist/);
  });

  test("fails closed when prism-vesicle.exe, harness-manifest.json, or other required payload entries are missing", async () => {
    const missingBinary = await createMinimalSourceTree({ omit: ["binary"] });
    await expect(
      stageRustWindowsInstaller({
        rootDir: missingBinary.root,
        binaryPath: missingBinary.binaryPath,
        stageDir: missingBinary.stageDir,
      }),
    ).rejects.toThrow(/Rust Windows executable/);

    const missingManifest = await createMinimalSourceTree({ omit: ["manifest"] });
    await expect(
      stageRustWindowsInstaller({
        rootDir: missingManifest.root,
        binaryPath: missingManifest.binaryPath,
        stageDir: missingManifest.stageDir,
      }),
    ).rejects.toThrow(/harness-manifest\.json/);

    const invalidManifest = await createMinimalSourceTree({ manifestContent: "[]" });
    await expect(
      stageRustWindowsInstaller({
        rootDir: invalidManifest.root,
        binaryPath: invalidManifest.binaryPath,
        stageDir: invalidManifest.stageDir,
      }),
    ).rejects.toThrow(/must be a JSON object/);

    const valid = await createMinimalSourceTree();
    await stageRustWindowsInstaller({
      rootDir: valid.root,
      binaryPath: valid.binaryPath,
      stageDir: valid.stageDir,
    });
    await rm(join(valid.stageDir, "prism-vesicle.exe"));
    await expect(assertRustInstallerPayload(valid.stageDir)).rejects.toThrow(/prism-vesicle\.exe/);
  });

  test("writes a standard SHA-256 checksum file for the built installer", async () => {
    const outDir = await mkdtemp(join(tmpdir(), "vesicle-rust-sha-"));
    roots.push(outDir);
    const installerPath = join(outDir, rustInstallerFilename("2.0.0-rc.1"));
    await writeFile(installerPath, "installer-payload");

    const checksumPath = await writeInstallerChecksum(installerPath, outDir);
    const content = await readFile(checksumPath, "utf8");
    expect(content).toMatch(/^[0-9a-f]{64}  PrismVesicleSetup-2\.0\.0-rc\.1-windows-x64\.exe\n$/);
  });

  test("parses CLI flags with 2.0.0-rc.1 defaults and rejects invalid profiles", () => {
    expect(parseBuildRustInstallerArgs([])).toEqual({
      version: "2.0.0-rc.1",
      profile: "release",
      binary: undefined,
      outDir: "dist/rust-rc",
      smoke: false,
      help: false,
    });

    expect(
      parseBuildRustInstallerArgs([
        "--version",
        "2.0.0-rc.2",
        "--profile=debug",
        "--binary",
        "C:\\build\\prism-vesicle.exe",
        "--out-dir",
        "dist/custom",
        "--smoke",
      ]),
    ).toEqual({
      version: "2.0.0-rc.2",
      profile: "debug",
      binary: "C:\\build\\prism-vesicle.exe",
      outDir: "dist/custom",
      smoke: true,
      help: false,
    });

    expect(() => parseBuildRustInstallerArgs(["--profile", "nightly"])).toThrow(/Invalid --profile/);
    expect(() => parseBuildRustInstallerArgs(["--unknown"])).toThrow(/Unknown option/);
  });

  test("parameterizes check-windows-brand.ps1 and smoke-windows-installer.ps1 while preserving package.json fallback", async () => {
    const brandScript = await readFile(join(REPO_ROOT, "scripts", "check", "check-windows-brand.ps1"), "utf8");
    expect(brandScript).toContain('[string]$ExpectedVersion = ""');
    expect(brandScript).toContain("package.json");
    expect(brandScript).toContain("($RawVersion -split '-', 2)[0]");
    expect(brandScript).toContain("^\\d+\\.\\d+\\.\\d+$");

    const smokeScript = await readFile(join(REPO_ROOT, "scripts", "smoke", "smoke-windows-installer.ps1"), "utf8");
    expect(smokeScript).toContain('[string]$ExpectedVersion = ""');
    expect(smokeScript).toContain("package.json");
    expect(smokeScript).toContain("ExpectedVersion = $TargetVersion");
    expect(smokeScript).toContain('$ExpectedDisplayName = "Prism Vesicle $TargetVersion"');
    expect(smokeScript).toContain("docs\\examples\\providers.yaml");
    expect(smokeScript).toContain("--version");
    expect(smokeScript).toContain("& $Executable doctor");
    expect(smokeScript).toContain("& $Executable skills list");
    expect(smokeScript).toContain("vesicle-docs");
  });

  test("keeps installer/PrismVesicle.iss compatible with the Rust prism-vesicle.exe runtime", async () => {
    const iss = await readFile(join(REPO_ROOT, "installer", "PrismVesicle.iss"), "utf8");
    expect(iss).toContain('#define SourceExeName "prism-vesicle.exe"');
    expect(iss).toContain('#define AppExeName "vesicle.exe"');
    expect(iss).toContain('Source: "{#SourceRoot}\\{#SourceExeName}"; DestDir: "{app}"; DestName: "{#AppExeName}"');
    expect(iss).toContain('Source: "{#SourceRoot}\\harness-manifest.json"; DestDir: "{app}"');
    expect(iss).toContain('Source: "{#SourceRoot}\\assets\\*"; DestDir: "{app}\\assets"');
    expect(iss).toContain('Source: "{#SourceRoot}\\host-assets\\*"; DestDir: "{app}\\host-assets"');
    expect(iss).toContain('#define AppIconName "prism-vesicle.ico"');
    expect(iss).toContain('Parameters: "setup"');
    expect(iss).toContain('doctor&quot;"');
    expect(iss).toContain("PrivilegesRequired=lowest");
    expect(iss).toContain("[InstallDelete]");
    expect(iss).toContain('Type: files; Name: "{app}\\prism-vesicle.exe"');
    expect(iss).toContain('Type: files; Name: "{app}\\vesicle.cmd"');
    expect(iss).toContain('Type: files; Name: "{group}\\Prism Vesicle.lnk"');
  });

  test.skipIf(process.platform === "win32")("exits non-zero on non-Windows hosts with contract-test guidance", async () => {
    const proc = Bun.spawn([process.execPath, "run", join(REPO_ROOT, "scripts", "build", "build-rust-installer.ts")], {
      stdout: "pipe",
      stderr: "pipe",
    });
    const [exitCode, stderr] = await Promise.all([proc.exited, new Response(proc.stderr).text()]);
    expect(exitCode).not.toBe(0);
    expect(stderr).toContain("native Windows");
    expect(stderr).toContain("bun test tests/contract/release/rust-rc-installer.test.ts");
  });
});
