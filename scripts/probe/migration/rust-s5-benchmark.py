#!/usr/bin/env python3
"""Fair same-machine Linux/WSL TS vs Rust release benchmark for Prism Vesicle S5.

Reuses `local_provider.Provider` and Linux `/proc/<pid>/status` process-tree
VmRSS/VmHWM sampling (matching `scripts/probe/migration/resources.py`).
Stages both binaries into identical isolated portable directories with the same
V10 Harness bundle and isolated `VESICLE_CONFIG_DIR`, never contacts external
network endpoints, and retains all raw samples.

Usage:
  python3 scripts/probe/migration/rust-s5-benchmark.py \
    --ts-binary <path-to-ts-prism-vesicle> \
    --rust-binary <path-to-rust-prism-vesicle> \
    --out-dir <output-dir> \
    [--runs 5]
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import errno
import fcntl
import gzip
import hashlib
import io
import json
import math
import os
from pathlib import Path
import platform
import pty
import re
import select
import shutil
import signal
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import time
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parents[2]
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from local_provider import Provider  # noqa: E402

CSI_RE = re.compile(rb"\x1b\[[0-9:;<=>?]*[ -/]*[@-~]")
OSC_RE = re.compile(rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")

PTY_COLS = 80
PTY_ROWS = 24
SAMPLE_INTERVAL_SEC = 0.05
LARGE_DRAFT_MARKER = "LARGE_DRAFT_BENCHMARK_MARKER"
LARGE_DRAFT_TARGET_BYTES = 200 * 1024
SYNTHETIC_TURNS = 100
BENCH_SESSION_ID = "bench-100-turns"

# Compact brand mark rows rendered by both TS <Splash> and Rust render_splash at 80x24.
SPLASH_MARKERS = (
    "prism vesicle",
    ":-====-:",
    ".+**=----=**+.",
    "etl",
)

SHARED_CLI_COMMANDS: list[tuple[str, list[str]]] = [
    ("version", ["--version"]),
    ("doctor", ["doctor"]),
    ("assets_status", ["assets", "status"]),
    ("prompt_shape_etl", ["prompt", "shape", "--engine", "etl"]),
    ("skills_list", ["skills", "list"]),
    ("debug_markdown_runtime", ["debug", "markdown-runtime"]),
]


def sha256_file(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def gzip_size_bytes(path: Path) -> int:
    return len(gzip.compress(path.read_bytes(), mtime=0))


def shared_bundle_stats(repo_root: Path) -> dict[str, object]:
    """Compute deterministic ZIP and raw sizes of the shared V10 runtime bundle."""
    buf = io.BytesIO()
    raw_bytes = 0
    file_count = 0
    entries: list[tuple[str, Path]] = []

    manifest_path = repo_root / "harness-manifest.json"
    entries.append(("harness-manifest.json", manifest_path))
    for dirname in ("assets", "host-assets"):
        base = repo_root / dirname
        for file_path in sorted(p for p in base.rglob("*") if p.is_file()):
            rel = file_path.relative_to(repo_root).as_posix()
            entries.append((rel, file_path))

    entries.sort(key=lambda item: item[0])
    with zipfile.ZipFile(buf, mode="w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        for arcname, file_path in entries:
            data = file_path.read_bytes()
            raw_bytes += len(data)
            file_count += 1
            info = zipfile.ZipInfo(filename=arcname, date_time=(2026, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            zf.writestr(info, data)

    return {
        "zipBytes": len(buf.getvalue()),
        "rawBytes": raw_bytes,
        "fileCount": file_count,
        "manifestSha256": sha256_file(manifest_path),
    }


def visible_text(raw: bytes) -> str:
    stripped = OSC_RE.sub(b"", raw)
    stripped = CSI_RE.sub(b"", stripped)
    return stripped.decode("utf-8", errors="replace")


def has_marker(raw: bytes | bytearray, needle: str, since: int = 0) -> bool:
    haystack = visible_text(bytes(raw[since:])).lower()
    lower_needle = needle.lower()
    if lower_needle in haystack:
        return True
    # Ratatui differential rendering skips unchanged space cells via cursor
    # jumps; whitespace-collapsed comparison preserves exact non-space order.
    return re.sub(r"\s+", "", lower_needle) in re.sub(r"\s+", "", haystack)


def percentile(values: list[float], pct: float) -> float:
    if not values:
        raise ValueError("percentile requires at least one sample")
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (pct / 100.0) * (len(ordered) - 1)
    low = math.floor(rank)
    high = math.ceil(rank)
    if low == high:
        return ordered[low]
    weight = rank - low
    return ordered[low] + (ordered[high] - ordered[low]) * weight


def process_tree(root_pid: int) -> list[dict[str, object]]:
    """Read Linux /proc/<pid>/status for the full process tree rooted at root_pid."""
    rows: dict[int, dict[str, object]] = {}
    for status_path in Path("/proc").glob("[0-9]*/status"):
        try:
            fields = dict(
                line.split(":", 1)
                for line in status_path.read_text(encoding="utf-8", errors="replace").splitlines()
                if ":" in line
            )
            pid = int(status_path.parent.name)
            rows[pid] = {
                "pid": pid,
                "ppid": int(fields["PPid"].strip()),
                "name": fields["Name"].strip(),
                "rssKiB": int(fields.get("VmRSS", "0 kB").split()[0]),
                "hwmKiB": int(fields.get("VmHWM", "0 kB").split()[0]),
            }
        except (FileNotFoundError, ProcessLookupError, PermissionError, KeyError, ValueError):
            continue

    selected = {root_pid}
    while True:
        expanded = selected | {p for p, row in rows.items() if row["ppid"] in selected}
        if expanded == selected:
            break
        selected = expanded
    return [rows[p] for p in sorted(selected) if p in rows]


def kill_process_tree(root_pid: int, errors: list[str] | None = None) -> None:
    """Send SIGKILL to every PID in root_pid's process tree (descendants first)."""
    rows = process_tree(root_pid)
    # Kill descendants before ancestors so child processes are not orphaned.
    for row in reversed(rows):
        pid = int(row["pid"])
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        except OSError as exc:
            if errors is not None:
                errors.append(f"SIGKILL pid {pid}: {exc}")


def collect_host_metadata(repo_root: Path) -> dict[str, object]:
    cpu_fields = {}
    try:
        for line in Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="replace").splitlines():
            if ":" in line:
                key, value = line.split(":", 1)
                cpu_fields[key.strip()] = value.strip()
    except OSError:
        pass

    mem_total_kib = None
    try:
        for line in Path("/proc/meminfo").read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("MemTotal:"):
                mem_total_kib = int(line.split()[1])
                break
    except (OSError, ValueError):
        pass

    git_sha = None
    try:
        git_sha = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=repo_root, text=True, stderr=subprocess.DEVNULL
        ).strip()
    except (OSError, subprocess.SubprocessError):
        pass

    return {
        "timestampUtc": datetime.now(timezone.utc).isoformat(),
        "platform": platform.platform(),
        "machine": platform.machine(),
        "cpuModel": cpu_fields.get("model name", platform.processor()),
        "logicalCpus": os.cpu_count(),
        "systemMemoryKiB": mem_total_kib,
        "pythonVersion": platform.python_version(),
        "repoHeadSha": git_sha,
        "scriptSha256": sha256_file(Path(__file__).resolve()),
        "localProviderSha256": sha256_file(SCRIPT_DIR / "local_provider.py"),
    }


def stage_portable_bundle(stage_dir: Path, source_binary: Path, repo_root: Path) -> Path:
    stage_dir.mkdir(parents=True, exist_ok=True)
    staged_binary = stage_dir / "prism-vesicle"
    shutil.copy2(source_binary, staged_binary)
    staged_binary.chmod(0o755)
    shutil.copytree(repo_root / "assets", stage_dir / "assets")
    shutil.copytree(repo_root / "host-assets", stage_dir / "host-assets")
    shutil.copy2(repo_root / "harness-manifest.json", stage_dir / "harness-manifest.json")
    license_src = repo_root / "LICENSE"
    if license_src.is_file():
        shutil.copy2(license_src, stage_dir / "LICENSE")
    return staged_binary


