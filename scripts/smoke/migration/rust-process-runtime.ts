import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { chmod, cp, mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { renderBackgroundProcessNotifications } from "../../../src/core/agent-loop/background-process";
import type { BackgroundProcessState } from "../../../src/core/process/manager";
import { resolveShellProfile, shellInterpreterPreferences } from "../../../src/core/process/shell-profile";
import { loadSessionSnapshot } from "../../../src/core/session/store";
import { executionPlanHash, parseShellExecPlan } from "../../../src/core/tools/shell";
import { executeProbe } from "./rust-probe-command";

const repo = resolve(import.meta.dir, "../../..");
const temporary = await mkdtemp(join(tmpdir(), "vesicle-rust-process-"));
const windows = process.platform === "win32";
const binaryName = windows ? "vesicle-rust-dev.exe" : "vesicle-rust-dev";
const bundle = join(temporary, "bundle");
const binary = join(bundle, binaryName);
const fixture = join(temporary, "fixture.py");
function findPython(): string {
  const executable = Bun.which(windows ? "python.exe" : "python3");
  assert(executable, "The native process fixture requires Python 3.");
  return executable;
}
const python = findPython();
const env = {
  ...process.env,
  APPDATA: join(temporary, "appdata"),
  XDG_CONFIG_HOME: join(temporary, "xdg"),
  VESICLE_CONFIG_DIR: join(temporary, "config"),
  VESICLE_PROVIDERS_FILE: join(temporary, "providers.yaml"),
  VESICLE_DISABLE_FILE_CHECKPOINTING: "0",
  SMOKE_PROVIDER_API_KEY: "fixture-secret",
  LANG: "fixture-inherited",
};
const cap = 256 * 1024;

const fixtureSource = String.raw`
import json
import os
import pathlib
import signal
import subprocess
import sys
import time

def lock(file):
    if os.name == "nt":
        import msvcrt
        msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)

mode, *args = sys.argv[1:]
if mode in ("descendant", "lock-check"):
    with open("descendant.lock", "r+b") as file:
        try:
            lock(file)
        except OSError:
            sys.exit(3)
        if mode == "descendant":
            if os.name != "nt":
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
            pathlib.Path("descendant.ready").touch()
            time.sleep(20)
elif mode in ("tree", "post-exit"):
    child = subprocess.Popen([sys.executable, __file__, "descendant"])
    deadline = time.monotonic() + 5
    while not pathlib.Path("descendant.ready").exists():
        if time.monotonic() > deadline or child.poll() is not None:
            sys.exit(2)
        time.sleep(.01)
    with open("descendant.lock", "r+b") as file:
        try:
            lock(file)
        except OSError:
            pathlib.Path("descendant.held").touch()
        else:
            sys.exit(4)
    if mode == "tree":
        sys.exit(child.wait())
elif mode == "env-argv":
    print(json.dumps({"env": dict(os.environ), "argv": args}))
elif mode == "flood":
    stdout, stderr = sys.stdout.buffer, sys.stderr.buffer
    emoji = chr(0x1f642).encode()
    stdout.write(b"a" * (256 * 1024 - 1) + emoji[:1])
    stdout.flush()
    time.sleep(.03)
    stdout.write(emoji[1:] + chr(0x754c).encode() * 9000 + emoji[:2])
    stdout.flush()
    time.sleep(.03)
    stdout.write(emoji[2:] + b"END")
    stderr.write(b"x" * (256 * 1024 + 17) + b"ERR")
elif mode == "say":
    print(args[0])
    pathlib.Path("ran.txt").write_text(args[0], encoding="utf-8")
`;

async function native(args: string[], error?: string, environment: NodeJS.ProcessEnv = env) {
  const result = await executeProbe(binary, args, undefined, environment, repo);
  assert(!result.timedOut, args.slice(0, 2).join(" "));
  assert.equal(result.exit, error ? 1 : 0, result.stderr);
  if (error) {
    const diagnostic = JSON.parse(result.stderr);
    assert.equal(diagnostic.error, error, result.stderr);
    return diagnostic;
  }
  assert.equal(result.stderr, "");
  return JSON.parse(result.stdout);
}

const processCommand = (action: string, ...args: string[]) => native(["process", action, ...args]);
const quote = (arg: string) => windows ? `'${arg.replaceAll("'", "''")}'` : `'${arg.replaceAll("'", "'\\''")}'`;
const shell = (...args: string[]) => `${windows ? "& " : ""}${[python, fixture, ...args].map(quote).join(" ")}`;
const project = (name: string) => mkdir(join(temporary, name)).then(() => join(temporary, name));

async function planLane() {
  const command = "  copyright © & <fixture>  ";
  for (const interpreter of shellInterpreterPreferences) {
    const actual = await processCommand("shell-profile", "--interpreter", interpreter);
    const expected = resolveShellProfile(interpreter);
    assert.deepEqual(actual, expected ?? null, interpreter);
    if (expected) {
      const call = { id: "plan", name: "shell_exec", arguments: JSON.stringify({ command, timeoutMs: 1_234, runInBackground: true }) };
      const plan = parseShellExecPlan(call, interpreter);
      const nativePlan = await processCommand("plan", "--command", command, "--timeout-ms", "1234", "--background", "--interpreter", interpreter);
      assert.equal(JSON.stringify(nativePlan.plan), JSON.stringify(plan));
      assert.equal(nativePlan.planHash, executionPlanHash(plan));
    }
  }
  if (windows) {
    const result = await processCommand("exec", temporary, "--interpreter", "cmd", "--command", "echo native-cmd & echo second");
    assert.equal(result.exitCode, 0, result.stderr);
    assert.deepEqual(result.stdout.trim().split(/\r?\n/).map((line: string) => line.trim()), ["native-cmd", "second"]);
  }
}

async function rawPathLane() {
  const bash = Bun.which("bash");
  assert(bash, "The Linux plan parity fixture requires Bash.");
  const path = `${dirname(bash)}//`;
  const command = "printf '%s' parity";
  const originalPath = process.env.PATH;
  const reference = (() => {
    try {
      process.env.PATH = path;
      return parseShellExecPlan({ id: "path", name: "shell_exec", arguments: JSON.stringify({ command }) }, "bash");
    } finally {
      if (originalPath === undefined) delete process.env.PATH;
      else process.env.PATH = originalPath;
    }
  })();
  assert.equal(reference.executablePath, `${path}/bash`);
  const result = await native(["process", "plan", "--command", command, "--interpreter", "bash"], undefined, { ...env, PATH: path });
  assert.deepEqual(result.plan, reference);
  assert.equal(result.planHash, executionPlanHash(reference));
}

async function directArgvLane(path: string) {
  const attempted = (name: string, ...options: string[]) =>
    native(["process", "exec-argv", path, "--env", `PATH=${path}`, ...options, "--", name], "process.runtime_failed");
  const marker = join(path, "shell-fallback.txt");
  if (windows) {
    for (const extension of ["bat", "cmd"]) {
      await writeFile(join(path, `implicit.${extension}`), "@echo ran>shell-fallback.txt\r\n");
      for (const name of ["implicit", `./implicit.${extension}. `]) {
        const diagnostic = await attempted(name, "--env", `PATHEXT=.${extension.toUpperCase()}`);
        assert.match(diagnostic.message, /Invoke the interpreter explicitly for batch scripts/);
      }
    }
  } else {
    const script = join(path, "implicit");
    await writeFile(script, "echo ran >shell-fallback.txt\n");
    await chmod(script, 0o755);
    for (const name of ["implicit", "./implicit"]) {
      const diagnostic = await attempted(name);
      assert.match(diagnostic.message, /os error 8/); // ENOEXEC
    }

    const nu = join(path, "nu");
    await writeFile(nu, `#!/bin/sh
[ "$1" = -n ] && [ "$2" = -c ] && [ "$3" = "print ''" ]
`);
    await chmod(nu, 0o755);
    assert.deepEqual(await native(["process", "probe-nushell", path], undefined, { ...env, PATH: path }), { ok: true });
  }
  assert.equal(await Bun.file(marker).exists(), false);
}

async function captureLane(path: string) {
  const args = ["a b", "", 'quotes " and \'', "$(touch argv-marker)", "& echo WRONG > argv-marker", "💬", "ends in \\"];
  const argv = await processCommand("exec-argv", path, "--env", windows ? "lang=host-lang" : "LANG=host-lang", "--env", "SMOKE_HOST_INJECTION=host", "--",
    python, fixture, "env-argv", ...args);
  assert.equal(argv.exitCode, 0, argv.stderr);
  const child = JSON.parse(argv.stdout);
  assert.deepEqual(child.argv, args);
  assert.equal(child.env.LANG, "host-lang");
  assert.equal(child.env.SMOKE_HOST_INJECTION, "host");
  assert(child.env.PATH);
  assert.equal(child.env[windows ? "APPDATA" : "XDG_CONFIG_HOME"], env[windows ? "APPDATA" : "XDG_CONFIG_HOME"]);
  for (const key of ["SMOKE_PROVIDER_API_KEY", "VESICLE_CONFIG_DIR", "VESICLE_PROVIDERS_FILE"]) assert.equal(child.env[key], undefined, key);
  assert.equal(await Bun.file(join(path, "argv-marker")).exists(), false);
  const shellResult = await processCommand("exec", path, "--command", shell("env-argv"));
  assert.equal(shellResult.exitCode, 0, shellResult.stderr);
  const shellEnv = JSON.parse(shellResult.stdout).env;
  assert(shellEnv.PATH);
  assert.equal(shellEnv.LANG, env.LANG);
  assert.equal(shellEnv[windows ? "APPDATA" : "XDG_CONFIG_HOME"], env[windows ? "APPDATA" : "XDG_CONFIG_HOME"]);
  for (const key of ["SMOKE_PROVIDER_API_KEY", "VESICLE_CONFIG_DIR", "VESICLE_PROVIDERS_FILE"]) assert.equal(shellEnv[key], undefined, key);

  const result = await processCommand("exec-argv", path, "--", python, fixture, "flood");
  assert.equal(result.exitCode, 0, result.stderr);
  assert.equal(result.stdoutBytes, cap - 1 + 4 + 9_000 * 3 + 4 + 3);
  assert.equal(result.stderrBytes, cap + 20);
  assert.equal(result.stdoutTruncated, true);
  assert.equal(result.stderrTruncated, true);
  assert.equal(result.stdout, "a".repeat(cap - 1));
  assert.equal(result.stderr, "x".repeat(cap));
  assert.equal(result.stdoutTail, "界".repeat(8_187) + "🙂END");
  assert.equal(result.stderrTail, "x".repeat(8_189) + "ERR");
}

async function lockStatus(path: string) {
  const result = await executeProbe(python, [fixture, "lock-check"], undefined, env, path);
  assert(!result.timedOut);
  assert.equal(result.stderr, "");
  return result.exit;
}

async function treeLane(mode: "timeout" | "cancel" | "exit") {
  const path = await project(mode);
  await writeFile(join(path, "descendant.lock"), "x");
  const command = shell(mode === "exit" ? "post-exit" : "tree");
  const limit = windows ? "4000" : "2000";
  const flags = mode === "timeout" ? ["--timeout-ms", limit] : mode === "cancel" ? ["--cancel-after-ms", limit] : ["--timeout-ms", "5000"];
  const result = await processCommand("exec", path, "--command", command, ...flags);
  assert.equal(await Bun.file(join(path, "descendant.held")).exists(), true, result.stderr || "descendant never held the lock");
  assert.equal(result.timedOut, mode === "timeout");
  assert.equal(result.aborted, mode === "cancel");
  if (mode === "exit") assert.equal(result.exitCode, 0, result.stderr);
  const deadline = Date.now() + 1_000;
  let status = await lockStatus(path);
  while (status === 3 && Date.now() < deadline) status = await lockStatus(path);
  assert.equal(status, 0, `${mode} left a locked descendant alive`);
}

async function backgroundLane(path: string) {
  const session = "background";
  const append = (record: object) => native(["session", "append", path, session, "--json", JSON.stringify(record)]);
  await append({ role: "system", content: "System" });
  await append({ role: "user", content: "Run the process" });
  const stop = await processCommand("bg-demo", path, session, 'stop<&"', "--command", shell("descendant"), "--stop-after-ms", "800");
  assert.equal(stop.started.processEvent.status, "running");
  assert.equal(stop.current.processEvent.status, "running");
  assert.equal(stop.stopped.processEvent.status, "cancelled");
  assert.equal(stop.output.processEvent.status, "cancelled");

  const finished = await processCommand("bg-demo", path, session, 'complete<&"', "--command", shell("say", "<&>"));
  assert.equal(finished.output.processEvent.status, "completed");
  assert(finished.output.result.includes("stdout:\n<&>"));
  assert.equal(finished.task.taskId, "shell-2");
  const statePath = join(path, ".vesicle", "processes", "shell-1.json");
  const saved = JSON.parse(await readFile(statePath, "utf8"));
  const fixtureState = { ...saved, status: "running", notified: true };
  delete fixtureState.completedAt;
  await writeFile(statePath, JSON.stringify(fixtureState));
  const tasks = (await processCommand("list", path, session)) as BackgroundProcessState[];
  assert.equal(tasks[0].status, "interrupted");
  assert.equal(tasks[0].notified, false);
  assert.equal(JSON.parse(readFileSync(statePath, "utf8")).status, "interrupted");
  const materialized = await processCommand("materialize", path, session);
  assert.deepEqual(materialized.taskIds, ["shell-1", "shell-2"]);
  const snapshot = () => loadSessionSnapshot(path, session, { synthesizeDanglingToolResults: false });
  const delivered = async () => (await snapshot()).records.filter(record => record.metadata?.kind === "background-process-results");
  const records = await delivered();
  assert.equal(records.length, 1);
  assert.equal(records[0].content, renderBackgroundProcessNotifications(tasks));
  assert.deepEqual(records[0].metadata?.taskIds, ["shell-1", "shell-2"]);
  const replayFlag = async (task: BackgroundProcessState) => {
    const file = join(path, ".vesicle", "processes", `${task.taskId}.json`);
    const state = JSON.parse(await readFile(file, "utf8"));
    assert.equal(state.notified, true);
    await writeFile(file, JSON.stringify({ ...state, notified: false }));
  };
  // Recreate the disk state after append but before the flags were published.
  for (const task of tasks) await replayFlag(task);
  const replayed = await processCommand("materialize", path, session);
  assert.equal(replayed.headUuid, materialized.headUuid);
  assert.equal(replayed.wireOnly, undefined);
  assert.deepEqual(await delivered(), records);
  await append({ role: "system", content: "", metadata: { kind: "failed-turn" } });
  assert(!(await snapshot()).messages.some(message => message.recordUuid === records[0].uuid));
  for (const task of tasks) await replayFlag(task);
  const later = await processCommand("bg-demo", path, session, "later", "--command", shell("say", "later"));
  const mixed = await processCommand("materialize", path, session);
  assert.deepEqual(mixed.taskIds, ["shell-3"]);
  assert.deepEqual(mixed.wireOnlyTaskIds, ["shell-1", "shell-2"]);
  assert.equal(mixed.wireOnly, renderBackgroundProcessNotifications(tasks));

  const expanded = await delivered();
  assert.deepEqual(expanded.map(record => record.metadata?.taskIds), [["shell-1", "shell-2"], ["shell-3"]]);
  assert.equal(expanded[1].content, renderBackgroundProcessNotifications([later.task]));
  const redelivered = await processCommand("materialize", path, session);
  assert.deepEqual(redelivered.taskIds, []);
  assert.deepEqual(redelivered.wireOnlyTaskIds, mixed.wireOnlyTaskIds);
  assert.equal(redelivered.wireOnly, mixed.wireOnly);
  assert.deepEqual(await delivered(), expanded);

  await writeFile(join(dirname(statePath), "shell-4.json"), JSON.stringify({
    ...later.task, taskId: "shell-4", stdout: "x".repeat(cap + 1),
  }));
  await writeFile(join(dirname(statePath), "shell-5.json"), JSON.stringify({
    ...later.task, taskId: "shell-5", stderrTail: "x".repeat(8_193),
  }));
  await writeFile(join(dirname(statePath), "shell-6.json"), JSON.stringify({
    ...later.task, taskId: "shell-6", padding: "x".repeat(4 * 1024 * 1024),
  }));
  const remaining = (await processCommand("list", path, session)) as BackgroundProcessState[];
  assert.deepEqual(remaining.map(task => [task.taskId, task.notified]), [
    ["shell-1", false], ["shell-2", false], ["shell-3", true],
  ]);
}

async function loopLane(path: string) {
  const session = "real-shell";
  const startScript = join(temporary, "start.json");
  const resumeScript = join(temporary, "resume.json");
  const shellCall = { id: "real-shell-call", name: "shell_exec", arguments: JSON.stringify({ command: shell("say", "approved-real-host"), runInBackground: true }) };
  const response = (id: string, content: string, toolCalls: object[] = []) => ({ response: { id, content, toolCalls } });
  await writeFile(startScript, JSON.stringify({ rounds: [response("call", "", [shellCall])] }));
  await writeFile(resumeScript, JSON.stringify({ rounds: [
    response("read", "", [{ id: "read-shell", name: "shell_output", arguments: '{"taskId":"shell-1","wait":true}' }]),
    response("done", "Finished"),
  ] }));
  const flags = ["--shell-exec", "--real-shell"];
  const initial = await native(["loop", "run", path, "--session", session, "--engine", "runtime", "--prompt", "Run", "--script", startScript, "--permission-mode", "MOMENTUM", ...flags]);
  assert.equal(initial.result.kind, "needs_permission");
  const planHash = executionPlanHash(parseShellExecPlan(shellCall));
  assert.equal(initial.result.request.planHash, planHash);
  assert.equal(await Bun.file(join(path, "ran.txt")).exists(), false);
  const resume = ["loop", "resolve-permission", path, session, "--request-id", initial.result.request.id, "--script", resumeScript,
    "--decision", "allow_once", ...flags, "--plan-hash"];
  await native([...resume, "0".repeat(64)], "loop.permission_plan_changed");
  assert.equal(await Bun.file(join(path, "ran.txt")).exists(), false);
  const resolved = await native([...resume, planHash]);
  assert.equal(resolved.result.kind, "complete");
  assert.equal(await readFile(join(path, "ran.txt"), "utf8"), "approved-real-host");
  const started = resolved.events.find((event: { type: string; name: string }) => event.type === "tool_result" && event.name === "shell_exec");
  assert.equal(started.processEvent.status, "running");
  const snapshot = await loadSessionSnapshot(path, session, { synthesizeDanglingToolResults: false });
  const records = (kind: string) => snapshot.records.filter(record => record.metadata?.kind === kind);
  assert.equal(records("process-started").length, 1);
  assert.equal(records("process-started")[0].metadata?.planHash, planHash);
  const checkpoint = records("file-history-snapshot").at(-1)?.metadata?.snapshot as { taintedByHostProcess: boolean } | undefined;
  assert.equal(checkpoint?.taintedByHostProcess, true);
  assert.deepEqual(snapshot.records.find(record => record.role === "tool" && record.metadata?.toolCallId === shellCall.id)?.metadata?.processEvent, started.processEvent);
  assert.equal(records("background-process-completed").length, 1);
  assert.deepEqual(snapshot.messages.find(message => message.toolCallId === shellCall.id)?.toolProcessEvent,
    records("background-process-completed")[0].metadata?.processEvent);
  assert.equal(records("background-process-results").length, 1);
  assert(snapshot.messages.some(message => message.kind === "background-process-results" && message.content.includes("approved-real-host")));
  const rust = await native(["session", "snapshot", path, session]);
  assert.deepEqual(rust.messages, snapshot.messages);
}

try {
  await mkdir(bundle);
  await Promise.all([
    writeFile(fixture, fixtureSource),
    cp(resolve(repo, process.env.CARGO_TARGET_DIR ?? "target", "debug", binaryName), binary),
    ...["harness-manifest.json", "assets", "host-assets"].map(name => cp(join(repo, name), join(bundle, name), { recursive: true })),
  ]);
  await planLane();
  if (!windows) await rawPathLane();
  await directArgvLane(await project("direct-argv"));
  await captureLane(await project("capture"));
  for (const mode of ["timeout", "cancel", "exit"] as const) await treeLane(mode);
  const background = await project("background");
  await writeFile(join(background, "descendant.lock"), "x");
  await backgroundLane(background);
  await loopLane(await project("loop"));
  console.log("Rust process runtime, native tree cleanup, and background shell replay verified.");
} finally {
  await rm(temporary, { recursive: true, force: true });
}
