import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { cp, mkdir, mkdtemp, open, readFile, rename, rm, symlink, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { ensureProjectRoots } from "../../../src/core/project/ensure-roots";
import { createAssetResolver } from "../../../src/core/runtime/assets";
import { executeFileTool, fileToolDefinitions } from "../../../src/core/tools/fs";
import type { ToolDefinition } from "../../../src/core/tools/types";
import { treeManifest } from "./harness";
import { executeProbe } from "./rust-probe-command";

const root = resolve(import.meta.dir, "../../..");
const windows = process.platform === "win32";
const executable = windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const builtBinary = resolve(root, process.env.CARGO_TARGET_DIR ?? "target", "debug", executable);
const sandbox = await mkdtemp(join(tmpdir(), "vesicle-rust-file-tools-"));
const bundle = join(sandbox, "bundle");
const nativeProject = join(sandbox, "rust-project");
const tsProject = join(sandbox, "ts-project");
const configuration = join(sandbox, "config");
const projects = [nativeProject, tsProject];
const environment: NodeJS.ProcessEnv = { VESICLE_CONFIG_DIR: configuration };
for (const name of ["PATH", "SystemRoot", "SYSTEMROOT", "COMSPEC", "TEMP", "TMP", "TMPDIR"]) {
  if (process.env[name]) environment[name] = process.env[name];
}
const fixedTime = new Date("2024-01-02T03:04:05.000Z");
const toolsRun = new Set<string>();

type Args = Record<string, string | boolean | number>;
type Result = { ok: boolean; result: string; fileEvent?: unknown; images?: Array<{ path: string; data?: string }> };
type Check = { error?: string | RegExp; rustOnly?: string | RegExp; ignoreLinkTime?: boolean };

let assets = createAssetResolver(tsProject, {
  env: environment, bundledDirectory: join(bundle, "assets"), hostAssetsDirectory: join(bundle, "host-assets"),
});

async function native(args: string[]) {
  const { stdout, stderr, exit, timedOut } = await executeProbe(join(bundle, executable), args, undefined, environment);
  assert(!timedOut, `Native command timed out: ${args.slice(0, 2).join(" ")}`);
  assert.equal(exit, 0, stderr);
  assert.equal(stderr, "");
  return stdout;
}

function hasMessage(result: Result, expected: string | RegExp, label: string) {
  assert.equal(result.ok, false, label);
  assert.equal(result.fileEvent, undefined, label);
  assert.equal(result.images, undefined, label);
  if (typeof expected === "string") assert.equal(result.result, expected, label);
  else assert.match(result.result, expected, label);
}

function modelResult(tool: string, result: string, ignoreLinkTime = false): unknown {
  if (!["stat_path", "list_directory", "grep_files"].includes(tool)) return result;
  const body = JSON.parse(result);
  if (ignoreLinkTime) {
    for (const entry of body.entries) {
      if (entry.type !== "symlink") continue;
      assert.equal(new Date(entry.modifiedAt).toISOString(), entry.modifiedAt);
      delete entry.modifiedAt;
    }
  }
  return body;
}

async function check(tool: string, args: Args, options: Check = {}): Promise<Result> {
  const label = `${tool} ${JSON.stringify(args)}`;
  const json = JSON.stringify(args);
  const [stdout, ts] = await Promise.all([
    native(["tool", "exec", nativeProject, tool, "--json", json]),
    executeFileTool(tsProject, { id: "smoke", name: tool, arguments: json }, { assets }),
  ]);
  const rust: Result = JSON.parse(stdout);
  if (options.rustOnly) {
    hasMessage(rust, options.rustOnly, label);
    assert.equal(ts.ok, true, `Expected TS's current permissive behavior for ${label}: ${ts.content}`);
  } else if (options.error) {
    hasMessage(rust, options.error, label);
    hasMessage({ ok: ts.ok, result: ts.content, fileEvent: ts.fileEvent, images: ts.images }, options.error, label);
  } else {
    assert.equal(rust.ok, true, `${label}: ${rust.result}`);
    assert.equal(ts.ok, true, `${label}: ${ts.content}`);
    assert.deepEqual(modelResult(tool, rust.result, options.ignoreLinkTime), modelResult(tool, ts.content, options.ignoreLinkTime), label);
    assert.deepEqual(rust.fileEvent, ts.fileEvent, label);
    assert.deepEqual(rust.images, ts.images, label);
  }
  toolsRun.add(tool);
  return rust;
}

async function schemas() {
  const catalogue = await Bun.file(join(root, "tests/fixtures/migration/catalogue/tools.json")).json();
  const definitions: ToolDefinition[] = JSON.parse(await native(["tool", "schemas"]));
  assert.deepEqual(definitions, fileToolDefinitions);
  const files = catalogue.tools.filter((entry: {domain: string; name: string}) => entry.domain === "FILES" || entry.name === "view_image");
  assert.equal(files.length, 15);
  for (const entry of files) {
    const schema = definitions.find((tool) => tool.function.name === entry.name);
    assert.deepEqual(schema, { type: "function", function: {
      name: entry.name, description: entry.description, parameters: entry.parametersTemplate,
    } });
  }
}

async function fixture() {
  await mkdir(bundle);
  await Promise.all([
    cp(builtBinary, join(bundle, executable)),
    cp(join(root, "harness-manifest.json"), join(bundle, "harness-manifest.json")),
    ...["assets", "host-assets"].map((name) => cp(join(root, name), join(bundle, name), { recursive: true })),
  ]);
  for (const project of projects) {
    await mkdir(project);
    assert.deepEqual(await ensureProjectRoots(project), []);
    for (const dir of ["workspace/empty", "workspace/nested/sub", "assets/overlay/empty", ".vesicle", ".git"]) {
      await mkdir(join(project, dir), { recursive: true });
    }
    for (const [path, contents] of [
      ["workspace/a.txt", "before\r\nNeedle 42\r\nafter\r\nneedle 99\n"],
      ["workspace/nested/sub/稿.txt", "needle 中文🫧\n"],
      ["workspace/long.txt", `needle ${"x".repeat(600)}\n`],
      ["assets/overlay/shared.txt", "needle project\n"],
      ["assets/overlay/shadow", "project file shadows a user directory\n"],
      [".vesicle/private.txt", "private"],
      [".git/private.txt", "private"],
    ]) {
      await writeFile(join(project, path!), contents!);
      await utimes(join(project, path!), fixedTime, fixedTime);
    }
    await writeFile(join(project, "workspace/binary.txt"), Uint8Array.from([0xff, 0xfe, 0x00, 0x80]));
    for (const dir of ["workspace", "workspace/nested", "workspace/nested/sub", "workspace/empty", "assets/overlay/empty"]) {
      await utimes(join(project, dir), fixedTime, fixedTime);
    }
  }
  const userOverlay = join(configuration, "assets/overlay");
  await mkdir(join(userOverlay, "shadow"), { recursive: true });
  await writeFile(join(userOverlay, "shared.txt"), "user layer lost this collision");
  await writeFile(join(userOverlay, "fallback.txt"), "needle user fallback");
  await writeFile(join(userOverlay, "shadow/lower.txt"), "must stay shadowed");
}

async function observations() {
  for (const path of ["workspace/a.txt", "workspace/empty", "workspace/missing", "workspace/a.txt/child", "assets/overlay/shared.txt",
    "assets/overlay/shadow/lower.txt", "assets/engines/etl.profile.yaml"]) {
    await check("stat_path", { path });
  }
  await check("stat_path", { path: ".vesicle/private.txt" }, { error: /^Path must be under one of:/ });
  for (const detail of ["full", "names"]) {
    for (const path of [".", "workspace/nested", "workspace/empty", "workspace/missing", "workspace/a.txt", "assets/overlay"]) {
      await check("list_directory", { path, detail });
    }
    await check("list_directory", { path: "workspace/nested", recursive: true, detail });
    await check("list_directory", { path: "assets/overlay", recursive: true, detail });
  }
  for (const outputMode of ["content", "files_with_matches", "count"]) {
    await check("grep_files", { path: "workspace", pattern: "needle", contextLines: 1, outputMode });
  }
  await check("grep_files", { path: "workspace/a.txt", pattern: "^needle [0-9]+$", regex: true, maxMatches: 1 });
  await check("grep_files", { path: "workspace/a.txt", pattern: "(?<=needle )42(?=$)", regex: true });
  await check("grep_files", { path: "workspace/nested/sub/稿.txt", pattern: "(?<=中文)..$", regex: true });
  const hits = await check("grep_files", { path: "workspace/long.txt", pattern: "needle" });
  assert.match(JSON.parse(hits.result).matches[0].text, /… \[truncated, 607 chars\]$/);
  await check("grep_files", { path: "assets/overlay", pattern: "needle", outputMode: "count" });
  await check("grep_files", { path: "workspace/a.txt", pattern: "needle", contextLines: 99, caseSensitive: true });
  const ranges: Args[] = [{}, { startLine: 2, endLine: 3 }, { offsetBytes: 8, maxBytes: 6 }, { offsetBytes: 99, maxBytes: 1 }];
  for (const args of ranges) {
    await check("read_file", { path: "workspace/a.txt", ...args });
  }
  await check("read_file", { path: "workspace/nested/sub/稿.txt", offsetBytes: 8, maxBytes: 3 });
  await check("read_file", { path: "assets/overlay/shared.txt" });
  await check("read_file", { path: "assets/prompts/shared/vesicle-base.md", startLine: 1, endLine: 1 });
  await check("list_directory", { path: "assets/engines" });
  await check("read_file", { path: "assets/overlay/fallback.txt", startLine: 1, endLine: 1 });
  await check("read_file", { path: "assets/overlay/shared.txt", maxBytes: 1 }, { error: /not supported for the assets namespace/ });
  await check("read_file", { path: "workspace/a.txt", offsetBytes: 1 }, { error: /offsetBytes requires maxBytes/ });
  await check("read_file", { path: "workspace/binary.txt" }, { rustOnly: "File is not UTF-8 text." });
}

async function queryBounds() {
  for (const project of projects) {
    const caps = join(project, "workspace/caps");
    await mkdir(caps);
    for (let start = 0; start <= 500; start += 50) {
      await Promise.all(Array.from({ length: Math.min(50, 501 - start) }, (_, index) =>
        writeFile(join(caps, `entry-${String(start + index).padStart(3, "0")}`), "")));
    }
    await mkdir(join(project, "workspace/depth", ...Array<string>(10).fill("inner")), { recursive: true });
    const dirs = join(project, "workspace/dir-cap");
    await mkdir(dirs);
    for (let start = 0; start < 2_000; start += 100) {
      await Promise.all(Array.from({ length: 100 }, (_, index) =>
        mkdir(join(dirs, `dir-${String(start + index).padStart(4, "0")}`))));
    }
    await writeFile(join(dirs, "dir-1999/hidden-by-bound.txt"), "outside the traversal budget");
    const wideAssets = join(project, "assets/wide");
    await cp(caps, wideAssets, { recursive: true });
    for (const mount of ["workspace", "assets"]) {
      const scan = join(project, mount, "scan-depth");
      const deep = join(scan, ...Array<string>(34).fill("n"));
      await mkdir(deep, { recursive: true });
      await writeFile(join(scan, "visible.txt"), "needle visible");
      await writeFile(join(deep, "hidden.txt"), "needle hidden");
    }
    await writeFile(join(project, "workspace/context.txt"), `${"before\n".repeat(12)}needle\n${"after\n".repeat(12)}`);
    await writeFile(join(project, "workspace/output.txt"), `needle${"稿".repeat(494)}\n`.repeat(67));
  }
  const list = await check("list_directory", { path: "workspace/caps", detail: "names" });
  const observation = JSON.parse(list.result);
  assert.equal(observation.entries.length, 500);
  assert.equal(observation.truncated, true);
  const depth = await check("list_directory", { path: "workspace/depth", detail: "names", recursive: true });
  assert.equal(JSON.parse(depth.result).truncated, true);
  const assetList = await check("list_directory", { path: "assets/wide", detail: "names" });
  assert.equal(JSON.parse(assetList.result).entries.length, 500);
  assert.equal(JSON.parse(assetList.result).truncated, true);
  for (const mount of ["workspace", "assets"]) {
    const path = `${mount}/scan-depth`;
    const response: Result = JSON.parse(await native(["tool", "exec", nativeProject, "grep_files", "--json",
      JSON.stringify({ path, pattern: "needle", outputMode: "count" })]));
    assert.equal(response.ok, true, response.result);
    assert.deepEqual(JSON.parse(response.result), {
      outputMode: "count", counts: [{ path: `${path}/visible.txt`, matches: 1 }], totalMatches: 1, truncated: true,
    });
    assert.deepEqual(response.fileEvent, {
      kind: "file_operation", operation: "grep", path, changed: false, outputMode: "count",
      matches: 1, fileCount: 1, truncated: true,
    });
  }
  const dirCap = await check("list_directory", { path: "workspace/dir-cap", detail: "names", recursive: true });
  const capped = JSON.parse(dirCap.result);
  assert.equal(capped.directoryCount, 2_000);
  assert.equal(capped.truncated, true);
  assert.deepEqual(capped.entries, []);
  const context = await check("grep_files", { path: "workspace/context.txt", pattern: "needle", contextLines: 11 });
  const [{ before, after }] = JSON.parse(context.result).matches;
  assert.equal(before.length, 10);
  assert.equal(after.length, 10);
  const output = await check("grep_files", { path: "workspace/output.txt", pattern: "needle", maxMatches: 200 });
  // The 66th 500-unit line crosses the cap and must still be retained.
  assert.equal(JSON.parse(output.result).matches.length, 66);
  assert.equal(JSON.parse(output.result).truncated, true);
  await Promise.all(projects.map((project) => rm(join(project, "workspace/dir-cap"), { recursive: true })));
}

async function images() {
  for (const [filename, encoded] of [
    ["pixel.png", "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a1R4AAAAASUVORK5CYII="],
    ["pixel.gif", "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"],
  ] as const) {
    const bytes = Buffer.from(encoded, "base64");
    const path = `source_materials/${filename}`;
    await Promise.all(projects.map((project) => writeFile(join(project, path), bytes)));
    const result = await check("view_image", { path, detail: "high" });
    assert.equal(result.result, `Viewed ${path}`);
    assert.equal(result.images?.length, 1);
    const image = result.images![0]!;
    assert.match(image.path, /^\.vesicle\/attachments\/[0-9a-f]{64}\.(png|gif)$/);
    assert.equal(image.data, undefined);
    for (const project of projects) assert.deepEqual(await readFile(join(project, image.path)), bytes);
    if (filename.endsWith(".gif")) {
      for (const mount of ["tmp", "assets/overlay"]) {
        const mountedPath = `${mount}/${filename}`;
        await Promise.all(projects.map((project) => writeFile(join(project, mountedPath), bytes)));
        await check("view_image", { path: mountedPath });
      }
    }
  }
  const oversized = "source_materials/large.png";
  for (const project of projects) {
    const file = await open(join(project, oversized), "w");
    try { await file.truncate(20 * 1024 * 1024 + 1); } finally { await file.close(); }
  }
  await check("view_image", { path: oversized }, { error: "Image attachment exceeds the 20 MiB limit." });
}

async function mutations(base: string) {
  const tree = `${base}/drafts`;
  const path = `${tree}/章节.txt`;
  await check("create_directory", { path: `${tree}/empty/inner` });
  await check("create_file", { path, content: "alpha\n" });
  await check("create_file", { path, content: "untouched" }, { error: /^EEXIST:/ });
  await check("write_file", { path, content: "alpha\r\nalpha\nbeta\n" });
  await check("replace_in_file", { path, oldText: "alpha", newText: "甲" }, { error: /^oldText matched 2 times\./ });
  await check("replace_in_file", { path, oldText: "missing", newText: "甲" }, { error: "oldText was not found." });
  await check("replace_in_file", { path, oldText: "alpha", newText: "甲", replaceAll: true });
  await check("replace_in_file", { path, oldText: "beta", newText: "乙" });
  await check("append_file", { path, content: "🫧\n" });
  await check("append_file", { path: `${tree}/new/from-append.txt`, content: "create by append", createIfMissing: true });
  await check("read_file", { path });
  await check("stat_path", { path: `${tree}/missing.txt` });
  await check("grep_files", { path: tree, pattern: "甲", outputMode: "count" });
  await check("list_directory", { path: tree, recursive: true, detail: "names" });

  const targetPath = `${base}/transfer/copy.txt`;
  await check("copy_file", { sourcePath: path, targetPath });
  await check("move_file", { sourcePath: path, targetPath }, { error: /^Target file already exists\./ });
  for (const project of projects) {
    assert.equal(await readFile(join(project, path), "utf8"), "甲\r\n甲\n乙\n🫧\n");
    assert.equal(await readFile(join(project, targetPath), "utf8"), "甲\r\n甲\n乙\n🫧\n");
  }
  await check("copy_file", { sourcePath: "assets/overlay/shared.txt", targetPath, overwrite: true });
  await check("move_file", { sourcePath: path, targetPath, overwrite: true });
  assert.equal((await check("read_file", { path: targetPath })).result, "甲\r\n甲\n乙\n🫧\n");
  await check("delete_file", { path: tree }, { error: "Path must be a file." });
  await check("delete_file", { path: targetPath });
  await check("move_directory", { sourcePath: tree, targetPath: `${base}/transfer` }, { error: "Target path already exists." });
  const moved = `${base}/transfer/moved`;
  await check("move_directory", { sourcePath: tree, targetPath: moved });
  await check("delete_directory", { path: moved }, { error: "Directory is not empty. Delete its contents first." });
  await check("delete_directory", { path: `${moved}/empty/inner` });
  await check("delete_directory", { path: `${moved}/empty` });
  const fixed = { error: "Fixed writable roots cannot be created, moved, or deleted." };
  await check("create_directory", { path: base }, fixed);
  await check("move_directory", { sourcePath: base, targetPath: `${base}/nested` }, fixed);
  await check("move_directory", { sourcePath: moved, targetPath: base }, fixed);
  await check("delete_directory", { path: base }, fixed);
  assert.deepEqual(await treeManifest(nativeProject), await treeManifest(tsProject));
}

async function boundaries() {
  const outside = join(sandbox, "outside");
  await mkdir(outside);
  const sentinel = join(outside, "sentinel.txt");
  await writeFile(sentinel, "outside boundary sentinel");
  const initial = await treeManifest(outside);
  for (const [path, error] of [
    ["", /^Path is required\./],
    ["workspace/null\0.txt", /^Path is required\./],
    ["/absolute.txt", /^Only project-relative paths are allowed\./],
    ["C:\\absolute.txt", windows ? /^Only project-relative paths are allowed\./ : /^Path must be under one of:/],
    ["\\\\server\\share\\absolute.txt", windows ? /^Only project-relative paths are allowed\./ : /^Path must be under one of:/],
    ["workspace/../../outside/sentinel.txt", /^Path escapes project root:/],
    ["workspace\\..\\../outside/sentinel.txt", windows ? /^Path escapes project root:/ : /^Path must be under one of:/],
    [".vesicle/private.txt", /^Path must be under one of:/],
    [".git/private.txt", /^Path must be under one of:/],
    ["assets/overlay/shared.txt", /^Path must be under one of:/],
    ["vEsIcLe.MD", /host-managed Persistent Instruction/],
    ["VESICLE.etl.md", /host-managed Persistent Instruction/],
    ["skills/example/resource.txt", /skills\/ is a read-only mount/],
  ] as const) {
    if (!windows && path.includes("\\")) {
      const [stdout, ts] = await Promise.all([
        native(["tool", "exec", nativeProject, "write_file", "--json", JSON.stringify({ path, content: "denied" })]),
        executeFileTool(tsProject, { id: "smoke", name: "write_file", arguments: JSON.stringify({ path, content: "denied" }) }, { assets }),
      ]);
      hasMessage(JSON.parse(stdout), path.startsWith("workspace") ? /^Path escapes project root:/ : /^Only project-relative paths are allowed\./, path);
      hasMessage({ ok: ts.ok, result: ts.content }, error, path);
    } else {
      await check("write_file", { path, content: "denied" }, { error });
    }
  }

  const fileLink = "workspace/links/link.txt";
  for (const project of projects) {
    await mkdir(join(project, "workspace/links"));
    await symlink(outside, join(project, "workspace/links/redirect"), windows ? "junction" : "dir");
  }
  let fileLinks = true;
  try {
    for (const project of projects) await symlink(sentinel, join(project, fileLink), "file");
  } catch (error) {
    if (!windows || !error || typeof error !== "object" || !("code" in error) || error.code !== "EPERM") throw error;
    for (const project of projects) await rm(join(project, fileLink), { force: true });
    console.log("SKIP: Windows file-symlink checks require symlink creation privilege. Junction checks still run.");
    fileLinks = false;
  }
  const linked = { error: /^Symbolic links are not allowed in model-visible paths:/ };
  await check("read_file", { path: "workspace/links/redirect/sentinel.txt" }, linked);
  await check("write_file", { path: "workspace/links/redirect/missing.txt", content: "denied" }, linked);
  if (fileLinks) {
    await check("read_file", { path: fileLink }, linked);
    await check("delete_file", { path: fileLink }, linked);
    await check("copy_file", { sourcePath: "workspace/a.txt", targetPath: fileLink, overwrite: true }, linked);
  }
  await check("move_directory", { sourcePath: "workspace/links/redirect", targetPath: "workspace/new-dir" }, linked);
  const listing = await check("list_directory", { path: "workspace/links", recursive: false }, { ignoreLinkTime: true });
  const entries = JSON.parse(listing.result).entries;
  assert.equal(entries.find((entry: {path: string}) => entry.path === "workspace/links/redirect").type, "symlink");
  if (fileLinks) assert.equal(entries.find((entry: {path: string}) => entry.path === fileLink).type, "symlink");
  const recursive = await check("list_directory", { path: "workspace/links", recursive: true, detail: "names" });
  assert(!JSON.parse(recursive.result).entries.some((entry: string) => entry.startsWith("workspace/links/redirect/")));
  assert.deepEqual(await treeManifest(outside), initial);
  console.log(windows ? "SC-WINDOWS-FILE-BOUNDARY: guarded tools verified natively with an NTFS junction." :
    "SC-WINDOWS-FILE-BOUNDARY: Linux path checks passed. Native junction behavior runs in Windows CI.");
}

async function higherAssetLayers() {
  const unrelated = join(bundle, "host-assets/prompts/shared/side-question.md");
  const saved = join(bundle, "saved-host-asset");
  await rename(unrelated, saved);
  try {
    await mkdir(unrelated);
    for (const path of ["assets/overlay/shared.txt", "assets/overlay/fallback.txt", "assets/engines/etl.profile.yaml"]) {
      await check("stat_path", { path });
      await check("read_file", { path });
    }
  } finally {
    await rm(unrelated, { recursive: true, force: true });
    await rename(saved, unrelated);
  }
}

async function managedOverlay() {
  const source = join(sandbox, "managed");
  await mkdir(source);
  const manifest = await Bun.file(join(bundle, "harness-manifest.json")).json();
  const path = "assets/migration-smoke.txt";
  const content = "Verified managed baseline\n";
  manifest.assets[path] = createHash("sha256").update(content).digest("hex");
  await cp(join(bundle, "assets"), join(source, "assets"), { recursive: true });
  await writeFile(join(source, path), content);
  await writeFile(join(source, "manifest.json"), JSON.stringify(manifest));
  await native(["assets", "install", source]);
  const activation = await executeProbe(join(bundle, executable), ["assets", "use", `${manifest.id}@${manifest.version}`],
    undefined, environment, nativeProject);
  assert.equal(activation.exit, 0, activation.stderr);
  assets = createAssetResolver(tsProject, {
    env: environment, hostAssetsDirectory: join(bundle, "host-assets"), managedBaseline: {
      assetsDirectory: join(configuration, "asset-packs", manifest.id, manifest.version, "assets"),
      externalHostAssets: manifest.externalHostAssets,
    },
  });
  assert.equal((await check("read_file", { path })).result, content);
  await check("stat_path", { path });
}

try {
  await fixture();
  await schemas();
  await observations();
  await queryBounds();
  await images();
  await mutations("workspace");
  await mutations("tmp");
  await boundaries();
  await higherAssetLayers();
  await managedOverlay();
  assert.deepEqual(toolsRun, new Set(fileToolDefinitions.map((tool) => tool.function.name)));
  console.log("All 15 native guarded filesystem tools matched TypeScript on the parity cases.");
} finally {
  await rm(sandbox, { recursive: true, force: true });
}
