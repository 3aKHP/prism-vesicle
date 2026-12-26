"""Exercise the Rust S4 TUI, Setup wizard, localization, and clean exit under native Windows ConPTY."""
import json
import os
from pathlib import Path
import select
import subprocess
import tempfile
import time

from pyte import Screen, Stream
from winpty import Backend, PtyProcess

BIN = str(Path("target/debug/vesicle-rust-dev.exe").resolve())


def write_isolated_config(cfg_dir: Path):
    cfg_dir.mkdir(parents=True, exist_ok=True)
    (cfg_dir / "providers.yaml").write_text(
        """default:
  provider: conptymock
  model: conpty-mock
providers:
  conptymock:
    protocol: openai-chat-compatible
    baseUrl: http://127.0.0.1:9/v1
    apiKeyEnv: CONPTY_MOCK_API_KEY
    defaultModel: conpty-mock
    models:
      - id: conpty-mock
        limits:
          contextWindow: 32000
          maxOutputTokens: 2048
        capabilities:
          vision: false
""",
        encoding="utf-8",
    )
    (cfg_dir / ".env").write_text("CONPTY_MOCK_API_KEY=sk-conpty-local\n", encoding="utf-8")


def base_env(cfg_dir: Path, extra=None):
    env = {
        **os.environ,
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


def observe(child, screen, stream, predicates, timeout=12.0, label="marker"):
    expires = time.monotonic() + timeout
    while not any(any(p in line for line in screen.display) for p in predicates):
        remaining = expires - time.monotonic()
        if remaining <= 0 or not select.select([child.fileobj], [], [], remaining)[0]:
            rendered = "\n".join(screen.display)
            raise AssertionError(f"ConPTY timed out waiting for {label} ({predicates!r}); screen:\n{rendered}")
        stream.feed(child.read(8192))


def wait_exit(child, timeout=10.0, label="exit"):
    expires = time.monotonic() + timeout
    while child.isalive():
        assert time.monotonic() < expires, f"ConPTY child did not exit ({label})"
        time.sleep(0.05)
    assert child.exitstatus == 0, f"Unexpected ConPTY exit status for {label}: {child.exitstatus}"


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


def check_tui_conpty(cfg_dir: Path, project_dir: Path):
    screen = Screen(80, 24)
    stream = Stream(screen)
    child = PtyProcess.spawn(
        [BIN, "tui", str(project_dir), "--lang", "en"],
        cwd=str(project_dir),
        env=base_env(cfg_dir),
        dimensions=(24, 80),
        backend=Backend.ConPTY,
    )
    try:
        observe(child, screen, stream, ["PRISM VESICLE", "Prism Vesicle"], label="TUI startup")
        # Dismiss splash and verify isolated providers.yaml loaded cleanly.
        child.write(" ")
        observe(child, screen, stream, ["conptymock/conpty-mock"], label="loaded provider/model in header")

        # Ctrl+O -> Workspace.
        child.write("\x0f")
        observe(child, screen, stream, ["workspace"], label="Ctrl+O Workspace")

        # Ctrl+O -> back to Chat, run /help.
        child.write("\x0f")
        time.sleep(0.2)
        child.write("/help\r")
        observe(child, screen, stream, ["show this help", "/resume"], label="/help output")

        # Double Ctrl+C -> clean exit.
        child.write("\x03")
        observe(child, screen, stream, ["Press Ctrl+C again"], label="Ctrl+C exit hint")
        child.write("\x03")
        wait_exit(child, label="TUI double Ctrl+C")
    finally:
        child.close(force=True)
    print("Check 3 (Windows ConPTY TUI 80x24, provider load, Ctrl+O, /help, exit): passed.")


def check_setup_conpty(empty_cfg_dir: Path, project_dir: Path):
    screen = Screen(80, 24)
    stream = Stream(screen)
    child = PtyProcess.spawn(
        [BIN, "setup", "--lang", "zh-CN"],
        cwd=str(project_dir),
        env=base_env(empty_cfg_dir),
        dimensions=(24, 80),
        backend=Backend.ConPTY,
    )
    try:
        observe(child, screen, stream, ["引导配置", "欢迎"], label="Setup zh-CN startup")
        child.write("\x03")
        wait_exit(child, label="Setup Ctrl+C cancel")
        assert not (empty_cfg_dir / "providers.yaml").exists(), "Cancelled setup must not write config"
    finally:
        child.close(force=True)
    print("Check 4 (Windows ConPTY Setup zh-CN launch & cancel): passed.")


def main():
    assert Path(BIN).is_file(), f"Missing built CLI binary at {BIN}"
    check_debug_markdown_runtime()

    with tempfile.TemporaryDirectory(prefix="vesicle-s4-conpty-") as tmp:
        tmp_path = Path(tmp)
        cfg_dir = tmp_path / "config"
        empty_cfg_dir = tmp_path / "empty-config"
        project_dir = tmp_path / "project"
        (project_dir / "workspace" / "characters").mkdir(parents=True)
        (project_dir / "workspace" / "characters" / "hero.md").write_text(
            "# Hero\n\nS4 ConPTY fixture card.\n", encoding="utf-8"
        )
        write_isolated_config(cfg_dir)

        check_non_tty_fail_closed(cfg_dir, project_dir)
        check_tui_conpty(cfg_dir, project_dir)
        check_setup_conpty(empty_cfg_dir, project_dir)

    print("Rust S4 Windows ConPTY gate passed.")


if __name__ == "__main__":
    main()