def build_isolated_env(config_dir: Path, port: int) -> dict[str, str]:
    config_dir.mkdir(parents=True, exist_ok=True)
    (config_dir / "providers.yaml").write_text(
        f"""default:
  provider: fixture
  model: fixture-model
providers:
  fixture:
    protocol: openai-chat-compatible
    baseUrl: http://127.0.0.1:{port}/v1
    apiKeyEnv: BENCH_FIXTURE_KEY
    models:
      - id: fixture-model
        limits:
          contextWindow: 1000000
""",
        encoding="utf-8",
    )
    (config_dir / ".env").write_text("BENCH_FIXTURE_KEY=synthetic-bench-fixture-key\n", encoding="utf-8")
    (config_dir / "settings.yaml").write_text("version: 1\nsessionTitle: off\n", encoding="utf-8")

    env = {key: os.environ[key] for key in ("PATH", "LANG", "TMPDIR") if key in os.environ}
    env.update(
        TERM="xterm-256color",
        VESICLE_LANG="en",
        VESICLE_REDUCED_MOTION="1",
        VESICLE_CONFIG_DIR=str(config_dir),
        VESICLE_PROVIDERS_FILE=str(config_dir / "providers.yaml"),
        VESICLE_SETTINGS_FILE=str(config_dir / "settings.yaml"),
        VESICLE_MCP_FILE=str(config_dir / "absent-mcp.yaml"),
        VESICLE_QUALITY_FILE=str(config_dir / "absent-quality.yaml"),
        VESICLE_PERMISSIONS_FILE=str(config_dir / "absent-permissions.yaml"),
    )
    return env


def active_harness_identity(repo_root: Path) -> dict[str, str]:
    manifest_path = repo_root / "harness-manifest.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    driver = manifest["driver"]
    return {
        "packId": manifest["id"],
        "packVersion": manifest["version"],
        "sourceCommit": manifest["sourceCommit"],
        "manifestSha256": sha256_file(manifest_path),
        "adapterId": driver["adapterId"],
        "adapterVersion": driver["adapterVersion"],
        "adapterHash": driver["adapterHash"],
    }


def seed_100_turn_session(project_dir: Path, harness_identity: dict[str, str]) -> dict[str, object]:
    sessions_dir = project_dir / ".vesicle" / "sessions"
    sessions_dir.mkdir(parents=True, exist_ok=True)
    session_file = sessions_dir / f"{BENCH_SESSION_ID}.jsonl"
    records: list[dict[str, object]] = [
        {
            "uuid": "bench-root",
            "parentUuid": None,
            "ts": "2026-01-01T00:00:00.000Z",
            "sessionId": BENCH_SESSION_ID,
            "role": "system",
            "content": "Synthetic benchmark session root.",
            "metadata": {
                "engine": "etl",
                "harness": harness_identity,
            },
        }
    ]
    parent = "bench-root"
    for turn in range(SYNTHETIC_TURNS):
        user_uuid = f"bench-u-{turn:03d}"
        assistant_uuid = f"bench-a-{turn:03d}"
        records.append(
            {
                "uuid": user_uuid,
                "parentUuid": parent,
                "ts": f"2026-01-01T00:{turn // 60:02d}:{turn % 60:02d}.000Z",
                "sessionId": BENCH_SESSION_ID,
                "role": "user",
                "content": f"Turn {turn + 1} user prompt: 合成人物设定与章节草稿检查 " + ("synthetic benchmark context. " * 4),
            }
        )
        records.append(
            {
                "uuid": assistant_uuid,
                "parentUuid": user_uuid,
                "ts": f"2026-01-01T00:{turn // 60:02d}:{turn % 60:02d}.500Z",
                "sessionId": BENCH_SESSION_ID,
                "role": "assistant",
                "content": f"Turn {turn + 1} assistant reply: 角色弧线与世界观约束说明 " + ("structured narrative output. " * 6),
            }
        )
        parent = assistant_uuid

    serialized = "".join(json.dumps(rec, ensure_ascii=False) + "\n" for rec in records)
    session_file.write_text(serialized, encoding="utf-8")
    return {
        "sessionId": BENCH_SESSION_ID,
        "turns": SYNTHETIC_TURNS,
        "projectedMessages": SYNTHETIC_TURNS * 2,
        "records": len(records),
        "bytes": session_file.stat().st_size,
    }


def seed_large_workspace_file(project_dir: Path) -> dict[str, object]:
    ws_dir = project_dir / "workspace"
    ws_dir.mkdir(parents=True, exist_ok=True)
    draft_path = ws_dir / "large-draft.md"

    chunks = [
        f"# {LARGE_DRAFT_MARKER}\n\n",
        "Synthetic 200 KiB Markdown workspace artifact for fair TS vs Rust rendering & preview measurement.\n\n",
    ]
    section = 1
    while sum(len(part.encode("utf-8")) for part in chunks) < LARGE_DRAFT_TARGET_BYTES:
        chunks.append(
            f"## Chapter {section:03d} — 场景草稿与设定记录\n\n"
            f"- **Beat {section}.1**: Protagonist enters the archive chamber under cold lantern light.\n"
            f"- **Beat {section}.2**: 角色观察石壁上的铭文，并核对上一幕留下的线索。\n\n"
            f"> Quote {section}: \"Continuity across long drafts requires predictable memory and fast redraws.\"\n\n"
            f"```yaml\nchapter: {section}\nlocation: archive-wing-{section % 7}\nstatus: draft\n```\n\n"
        )
        section += 1

    content = "".join(chunks)
    draft_path.write_text(content, encoding="utf-8")
    return {
        "relativePath": "workspace/large-draft.md",
        "bytes": draft_path.stat().st_size,
        "sections": section - 1,
    }


def run_cli_command_once(binary: Path, args: list[str], cwd: Path, env: dict[str, str]) -> dict[str, object]:
    started = time.monotonic()
    completed = subprocess.run(
        [str(binary), *args],
        cwd=str(cwd),
        env=env,
        capture_output=True,
        timeout=30,
        check=False,
    )
    wall_ms = (time.monotonic() - started) * 1000.0
    if completed.returncode != 0:
        raise RuntimeError(
            f"CLI benchmark command failed ({binary.name} {' '.join(args)}): "
            f"exit={completed.returncode}\nstdout={completed.stdout.decode(errors='replace')}\n"
            f"stderr={completed.stderr.decode(errors='replace')}"
        )
    return {
        "wallMs": wall_ms,
        "exitCode": completed.returncode,
        "stdoutBytes": len(completed.stdout),
        "stdoutText": completed.stdout.decode("utf-8", errors="replace"),
    }


def benchmark_cli_command(
    binary: Path,
    args: list[str],
    cwd: Path,
    env: dict[str, str],
    warm_runs: int,
) -> tuple[dict[str, object], str]:
    first = run_cli_command_once(binary, args, cwd, env)
    warm_raw = [run_cli_command_once(binary, args, cwd, env) for _ in range(warm_runs)]
    warm_ms = [float(sample["wallMs"]) for sample in warm_raw]
    result = {
        "args": args,
        "firstRunMs": round(float(first["wallMs"]), 3),
        "warmRuns": warm_runs,
        "warmSamplesMs": [round(val, 3) for val in warm_ms],
        "warmMedianMs": round(statistics.median(warm_ms), 3),
        "warmP95Ms": round(percentile(warm_ms, 95.0), 3),
        "warmMinMs": round(min(warm_ms), 3),
        "warmMaxMs": round(max(warm_ms), 3),
        "warmMeanMs": round(statistics.mean(warm_ms), 3),
        "stdoutBytes": int(first["stdoutBytes"]),
    }
    return result, str(first["stdoutText"])


