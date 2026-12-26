"""Exercise the Rust S4 TUI, Setup wizard, localization, and terminal teardown under a Linux PTY."""
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import tempfile
import termios
import time

BIN = str(Path("target/debug/vesicle-rust-dev").resolve())
CSI_RE = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
OSC_RE = re.compile(rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")


def visible_text(buf: bytes) -> str:
    stripped = OSC_RE.sub(b"", buf)
    stripped = CSI_RE.sub(b"", stripped)
    return stripped.decode("utf-8", errors="replace")


def write_isolated_config(cfg_dir: Path):
    cfg_dir.mkdir(parents=True, exist_ok=True)
    (cfg_dir / "providers.yaml").write_text(
        """default:
  provider: ptymock
  model: pty-mock
providers:
  ptymock:
    protocol: openai-chat-compatible
    baseUrl: http://127.0.0.1:9/v1
    apiKeyEnv: PTY_MOCK_API_KEY
    defaultModel: pty-mock
    models:
      - id: pty-mock
        limits:
          contextWindow: 32000
          maxOutputTokens: 2048
        capabilities:
          vision: false
""",
        encoding="utf-8",
    )
    (cfg_dir / ".env").write_text("PTY_MOCK_API_KEY=sk-pty-mock-local\n", encoding="utf-8")


def base_env(cfg_dir: Path, extra=None):
    env = {
        **os.environ,
        "TERM": "xterm-256color",
        "VESICLE_CONFIG_DIR": str(cfg_dir),
        "VESICLE_REDUCED_MOTION": "1",
    }
    env.pop("VESICLE_PROVIDERS_FILE", None)
    env.pop("VESICLE_DISABLE_TERMINAL_TITLE", None)
    env.pop("VESICLE_TERMINAL_TITLE", None)
    env.pop("VESICLE_LANG", None)
    if extra:
        env.update(extra)
    return env


class PtyDriver:
    def __init__(self, args, env, cwd, cols=80, rows=24):
        self.master, self.slave = pty.openpty()
        self.transcript = bytearray()
        self.child = None
        self.resize(cols, rows)
        self.original_mode = termios.tcgetattr(self.slave)
        self.child = subprocess.Popen(
            args,
            cwd=str(cwd),
            stdin=self.slave,
            stdout=self.slave,
            stderr=self.slave,
            env=env,
            start_new_session=True,
            preexec_fn=lambda: fcntl.ioctl(self.slave, termios.TIOCSCTTY, 0),
        )

    def resize(self, cols, rows):
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        if self.child and self.child.poll() is None:
            self.child.send_signal(signal.SIGWINCH)

    def write(self, data: bytes):
        os.write(self.master, data)

    def read_until(self, predicate, timeout=8.0, label="marker"):
        expires = time.monotonic() + timeout
        while not predicate():
            remaining = expires - time.monotonic()
            if remaining <= 0 or not select.select([self.master], [], [], remaining)[0]:
                tail = visible_text(bytes(self.transcript[-1200:]))
                raise AssertionError(
                    f"Timed out after {timeout}s waiting for {label}; "
                    f"status={self.child.poll()}, tail={tail!r}"
                )
            try:
                chunk = os.read(self.master, 65536)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                chunk = b""
            if not chunk:
                if predicate():
                    return
                tail = visible_text(bytes(self.transcript[-1200:]))
                raise AssertionError(
                    f"PTY closed before {label}; status={self.child.poll()}, tail={tail!r}"
                )
            self.transcript.extend(chunk)

    def has_bytes(self, needle: bytes, since: int = 0) -> bool:
        return needle in self.transcript[since:]

    def has_text(self, needle: str, since: int = 0) -> bool:
        haystack = visible_text(bytes(self.transcript[since:]))
        if needle in haystack:
            return True
        # Ratatui's differential renderer skips unchanged space cells via CSI
        # cursor jumps; collapsing whitespace preserves exact non-space order.
        return re.sub(r"\s+", "", needle) in re.sub(r"\s+", "", haystack)

    def close(self):
        try:
            if self.child and self.child.poll() is None:
                self.child.kill()
                self.child.wait(timeout=5)
        finally:
            os.close(self.slave)
            os.close(self.master)


def check_debug_markdown_runtime():
    res = subprocess.run(
        [BIN, "debug", "markdown-runtime"],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert res.returncode == 0, f"debug markdown-runtime failed: {res.stderr}"
    data = json.loads(res.stdout)
    assert data.get("engine") == "ratatui-pulldown-cmark", f"unexpected engine: {data}"
    assert data.get("ok") is True, f"markdown-runtime self-check not ok: {data}"
    print("Check 1 (debug markdown-runtime): passed.")


def check_non_tty_fail_closed(cfg_dir: Path, project_dir: Path):
    for subcmd in (["tui", str(project_dir)], ["setup"]):
        res = subprocess.run(
            [BIN, *subcmd],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=base_env(cfg_dir),
            timeout=10,
            check=False,
        )
        assert res.returncode != 0, f"non-TTY {subcmd} must exit non-zero"
        assert res.stdout == b"", f"non-TTY {subcmd} wrote to stdout: {res.stdout!r}"
        assert res.stderr.strip(), f"non-TTY {subcmd} must emit diagnostic on stderr"
    print("Check 2 (non-TTY fail-closed): passed.")


def check_tui_en_workspace_cjk_resize_and_teardown(cfg_dir: Path, project_dir: Path):
    drv = PtyDriver(
        [BIN, "tui", str(project_dir), "--lang", "en"],
        env=base_env(cfg_dir),
        cwd=project_dir,
        cols=80,
        rows=24,
    )
    try:
        drv.read_until(
            lambda: drv.has_bytes(b"\x1b[?1049h")
            and drv.has_bytes(b"\x1b[?2004h")
            and (drv.has_text("PRISM VESICLE") or drv.has_text("Prism Vesicle")),
            timeout=10.0,
            label="TUI startup alt-screen & brand",
        )
        assert termios.tcgetattr(drv.slave) != drv.original_mode, "Raw mode was not installed"
        assert drv.has_bytes(b"\x1b]0;"), "Terminal title OSC was not emitted"

        # Dismiss startup splash cleanly and verify isolated providers.yaml loaded.
        after_splash = len(drv.transcript)
        drv.write(b" ")
        drv.read_until(
            lambda: drv.has_text("ptymock/pty-mock", since=after_splash),
            timeout=6.0,
            label="loaded provider/model in header",
        )

        # Send /help command and verify scrollable help output appears.
        drv.write(b"/help\r")
        drv.read_until(
            lambda: drv.has_text("show this help", since=after_splash)
            or drv.has_text("/resume", since=after_splash),
            timeout=6.0,
            label="/help output",
        )

        # Paste CJK via bracketed paste into composer.
        before_paste = len(drv.transcript)
        drv.write(b"\x1b[200~" + "测试角色卡".encode("utf-8") + b"\x1b[201~")
        drv.read_until(
            lambda: drv.has_text("测试角色卡", since=before_paste),
            timeout=6.0,
            label="CJK bracketed paste in composer",
        )

        # Switch to Workspace via Ctrl+O, verify workspace tree & resize, then return via Ctrl+O.
        before_ws = len(drv.transcript)
        drv.write(b"\x0f")
        drv.read_until(
            lambda: drv.has_text("workspace", since=before_ws),
            timeout=6.0,
            label="Ctrl+O Workspace switch",
        )
        before_resize = len(drv.transcript)
        drv.resize(64, 20)
        time.sleep(0.2)
        drv.resize(80, 24)
        drv.read_until(
            lambda: len(drv.transcript) > before_resize,
            timeout=5.0,
            label="resize redraw",
        )
        drv.write(b"\x0f")
        time.sleep(0.15)

        # Double Ctrl+C exits cleanly and restores terminal modes & cursor.
        before_exit = len(drv.transcript)
        drv.write(b"\x03")
        drv.read_until(
            lambda: drv.has_text("Press Ctrl+C again", since=before_exit),
            timeout=5.0,
            label="first Ctrl+C exit hint",
        )
        drv.write(b"\x03")
        drv.read_until(
            lambda: drv.has_bytes(b"\x1b[?2004l", since=before_exit)
            and drv.has_bytes(b"\x1b[?1049l", since=before_exit)
            and drv.has_bytes(b"\x1b[?25h", since=before_exit),
            timeout=6.0,
            label="clean terminal teardown sequences",
        )
        assert drv.child.wait(timeout=5) == 0, f"TUI exited non-zero: {drv.child.returncode}"
        assert termios.tcgetattr(drv.slave) == drv.original_mode, "Original termios not restored"
    finally:
        drv.close()
    print("Check 3 (TUI 80x24 PTY, provider load, /help, CJK paste, Ctrl+O Workspace, resize, teardown): passed.")


def check_tui_zh_cn_and_disable_title(cfg_dir: Path, project_dir: Path):
    drv = PtyDriver(
        [BIN, "tui", str(project_dir), "--lang", "zh-CN"],
        env=base_env(cfg_dir, {"VESICLE_DISABLE_TERMINAL_TITLE": "1"}),
        cwd=project_dir,
        cols=80,
        rows=24,
    )
    try:
        drv.read_until(
            lambda: drv.has_bytes(b"\x1b[?1049h")
            and (drv.has_text("PRISM VESICLE") or drv.has_text("Prism Vesicle")),
            timeout=10.0,
            label="zh-CN TUI startup",
        )
        drv.write(b" ")
        time.sleep(0.15)
        before_exit = len(drv.transcript)
        drv.write(b"\x03")
        drv.read_until(
            lambda: drv.has_text("3 秒内再次按 Ctrl+C 退出", since=before_exit),
            timeout=5.0,
            label="zh-CN Ctrl+C hint",
        )
        drv.write(b"\x03")
        drv.read_until(
            lambda: drv.has_bytes(b"\x1b[?1049l", since=before_exit),
            timeout=6.0,
            label="zh-CN TUI exit",
        )
        assert drv.child.wait(timeout=5) == 0
        assert termios.tcgetattr(drv.slave) == drv.original_mode
        assert b"\x1b]0;" not in drv.transcript and b"\x1b]2;" not in drv.transcript, (
            "VESICLE_DISABLE_TERMINAL_TITLE=1 must suppress all OSC title writes"
        )
    finally:
        drv.close()
    print("Check 4 (TUI zh-CN locale & VESICLE_DISABLE_TERMINAL_TITLE=1): passed.")


def check_setup_zh_cn_cancel_clean(empty_cfg_dir: Path, project_dir: Path):
    drv = PtyDriver(
        [BIN, "setup", "--lang", "zh-CN"],
        env=base_env(empty_cfg_dir),
        cwd=project_dir,
        cols=80,
        rows=24,
    )
    try:
        drv.read_until(
            lambda: drv.has_bytes(b"\x1b[?1049h")
            and (drv.has_text("引导配置") or drv.has_text("欢迎")),
            timeout=10.0,
            label="Setup zh-CN welcome screen",
        )
        before_cancel = len(drv.transcript)
        drv.write(b"\x03")
        drv.read_until(
            lambda: drv.has_bytes(b"\x1b[?1049l", since=before_cancel)
            and drv.has_bytes(b"\x1b[?25h", since=before_cancel),
            timeout=6.0,
            label="Setup cancel teardown",
        )
        assert drv.child.wait(timeout=5) == 0, f"Setup cancel exited non-zero: {drv.child.returncode}"
        assert termios.tcgetattr(drv.slave) == drv.original_mode
        assert not (empty_cfg_dir / "providers.yaml").exists(), "Cancelled setup must not write config"
    finally:
        drv.close()
    print("Check 5 (Setup zh-CN PTY launch, cancel, and teardown): passed.")


def main():
    assert Path(BIN).is_file(), f"Missing built CLI binary at {BIN}"
    check_debug_markdown_runtime()

    with tempfile.TemporaryDirectory(prefix="vesicle-s4-pty-") as tmp:
        tmp_path = Path(tmp)
        cfg_dir = tmp_path / "config"
        empty_cfg_dir = tmp_path / "empty-config"
        project_dir = tmp_path / "project"
        (project_dir / "workspace" / "characters").mkdir(parents=True)
        (project_dir / "workspace" / "characters" / "hero.md").write_text(
            "# Hero\n\nS4 PTY fixture card.\n", encoding="utf-8"
        )
        write_isolated_config(cfg_dir)

        check_non_tty_fail_closed(cfg_dir, project_dir)
        check_tui_en_workspace_cjk_resize_and_teardown(cfg_dir, project_dir)
        check_tui_zh_cn_and_disable_title(cfg_dir, project_dir)
        check_setup_zh_cn_cancel_clean(empty_cfg_dir, project_dir)

    print("Rust S4 Linux PTY gate passed.")


if __name__ == "__main__":
    main()