def sample_cli_peak_memory(
    binary: Path,
    args: list[str],
    cwd: Path,
    env: dict[str, str],
    timeout_sec: float = 30.0,
) -> dict[str, object]:
    """Sample peak VmRSS/VmHWM via /proc while running a CLI command once."""
    started = time.monotonic()
    deadline = started + timeout_sec
    proc = subprocess.Popen(
        [str(binary), *args],
        cwd=str(cwd),
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    peak_rss = 0
    peak_hwm = 0
    samples = 0
    try:
        while proc.poll() is None:
            if time.monotonic() > deadline:
                kill_process_tree(proc.pid)
                proc.kill()
                proc.wait(timeout=5)
                raise TimeoutError(
                    f"CLI memory probe timed out after {timeout_sec}s: {binary.name} {' '.join(args)}"
                )
            rows = process_tree(proc.pid)
            if rows:
                rss = sum(int(row["rssKiB"]) for row in rows)
                hwm = sum(int(row["hwmKiB"]) for row in rows)
                peak_rss = max(peak_rss, rss)
                peak_hwm = max(peak_hwm, hwm)
                samples += 1
            time.sleep(0.01)
        remaining = max(0.5, deadline - time.monotonic())
        stdout_bytes, stderr_bytes = proc.communicate(timeout=remaining)
    finally:
        if proc.poll() is None:
            kill_process_tree(proc.pid)
            proc.kill()
            proc.wait(timeout=5)
        if proc.stdout is not None:
            proc.stdout.close()
        if proc.stderr is not None:
            proc.stderr.close()

    wall_ms = (time.monotonic() - started) * 1000.0
    if proc.returncode != 0:
        raise RuntimeError(
            f"CLI memory probe failed ({binary.name} {' '.join(args)}): "
            f"exit={proc.returncode} stderr={stderr_bytes.decode(errors='replace')}"
        )
    return {
        "wallMs": round(wall_ms, 3),
        "stdoutBytes": len(stdout_bytes),
        "samples": samples,
        "maxTreeRssKiB": peak_rss if peak_rss > 0 else None,
        "maxTreeHwmKiB": peak_hwm if peak_hwm > 0 else None,
    }


class PtyBenchSession:
    def __init__(self, binary: Path, project: Path, env: dict[str, str], runtime_kind: str):
        self.runtime_kind = runtime_kind
        self.raw = bytearray()
        self.samples: list[dict[str, object]] = []
        self.phase = "startup"
        self.started = time.monotonic()
        self.last_sample = 0.0
        self.master: int | None = None
        self.child: subprocess.Popen[bytes] | None = None
        self._closed = False
        self._close_result: dict[str, object] | None = None

        master, slave = pty.openpty()
        self.master = master
        try:
            try:
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", PTY_ROWS, PTY_COLS, 0, 0))
                # Launch bare binary with cwd=project so BOTH TS and Rust run in-process
                # (passing a positional project arg makes TS spawn a second Bun process).
                # setsid acquires the controlling PTY without Python preexec_fn (unsafe with threads).
                self.child = subprocess.Popen(
                    ["setsid", "--ctty", "--wait", str(binary)],
                    cwd=str(project),
                    stdin=slave,
                    stdout=slave,
                    stderr=slave,
                    env=env,
                )
            finally:
                os.close(slave)
        except BaseException:
            if self.master is not None:
                os.close(self.master)
                self.master = None
            raise

    def tick(self) -> None:
        if self.master is None or self.child is None:
            return
        if select.select([self.master], [], [], 0.02)[0]:
            try:
                chunk = os.read(self.master, 65536)
                if chunk:
                    self.raw.extend(chunk)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
        now = time.monotonic()
        if now - self.last_sample >= SAMPLE_INTERVAL_SEC:
            rows = process_tree(self.child.pid)
            self.samples.append(
                {
                    "seconds": round(now - self.started, 3),
                    "phase": self.phase,
                    "treeRssKiB": sum(int(row["rssKiB"]) for row in rows),
                    "treeHwmKiB": sum(int(row["hwmKiB"]) for row in rows),
                    "processes": rows,
                }
            )
            self.last_sample = now

    def wait_until(self, predicate, timeout: float = 20.0, label: str = "marker") -> float:
        assert self.child is not None
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            self.tick()
            if predicate():
                return (time.monotonic() - self.started) * 1000.0
            if self.child.poll() is not None:
                tail = visible_text(bytes(self.raw[-1200:]))
                raise RuntimeError(
                    f"{self.runtime_kind} TUI exited early (code={self.child.returncode}) "
                    f"during {self.phase} waiting for {label}; tail={tail!r}"
                )
        tail = visible_text(bytes(self.raw[-1200:]))
        raise RuntimeError(
            f"{self.runtime_kind} TUI timed out after {timeout}s in {self.phase} "
            f"waiting for {label}; tail={tail!r}"
        )

    def hold(self, seconds: float) -> None:
        assert self.child is not None
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.tick()
            if self.child.poll() is not None:
                tail = visible_text(bytes(self.raw[-1200:]))
                raise RuntimeError(
                    f"{self.runtime_kind} TUI exited unexpectedly during {self.phase} hold "
                    f"(code={self.child.returncode}); tail={tail!r}"
                )

    def send(self, data: str) -> None:
        assert self.master is not None
        os.write(self.master, data.encode("utf-8"))

    def wait_input_ready(self) -> None:
        """Confirm the TUI composer accepts live keystrokes before submitting prompts/commands."""
        before = len(self.raw)
        self.send("Z")
        self.wait_until(
            lambda: has_marker(self.raw, "Z", since=before),
            timeout=10.0,
            label="composer input readiness",
        )
        self.send("\x7f")
        self.hold(0.1)

    def send_command(self, text: str) -> tuple[float, int]:
        self.send(text)
        self.hold(0.12)
        before_submit = len(self.raw)
        submit_started = time.monotonic()
        self.send("\r")
        return submit_started, before_submit

    def wait_startup_and_ready(self) -> dict[str, float]:
        assert self.master is not None
        first_frame_ms = self.wait_until(
            lambda: any(has_marker(self.raw, marker) for marker in SPLASH_MARKERS),
            timeout=20.0,
            label="first frame",
        )
        self.wait_until(
            lambda: not (termios.tcgetattr(self.master)[3] & termios.ECHO),
            timeout=10.0,
            label="raw-mode terminal setup",
        )
        # Symmetrically dismiss splash on BOTH TS and Rust whenever the main
        # Chat header ("etl") has not yet appeared.
        if not has_marker(self.raw, "etl"):
            after_splash = len(self.raw)
            self.send(" ")
            ready_ms = self.wait_until(
                lambda: has_marker(self.raw, "etl", since=after_splash)
                or has_marker(self.raw, "fixture/fixture-model", since=after_splash),
                timeout=10.0,
                label=f"{self.runtime_kind} main screen after splash dismiss",
            )
        else:
            ready_ms = (time.monotonic() - self.started) * 1000.0
        return {
            "firstFrameMs": round(first_frame_ms, 3),
            "readyMs": round(ready_ms, 3),
        }

    def close(self) -> dict[str, object]:
        if self._closed and self._close_result is not None:
            return self._close_result

        self.phase = "exit"
        exit_started = time.monotonic()
        errors: list[str] = []
        forced = False
        code = self.child.poll() if self.child is not None else None
        try:
            if self.child is not None and code is None and self.master is not None:
                if self.runtime_kind == "ts":
                    self.send("\x11")  # Ctrl+Q cleanly exits TS TUI
                    deadline = time.monotonic() + 1.0
                    while self.child.poll() is None and time.monotonic() < deadline:
                        self.tick()
                    if self.child.poll() is None:
                        self.send("\x03")
                        self.hold_exit_wait(0.35)
                        if self.child.poll() is None:
                            self.send("\x03")
                else:
                    # Rust TUI uses double Ctrl+C for clean exit.
                    before_ctrl_c = len(self.raw)
                    self.send("\x03")
                    deadline = time.monotonic() + 0.6
                    while self.child.poll() is None and time.monotonic() < deadline:
                        self.tick()
                        if has_marker(self.raw, "ctrl+c", since=before_ctrl_c):
                            break
                    if self.child.poll() is None:
                        self.send("\x03")

                deadline = time.monotonic() + 10.0
                while self.child.poll() is None and time.monotonic() < deadline:
                    self.tick()
        except BaseException as exc:
            errors.append(f"{type(exc).__name__}: {exc}")
        finally:
            if self.child is not None:
                forced = self.child.poll() is None
                if forced:
                    kill_process_tree(self.child.pid, errors)
                    try:
                        self.child.kill()
                    except OSError as exc:
                        errors.append(str(exc))
                try:
                    code = self.child.wait(timeout=5)
                except BaseException as exc:
                    errors.append(f"{type(exc).__name__}: {exc}")
            if self.master is not None:
                try:
                    os.close(self.master)
                except OSError as exc:
                    errors.append(str(exc))
                self.master = None

        self._closed = True
        self._close_result = {
            "exitCode": code,
            "forcedCleanup": forced,
            "cleanupErrors": errors,
            "exitMs": round((time.monotonic() - exit_started) * 1000.0, 3),
        }
        return self._close_result

    def hold_exit_wait(self, seconds: float) -> None:
        assert self.child is not None
        deadline = time.monotonic() + seconds
        while self.child.poll() is None and time.monotonic() < deadline:
            self.tick()


def summarize_pty_samples(samples: list[dict[str, object]], phase_filter: str | None = None) -> dict[str, object]:
    all_rss = [int(s["treeRssKiB"]) for s in samples if int(s["treeRssKiB"]) > 0]
    all_hwm = [int(s["treeHwmKiB"]) for s in samples if int(s["treeHwmKiB"]) > 0]
    phase_rss = [
        int(s["treeRssKiB"])
        for s in samples
        if int(s["treeRssKiB"]) > 0 and (phase_filter is None or s["phase"] == phase_filter)
    ]
    return {
        "sampleCount": len(samples),
        "phaseMedianTreeRssKiB": round(statistics.median(phase_rss), 1) if phase_rss else None,
        "maxTreeRssKiB": max(all_rss) if all_rss else None,
        "maxTreeHwmKiB": max(all_hwm) if all_hwm else None,
    }


def run_pty_fresh_idle(binary: Path, project: Path, env: dict[str, str], runtime_kind: str) -> dict[str, object]:
    project.mkdir(parents=True, exist_ok=True)
    session = PtyBenchSession(binary, project, env, runtime_kind)
    try:
        startup = session.wait_startup_and_ready()
        session.phase = "idle"
        session.hold(1.5)
        teardown = session.close()
    finally:
        session.close()

    if teardown["forcedCleanup"] or teardown["exitCode"] != 0:
        raise RuntimeError(f"{runtime_kind} fresh-idle TUI did not exit cleanly: {teardown}")

    mem = summarize_pty_samples(session.samples, phase_filter="idle")
    return {
        **startup,
        "idleHoldSec": 1.5,
        "idleMedianTreeRssKiB": mem["phaseMedianTreeRssKiB"],
        "maxTreeRssKiB": mem["maxTreeRssKiB"],
        "maxTreeHwmKiB": mem["maxTreeHwmKiB"],
        "teardown": teardown,
        "samples": session.samples,
    }


def run_pty_stream_and_cancel(
    binary: Path,
    project: Path,
    config_dir: Path,
    runtime_kind: str,
) -> dict[str, object]:
    """Measure live SSE streaming and Esc cancellation against a fresh local_provider.Provider."""
    project.mkdir(parents=True, exist_ok=True)
    stream_provider = Provider()
    try:
        stream_env = build_isolated_env(config_dir, stream_provider.port)
        session = PtyBenchSession(binary, project, stream_env, runtime_kind)
        try:
            startup = session.wait_startup_and_ready()
            session.wait_input_ready()

            session.phase = "stream"
            stream_started, before_stream = session.send_command("stream-probe")
            session.wait_until(
                lambda: has_marker(session.raw, "STREAM_BEGIN", since=before_stream),
                timeout=20.0,
                label="STREAM_BEGIN",
            )
            stream_first_ms = (time.monotonic() - stream_started) * 1000.0
            session.wait_until(
                lambda: has_marker(session.raw, "STREAM_END", since=before_stream),
                timeout=20.0,
                label="STREAM_END",
            )
            stream_completed_ms = (time.monotonic() - stream_started) * 1000.0
            session.hold(0.5)

            session.phase = "cancel"
            _, before_cancel = session.send_command("cancel-probe")
            session.wait_until(
                lambda: has_marker(session.raw, "CANCEL_BEGIN", since=before_cancel),
                timeout=20.0,
                label="CANCEL_BEGIN",
            )
            cancel_started = time.monotonic()
            session.send("\x1b")  # Esc cancels active stream
            session.wait_until(
                stream_provider.cancel_closed.is_set,
                timeout=10.0,
                label="provider SSE disconnect after Esc",
            )
            cancel_conn_closed_ms = (time.monotonic() - cancel_started) * 1000.0

            before_ready_input = len(session.raw)
            session.send("CANCEL_INPUT_READY")
            session.wait_until(
                lambda: has_marker(session.raw, "CANCEL_INPUT_READY", since=before_ready_input),
                timeout=10.0,
                label="CANCEL_INPUT_READY echo after cancel",
            )
            cancel_input_ms = (time.monotonic() - cancel_started) * 1000.0
            session.send("\x7f" * len("CANCEL_INPUT_READY"))
            session.hold(0.5)
            teardown = session.close()
        finally:
            session.close()
    finally:
        stream_provider.close()

    if stream_provider.errors or len(stream_provider.requests) != 2:
        raise RuntimeError(
            f"{runtime_kind} stream/cancel provider contract failed: "
            f"requests={len(stream_provider.requests)}, errors={stream_provider.errors}"
        )
    if teardown["forcedCleanup"] or teardown["exitCode"] != 0:
        raise RuntimeError(f"{runtime_kind} stream/cancel TUI did not exit cleanly: {teardown}")

    stream_mem = summarize_pty_samples(session.samples, phase_filter="stream")
    cancel_mem = summarize_pty_samples(session.samples, phase_filter="cancel")
    return {
        "startup": startup,
        "providerRequests": len(stream_provider.requests),
        "streamFirstObservedMs": round(stream_first_ms, 3),
        "streamCompletedMs": round(stream_completed_ms, 3),
        "cancelConnectionClosedMs": round(cancel_conn_closed_ms, 3),
        "cancelInputObservedMs": round(cancel_input_ms, 3),
        "streamMedianTreeRssKiB": stream_mem["phaseMedianTreeRssKiB"],
        "cancelMedianTreeRssKiB": cancel_mem["phaseMedianTreeRssKiB"],
        "maxTreeRssKiB": stream_mem["maxTreeRssKiB"],
        "maxTreeHwmKiB": stream_mem["maxTreeHwmKiB"],
        "teardown": teardown,
        "samples": session.samples,
    }


def run_pty_100_turn_resume(
    binary: Path,
    project: Path,
    env: dict[str, str],
    runtime_kind: str,
    harness_identity: dict[str, str],
) -> dict[str, object]:
    project.mkdir(parents=True, exist_ok=True)
    seed_meta = seed_100_turn_session(project, harness_identity)
    session = PtyBenchSession(binary, project, env, runtime_kind)
    try:
        startup = session.wait_startup_and_ready()
        session.wait_input_ready()
        session.phase = "resume"
        resume_started, before_resume = session.send_command(f"/resume {BENCH_SESSION_ID}")
        session.wait_until(
            lambda: has_marker(session.raw, "resumed session", since=before_resume),
            timeout=20.0,
            label="100-turn resume confirmation",
        )
        resume_observed_ms = (time.monotonic() - resume_started) * 1000.0
        session.phase = "post_resume_idle"
        session.hold(1.5)
        teardown = session.close()
    finally:
        session.close()

    if teardown["forcedCleanup"] or teardown["exitCode"] != 0:
        raise RuntimeError(f"{runtime_kind} 100-turn resume TUI did not exit cleanly: {teardown}")

    mem = summarize_pty_samples(session.samples, phase_filter="post_resume_idle")
    return {
        **seed_meta,
        "startup": startup,
        "resumeObservedMs": round(resume_observed_ms, 3),
        "postResumeMedianTreeRssKiB": mem["phaseMedianTreeRssKiB"],
        "maxTreeRssKiB": mem["maxTreeRssKiB"],
        "maxTreeHwmKiB": mem["maxTreeHwmKiB"],
        "teardown": teardown,
        "samples": session.samples,
    }


def run_pty_large_workspace(binary: Path, project: Path, env: dict[str, str], runtime_kind: str) -> dict[str, object]:
    project.mkdir(parents=True, exist_ok=True)
    file_meta = seed_large_workspace_file(project)
    session = PtyBenchSession(binary, project, env, runtime_kind)
    try:
        startup = session.wait_startup_and_ready()
        session.wait_input_ready()
        session.phase = "workspace_load"
        load_started, before_cmd = session.send_command("/artifact workspace/large-draft.md")
        session.wait_until(
            lambda: has_marker(session.raw, LARGE_DRAFT_MARKER, since=before_cmd),
            timeout=20.0,
            label="200 KiB workspace artifact content render",
        )
        load_observed_ms = (time.monotonic() - load_started) * 1000.0
        session.phase = "post_load_idle"
        session.hold(1.0)
        teardown = session.close()
    finally:
        session.close()

    if teardown["forcedCleanup"] or teardown["exitCode"] != 0:
        raise RuntimeError(f"{runtime_kind} large-workspace TUI did not exit cleanly: {teardown}")

    mem = summarize_pty_samples(session.samples, phase_filter="post_load_idle")
    return {
        **file_meta,
        "startup": startup,
        "workspaceLoadObservedMs": round(load_observed_ms, 3),
        "postLoadMedianTreeRssKiB": mem["phaseMedianTreeRssKiB"],
        "maxTreeRssKiB": mem["maxTreeRssKiB"],
        "maxTreeHwmKiB": mem["maxTreeHwmKiB"],
        "teardown": teardown,
        "samples": session.samples,
    }


def ratio_and_delta(ts_val: float | int | None, rust_val: float | int | None) -> dict[str, float | None]:
    if ts_val is None or rust_val is None or ts_val == 0:
        return {"ts": ts_val, "rust": rust_val, "rustToTsRatio": None, "delta": None}
    return {
        "ts": ts_val,
        "rust": rust_val,
        "rustToTsRatio": round(float(rust_val) / float(ts_val), 4),
        "delta": round(float(rust_val) - float(ts_val), 3),
    }


def fmt_mb(num_bytes: int) -> str:
    return f"{num_bytes / (1024 * 1024):.2f} MiB ({num_bytes:,} B)"


def fmt_kib(kib: float | int | None) -> str:
    if kib is None:
        return "n/a"
    return f"{kib / 1024:.1f} MiB ({int(round(kib)):,} KiB)"


def fmt_ms(ms: float | None) -> str:
    if ms is None:
        return "n/a"
    return f"{ms:.1f} ms"


def fmt_ratio(ratio: float | None) -> str:
    if ratio is None:
        return "n/a"
    if 0 < ratio < 0.01:
        return f"{ratio:.3f}x"
    return f"{ratio:.2f}x"


def build_summary(raw: dict[str, object]) -> dict[str, object]:
    ts = raw["runtimes"]["ts"]
    rs = raw["runtimes"]["rust"]

    cli_summary: dict[str, object] = {}
    for key, _ in SHARED_CLI_COMMANDS:
        ts_cmd = ts["cli"][key]
        rs_cmd = rs["cli"][key]
        cli_summary[key] = {
            "args": ts_cmd["args"],
            "firstRunMs": ratio_and_delta(ts_cmd["firstRunMs"], rs_cmd["firstRunMs"]),
            "warmMedianMs": ratio_and_delta(ts_cmd["warmMedianMs"], rs_cmd["warmMedianMs"]),
            "warmP95Ms": ratio_and_delta(ts_cmd["warmP95Ms"], rs_cmd["warmP95Ms"]),
        }

    return {
        "schemaVersion": 1,
        "host": raw["host"],
        "warmRuns": raw["warmRuns"],
        "sharedBundle": raw["sharedBundle"],
        "footprint": {
            "tsVersion": ts["footprint"]["version"],
            "rustVersion": rs["footprint"]["version"],
            "tsBinarySha256": ts["footprint"]["binarySha256"],
            "rustBinarySha256": rs["footprint"]["binarySha256"],
            "binaryBytes": ratio_and_delta(ts["footprint"]["binaryBytes"], rs["footprint"]["binaryBytes"]),
            "binaryGzipBytes": ratio_and_delta(ts["footprint"]["binaryGzipBytes"], rs["footprint"]["binaryGzipBytes"]),
        },
        "cli": cli_summary,
        "pty": {
            "freshIdle": {
                "firstFrameMs": ratio_and_delta(ts["pty"]["freshIdle"]["firstFrameMs"], rs["pty"]["freshIdle"]["firstFrameMs"]),
                "readyMs": ratio_and_delta(ts["pty"]["freshIdle"]["readyMs"], rs["pty"]["freshIdle"]["readyMs"]),
                "idleMedianTreeRssKiB": ratio_and_delta(
                    ts["pty"]["freshIdle"]["idleMedianTreeRssKiB"], rs["pty"]["freshIdle"]["idleMedianTreeRssKiB"]
                ),
                "maxTreeRssKiB": ratio_and_delta(ts["pty"]["freshIdle"]["maxTreeRssKiB"], rs["pty"]["freshIdle"]["maxTreeRssKiB"]),
                "maxTreeHwmKiB": ratio_and_delta(ts["pty"]["freshIdle"]["maxTreeHwmKiB"], rs["pty"]["freshIdle"]["maxTreeHwmKiB"]),
            },
            "streamAndCancel": {
                "streamFirstObservedMs": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["streamFirstObservedMs"],
                    rs["pty"]["streamAndCancel"]["streamFirstObservedMs"],
                ),
                "streamCompletedMs": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["streamCompletedMs"],
                    rs["pty"]["streamAndCancel"]["streamCompletedMs"],
                ),
                "cancelConnectionClosedMs": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["cancelConnectionClosedMs"],
                    rs["pty"]["streamAndCancel"]["cancelConnectionClosedMs"],
                ),
                "cancelInputObservedMs": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["cancelInputObservedMs"],
                    rs["pty"]["streamAndCancel"]["cancelInputObservedMs"],
                ),
                "streamMedianTreeRssKiB": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["streamMedianTreeRssKiB"],
                    rs["pty"]["streamAndCancel"]["streamMedianTreeRssKiB"],
                ),
                "cancelMedianTreeRssKiB": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["cancelMedianTreeRssKiB"],
                    rs["pty"]["streamAndCancel"]["cancelMedianTreeRssKiB"],
                ),
                "maxTreeRssKiB": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["maxTreeRssKiB"],
                    rs["pty"]["streamAndCancel"]["maxTreeRssKiB"],
                ),
                "maxTreeHwmKiB": ratio_and_delta(
                    ts["pty"]["streamAndCancel"]["maxTreeHwmKiB"],
                    rs["pty"]["streamAndCancel"]["maxTreeHwmKiB"],
                ),
            },
            "resume100Turns": {
                "turns": SYNTHETIC_TURNS,
                "projectedMessages": SYNTHETIC_TURNS * 2,
                "resumeObservedMs": ratio_and_delta(
                    ts["pty"]["resume100Turns"]["resumeObservedMs"], rs["pty"]["resume100Turns"]["resumeObservedMs"]
                ),
                "postResumeMedianTreeRssKiB": ratio_and_delta(
                    ts["pty"]["resume100Turns"]["postResumeMedianTreeRssKiB"],
                    rs["pty"]["resume100Turns"]["postResumeMedianTreeRssKiB"],
                ),
                "maxTreeRssKiB": ratio_and_delta(
                    ts["pty"]["resume100Turns"]["maxTreeRssKiB"], rs["pty"]["resume100Turns"]["maxTreeRssKiB"]
                ),
                "maxTreeHwmKiB": ratio_and_delta(
                    ts["pty"]["resume100Turns"]["maxTreeHwmKiB"], rs["pty"]["resume100Turns"]["maxTreeHwmKiB"]
                ),
            },
            "largeWorkspace200k": {
                "fileBytes": ts["pty"]["largeWorkspace200k"]["bytes"],
                "workspaceLoadObservedMs": ratio_and_delta(
                    ts["pty"]["largeWorkspace200k"]["workspaceLoadObservedMs"],
                    rs["pty"]["largeWorkspace200k"]["workspaceLoadObservedMs"],
                ),
                "postLoadMedianTreeRssKiB": ratio_and_delta(
                    ts["pty"]["largeWorkspace200k"]["postLoadMedianTreeRssKiB"],
                    rs["pty"]["largeWorkspace200k"]["postLoadMedianTreeRssKiB"],
                ),
                "maxTreeRssKiB": ratio_and_delta(
                    ts["pty"]["largeWorkspace200k"]["maxTreeRssKiB"], rs["pty"]["largeWorkspace200k"]["maxTreeRssKiB"]
                ),
                "maxTreeHwmKiB": ratio_and_delta(
                    ts["pty"]["largeWorkspace200k"]["maxTreeHwmKiB"], rs["pty"]["largeWorkspace200k"]["maxTreeHwmKiB"]
                ),
            },
        },
        "cliArtifactPreview200k": {
            "ts": ts["cliArtifactPreview200k"],
            "rust": rs["cliArtifactPreview200k"],
        },
        "offlineProviderRequests": raw["offlineProviderRequests"],
    }


def render_markdown(summary: dict[str, object]) -> str:
    host = summary["host"]
    fp = summary["footprint"]
    bundle = summary["sharedBundle"]
    cli = summary["cli"]
    pty_s = summary["pty"]
    sc = pty_s["streamAndCancel"]
    rs_preview = summary["cliArtifactPreview200k"]["rust"]

    lines = [
        "# Prism Vesicle S5 Fair TS vs Rust Release Benchmark",
        "",
        "## Host & Binary Provenance",
        "",
        "| Field | Value |",
        "| --- | --- |",
        f"| Measured UTC | `{host['timestampUtc']}` |",
        f"| Platform | `{host['platform']}` (`{host['machine']}`) |",
        f"| CPU | `{host['cpuModel']}` ({host['logicalCpus']} logical CPUs) |",
        f"| System RAM | {fmt_kib(host['systemMemoryKiB'])} |",
        f"| Repo HEAD | `{host['repoHeadSha'] or 'unknown'}` |",
        f"| TS Binary | `{fp['tsVersion']}` (`{fp['tsBinarySha256'][:16]}…`) |",
        f"| Rust Binary | `{fp['rustVersion']}` (`{fp['rustBinarySha256'][:16]}…`) |",
        f"| Shared Harness Manifest | `{bundle['manifestSha256'][:16]}…` ({bundle['fileCount']} files) |",
        f"| Warm CLI Runs (`--runs`) | `{summary['warmRuns']}` |",
        f"| Offline Scenario Provider Calls | `{summary['offlineProviderRequests']}` (loopback only) |",
        "",
        "## 1. Artifact Footprint",
        "",
        "| Artifact | TS | Rust | Rust / TS |",
        "| --- | ---: | ---: | ---: |",
        f"| Standalone binary (raw) | {fmt_mb(fp['binaryBytes']['ts'])} | {fmt_mb(fp['binaryBytes']['rust'])} | {fmt_ratio(fp['binaryBytes']['rustToTsRatio'])} |",
        f"| Standalone binary (gzip) | {fmt_mb(fp['binaryGzipBytes']['ts'])} | {fmt_mb(fp['binaryGzipBytes']['rust'])} | {fmt_ratio(fp['binaryGzipBytes']['rustToTsRatio'])} |",
        f"| Shared bundle (`assets` + `host-assets` + manifest zip) | {fmt_mb(bundle['zipBytes'])} | {fmt_mb(bundle['zipBytes'])} | 1.00x (identical) |",
        "",
        "## 2. CLI Latency (First Run [process-cold, page cache warm after staging] vs Warm Median / P95)",
        "",
        "| Command | TS First Run (process-cold, page cache warm after staging) | Rust First Run (process-cold, page cache warm after staging) | First-Run Ratio | TS Warm Median | Rust Warm Median | Warm Ratio | TS Warm P95 | Rust Warm P95 |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    for key, _ in SHARED_CLI_COMMANDS:
        item = cli[key]
        cmd_label = "`" + " ".join(item["args"]) + "`"
        lines.append(
            f"| {cmd_label} "
            f"| {fmt_ms(item['firstRunMs']['ts'])} "
            f"| {fmt_ms(item['firstRunMs']['rust'])} "
            f"| {fmt_ratio(item['firstRunMs']['rustToTsRatio'])} "
            f"| {fmt_ms(item['warmMedianMs']['ts'])} "
            f"| {fmt_ms(item['warmMedianMs']['rust'])} "
            f"| {fmt_ratio(item['warmMedianMs']['rustToTsRatio'])} "
            f"| {fmt_ms(item['warmP95Ms']['ts'])} "
            f"| {fmt_ms(item['warmP95Ms']['rust'])} |"
        )

    lines.extend(
        [
            "",
            "### 200 KiB Workspace File CLI Preview (`artifact preview workspace/large-draft.md`)",
            "",
            "- **TS**: Not exposed as a standalone CLI subcommand in TS (`src/cli/main.ts`); interactive `/artifact` loading is measured head-to-head in Section 3 below.",
            f"- **Rust**: first run `{fmt_ms(rs_preview['latency']['firstRunMs'])}`, warm median `{fmt_ms(rs_preview['latency']['warmMedianMs'])}`, warm p95 `{fmt_ms(rs_preview['latency']['warmP95Ms'])}`, sampled peak tree RSS `{fmt_kib(rs_preview['memoryProbe']['maxTreeRssKiB'])}`, peak tree VmHWM `{fmt_kib(rs_preview['memoryProbe']['maxTreeHwmKiB'])}`.",
            "",
            "## 3. Live 80x24 PTY Interactive Resource Profile",
            "",
            "| Scenario & Metric | TS | Rust | Rust / TS |",
            "| --- | ---: | ---: | ---: |",
            f"| Fresh startup: first frame | {fmt_ms(pty_s['freshIdle']['firstFrameMs']['ts'])} | {fmt_ms(pty_s['freshIdle']['firstFrameMs']['rust'])} | {fmt_ratio(pty_s['freshIdle']['firstFrameMs']['rustToTsRatio'])} |",
            f"| Fresh startup: ready (main Chat view) | {fmt_ms(pty_s['freshIdle']['readyMs']['ts'])} | {fmt_ms(pty_s['freshIdle']['readyMs']['rust'])} | {fmt_ratio(pty_s['freshIdle']['readyMs']['rustToTsRatio'])} |",
            f"| Fresh startup + 1.5s idle: median tree RSS | {fmt_kib(pty_s['freshIdle']['idleMedianTreeRssKiB']['ts'])} | {fmt_kib(pty_s['freshIdle']['idleMedianTreeRssKiB']['rust'])} | {fmt_ratio(pty_s['freshIdle']['idleMedianTreeRssKiB']['rustToTsRatio'])} |",
            f"| Fresh startup + 1.5s idle: peak tree RSS | {fmt_kib(pty_s['freshIdle']['maxTreeRssKiB']['ts'])} | {fmt_kib(pty_s['freshIdle']['maxTreeRssKiB']['rust'])} | {fmt_ratio(pty_s['freshIdle']['maxTreeRssKiB']['rustToTsRatio'])} |",
            f"| Fresh startup + 1.5s idle: peak tree VmHWM | {fmt_kib(pty_s['freshIdle']['maxTreeHwmKiB']['ts'])} | {fmt_kib(pty_s['freshIdle']['maxTreeHwmKiB']['rust'])} | {fmt_ratio(pty_s['freshIdle']['maxTreeHwmKiB']['rustToTsRatio'])} |",
            f"| SSE stream (`stream-probe`): first token observed | {fmt_ms(sc['streamFirstObservedMs']['ts'])} | {fmt_ms(sc['streamFirstObservedMs']['rust'])} | {fmt_ratio(sc['streamFirstObservedMs']['rustToTsRatio'])} |",
            f"| SSE stream (`stream-probe`): completed (80 chunks) | {fmt_ms(sc['streamCompletedMs']['ts'])} | {fmt_ms(sc['streamCompletedMs']['rust'])} | {fmt_ratio(sc['streamCompletedMs']['rustToTsRatio'])} |",
            f"| SSE cancel (`Esc` on `cancel-probe`): provider disconnect | {fmt_ms(sc['cancelConnectionClosedMs']['ts'])} | {fmt_ms(sc['cancelConnectionClosedMs']['rust'])} | {fmt_ratio(sc['cancelConnectionClosedMs']['rustToTsRatio'])} |",
            f"| SSE cancel (`Esc` on `cancel-probe`): composer input ready | {fmt_ms(sc['cancelInputObservedMs']['ts'])} | {fmt_ms(sc['cancelInputObservedMs']['rust'])} | {fmt_ratio(sc['cancelInputObservedMs']['rustToTsRatio'])} |",
            f"| SSE stream/cancel: stream median tree RSS | {fmt_kib(sc['streamMedianTreeRssKiB']['ts'])} | {fmt_kib(sc['streamMedianTreeRssKiB']['rust'])} | {fmt_ratio(sc['streamMedianTreeRssKiB']['rustToTsRatio'])} |",
            f"| SSE stream/cancel: cancel median tree RSS | {fmt_kib(sc['cancelMedianTreeRssKiB']['ts'])} | {fmt_kib(sc['cancelMedianTreeRssKiB']['rust'])} | {fmt_ratio(sc['cancelMedianTreeRssKiB']['rustToTsRatio'])} |",
            f"| SSE stream/cancel: peak tree RSS | {fmt_kib(sc['maxTreeRssKiB']['ts'])} | {fmt_kib(sc['maxTreeRssKiB']['rust'])} | {fmt_ratio(sc['maxTreeRssKiB']['rustToTsRatio'])} |",
            f"| SSE stream/cancel: peak tree VmHWM | {fmt_kib(sc['maxTreeHwmKiB']['ts'])} | {fmt_kib(sc['maxTreeHwmKiB']['rust'])} | {fmt_ratio(sc['maxTreeHwmKiB']['rustToTsRatio'])} |",
            f"| 100-turn (200-msg) resume: observed latency | {fmt_ms(pty_s['resume100Turns']['resumeObservedMs']['ts'])} | {fmt_ms(pty_s['resume100Turns']['resumeObservedMs']['rust'])} | {fmt_ratio(pty_s['resume100Turns']['resumeObservedMs']['rustToTsRatio'])} |",
            f"| 100-turn resume: post-resume median tree RSS | {fmt_kib(pty_s['resume100Turns']['postResumeMedianTreeRssKiB']['ts'])} | {fmt_kib(pty_s['resume100Turns']['postResumeMedianTreeRssKiB']['rust'])} | {fmt_ratio(pty_s['resume100Turns']['postResumeMedianTreeRssKiB']['rustToTsRatio'])} |",
            f"| 100-turn resume: peak tree RSS | {fmt_kib(pty_s['resume100Turns']['maxTreeRssKiB']['ts'])} | {fmt_kib(pty_s['resume100Turns']['maxTreeRssKiB']['rust'])} | {fmt_ratio(pty_s['resume100Turns']['maxTreeRssKiB']['rustToTsRatio'])} |",
            f"| 100-turn resume: peak tree VmHWM | {fmt_kib(pty_s['resume100Turns']['maxTreeHwmKiB']['ts'])} | {fmt_kib(pty_s['resume100Turns']['maxTreeHwmKiB']['rust'])} | {fmt_ratio(pty_s['resume100Turns']['maxTreeHwmKiB']['rustToTsRatio'])} |",
            f"| 200 KiB workspace `/artifact`: observed load | {fmt_ms(pty_s['largeWorkspace200k']['workspaceLoadObservedMs']['ts'])} | {fmt_ms(pty_s['largeWorkspace200k']['workspaceLoadObservedMs']['rust'])} | {fmt_ratio(pty_s['largeWorkspace200k']['workspaceLoadObservedMs']['rustToTsRatio'])} |",
            f"| 200 KiB workspace `/artifact`: post-load median tree RSS | {fmt_kib(pty_s['largeWorkspace200k']['postLoadMedianTreeRssKiB']['ts'])} | {fmt_kib(pty_s['largeWorkspace200k']['postLoadMedianTreeRssKiB']['rust'])} | {fmt_ratio(pty_s['largeWorkspace200k']['postLoadMedianTreeRssKiB']['rustToTsRatio'])} |",
            f"| 200 KiB workspace `/artifact`: peak tree RSS | {fmt_kib(pty_s['largeWorkspace200k']['maxTreeRssKiB']['ts'])} | {fmt_kib(pty_s['largeWorkspace200k']['maxTreeRssKiB']['rust'])} | {fmt_ratio(pty_s['largeWorkspace200k']['maxTreeRssKiB']['rustToTsRatio'])} |",
            f"| 200 KiB workspace `/artifact`: peak tree VmHWM | {fmt_kib(pty_s['largeWorkspace200k']['maxTreeHwmKiB']['ts'])} | {fmt_kib(pty_s['largeWorkspace200k']['maxTreeHwmKiB']['rust'])} | {fmt_ratio(pty_s['largeWorkspace200k']['maxTreeHwmKiB']['rustToTsRatio'])} |",
            "",
            "## Methodology & Caveats",
            "",
            "- Both binaries were staged into identical isolated portable directories containing the exact same bundled `assets/`, `host-assets/`, and `harness-manifest.json`, with `VESICLE_CONFIG_DIR` isolated to local loopback HTTP servers (`local_provider.Provider`) and zero external network traffic.",
            "- Both TUI binaries were launched in-process via bare `setsid --ctty --wait <binary>` with `cwd=<project>` so neither runtime incurred an extra wrapper subprocess.",
            "- First-run CLI timings are process-cold (no binary hash/gzip pre-read runs beforehand), while OS page cache remains warm after staging because root-level `drop_caches` is not performed; warm numbers summarize the subsequent `--runs` consecutive invocations using median and linear-interpolated P95.",
            "- Streaming and cancellation runs use a dedicated fresh `local_provider.Provider` per runtime (exactly 2 loopback requests: 1 `stream-probe` + 1 `cancel-probe`), while non-streaming CLI and PTY scenarios assert 0 loopback requests.",
            "- Process-tree memory sums `VmRSS` and `VmHWM` from `/proc/<pid>/status` across the full process tree rooted at `setsid` every 50 ms; summing `VmRSS` across child processes can double-count shared pages compared with PSS, and `VmHWM` captures kernel-observed peak resident memory per process.",
            "- PTY frame and command-completion timings are external terminal-stream observations (ANSI-stripped, whitespace-collapsed for Ratatui differential rendering) rather than internal render instrumentation.",
            "- Measurement scope is Linux/WSL POSIX PTY only; native Windows ConPTY startup and resource measurements remain a separate platform lane.",
            "",
        ]
    )
    return "\n".join(lines)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Fair same-machine Linux TS vs Rust release benchmark.")
    parser.add_argument("--ts-binary", required=True, type=Path, help="Path to standalone TS prism-vesicle binary")
    parser.add_argument("--rust-binary", required=True, type=Path, help="Path to standalone Rust prism-vesicle binary")
    parser.add_argument("--out-dir", required=True, type=Path, help="Directory where raw-samples.json, summary.json, and BENCHMARK.md are written")
    parser.add_argument("--runs", type=int, default=5, help="Number of warm CLI runs per command (default: 5)")
    args = parser.parse_args(argv)
    if args.runs < 1:
        parser.error("--runs must be >= 1")
    return args


def benchmark_runtime(
    runtime_kind: str,
    staged_binary: Path,
    work_root: Path,
    offline_env: dict[str, str],
    harness_identity: dict[str, str],
    warm_runs: int,
) -> dict[str, object]:
    # Run CLI commands BEFORE hashing/gzipping the staged binary so the first run
    # is not pre-warmed by footprint I/O.
    cli_project = work_root / f"{runtime_kind}-cli-project"
    cli_project.mkdir(parents=True, exist_ok=True)
    cli_results: dict[str, object] = {}
    version_out = ""
    for key, cmd_args in SHARED_CLI_COMMANDS:
        cmd_res, first_stdout = benchmark_cli_command(staged_binary, cmd_args, cli_project, offline_env, warm_runs)
        cli_results[key] = cmd_res
        if key == "version":
            version_out = first_stdout.strip()

    footprint = {
        "binaryBytes": staged_binary.stat().st_size,
        "binaryGzipBytes": gzip_size_bytes(staged_binary),
        "binarySha256": sha256_file(staged_binary),
        "version": version_out,
    }

    # Large-workspace CLI preview (Rust only; TS exposes /artifact interactively only).
    if runtime_kind == "rust":
        cli_large_project = work_root / "rust-cli-large-project"
        file_meta = seed_large_workspace_file(cli_large_project)
        preview_latency, _ = benchmark_cli_command(
            staged_binary,
            ["artifact", "preview", "workspace/large-draft.md"],
            cli_large_project,
            offline_env,
            warm_runs,
        )
        cli_artifact_preview: dict[str, object] = {
            "available": True,
            **file_meta,
            "latency": preview_latency,
            "memoryProbe": sample_cli_peak_memory(
                staged_binary,
                ["artifact", "preview", "workspace/large-draft.md"],
                cli_large_project,
                offline_env,
            ),
        }
    else:
        cli_artifact_preview = {
            "available": False,
            "reason": "TS CLI does not expose a standalone `artifact preview` subcommand; interactive `/artifact` loading is measured in PTY.",
        }

    pty_fresh = run_pty_fresh_idle(staged_binary, work_root / f"{runtime_kind}-pty-fresh", offline_env, runtime_kind)
    pty_stream_cancel = run_pty_stream_and_cancel(
        staged_binary,
        work_root / f"{runtime_kind}-pty-stream-cancel",
        work_root / f"{runtime_kind}-stream-config",
        runtime_kind,
    )
    pty_resume = run_pty_100_turn_resume(
        staged_binary,
        work_root / f"{runtime_kind}-pty-resume",
        offline_env,
        runtime_kind,
        harness_identity,
    )
    pty_large = run_pty_large_workspace(
        staged_binary,
        work_root / f"{runtime_kind}-pty-large-ws",
        offline_env,
        runtime_kind,
    )

    return {
        "footprint": footprint,
        "cli": cli_results,
        "cliArtifactPreview200k": cli_artifact_preview,
        "pty": {
            "freshIdle": pty_fresh,
            "streamAndCancel": pty_stream_cancel,
            "resume100Turns": pty_resume,
            "largeWorkspace200k": pty_large,
        },
    }


def main(argv: list[str] | None = None) -> int:
    if sys.platform != "linux":
        print("Error: rust-s5-benchmark.py requires Linux /proc and POSIX PTY (native Windows ConPTY is separate).", file=sys.stderr)
        return 1
    if shutil.which("setsid") is None:
        print("Error: util-linux `setsid` is required for controlling-PTY isolation.", file=sys.stderr)
        return 1

    args = parse_args(sys.argv[1:] if argv is None else argv)
    ts_source = args.ts_binary.resolve()
    rust_source = args.rust_binary.resolve()
    out_dir = args.out_dir.resolve()

    if not ts_source.is_file():
        print(f"Error: --ts-binary does not exist: {ts_source}", file=sys.stderr)
        return 1
    if not rust_source.is_file():
        print(f"Error: --rust-binary does not exist: {rust_source}", file=sys.stderr)
        return 1

    out_dir.mkdir(parents=True, exist_ok=True)
    bundle_stats = shared_bundle_stats(REPO_ROOT)
    harness_identity = active_harness_identity(REPO_ROOT)
    host = collect_host_metadata(REPO_ROOT)

    offline_provider = Provider()
    try:
        with tempfile.TemporaryDirectory(prefix="vesicle-s5-bench-") as tmp:
            work_root = Path(tmp)
            offline_env = build_isolated_env(work_root / "offline-config", offline_provider.port)
            ts_staged = stage_portable_bundle(work_root / "ts-release", ts_source, REPO_ROOT)
            rust_staged = stage_portable_bundle(work_root / "rust-release", rust_source, REPO_ROOT)

            print("Benchmarking TS release binary...")
            ts_results = benchmark_runtime("ts", ts_staged, work_root, offline_env, harness_identity, args.runs)
            print("Benchmarking Rust release binary...")
            rust_results = benchmark_runtime("rust", rust_staged, work_root, offline_env, harness_identity, args.runs)
    finally:
        offline_provider.close()

    if offline_provider.errors or len(offline_provider.requests) != 0:
        raise RuntimeError(
            f"Unexpected provider traffic during offline benchmark scenarios: "
            f"count={len(offline_provider.requests)}, errors={offline_provider.errors}"
        )

    raw_payload: dict[str, object] = {
        "schemaVersion": 1,
        "host": host,
        "warmRuns": args.runs,
        "ptyGeometry": {"cols": PTY_COLS, "rows": PTY_ROWS},
        "sampleIntervalMs": int(SAMPLE_INTERVAL_SEC * 1000),
        "sharedBundle": bundle_stats,
        "offlineProviderRequests": len(offline_provider.requests),
        "runtimes": {
            "ts": ts_results,
            "rust": rust_results,
        },
    }
    summary_payload = build_summary(raw_payload)
    markdown_report = render_markdown(summary_payload)

    (out_dir / "raw-samples.json").write_text(json.dumps(raw_payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    (out_dir / "summary.json").write_text(json.dumps(summary_payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    (out_dir / "BENCHMARK.md").write_text(markdown_report, encoding="utf-8")

    print(f"Benchmark complete. Wrote {out_dir / 'raw-samples.json'}, {out_dir / 'summary.json'}, and {out_dir / 'BENCHMARK.md'}.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
