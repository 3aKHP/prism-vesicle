"""Exercise the native terminal probe in an isolated Linux PTY."""
import errno
import fcntl
import os
import pty
import re
import select
import signal
import struct
import subprocess
import termios
import time

master, slave = pty.openpty()
child = None
transcript = bytearray()

def resize(cols, rows):
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    if child:
        child.send_signal(signal.SIGWINCH)

def read_until(predicate, timeout):
    expires = time.monotonic() + timeout
    while not predicate():
        remaining = expires - time.monotonic()
        if remaining <= 0 or not select.select([master], [], [], remaining)[0]:
            raise AssertionError(f"Terminal observation timed out after {timeout}s: {bytes(transcript[-360:])!r}, status={child.poll()}")
        try:
            content = os.read(master, 65536)
        except OSError as exc:
            if exc.errno != errno.EIO:
                raise
            content = b""
        assert content, "Terminal closed before the observed marker"
        transcript.extend(content)

def has(value):
    if isinstance(value, str):
        visible = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", transcript)
        return value.encode("utf-8") in visible
    return value in transcript

def spawn(standard_output=slave):
    return subprocess.Popen(
        ["target/debug/vesicle-terminal-probe", "zh-CN"],
        stdin=slave, stdout=standard_output, stderr=slave,
        env={**os.environ, "TERM": "xterm-256color"},
        start_new_session=True,
        preexec_fn=lambda: fcntl.ioctl(slave, termios.TIOCSCTTY, 0),
    )

try:
    resize(80, 24)
    original_mode = termios.tcgetattr(slave)
    child = spawn()
    read_until(lambda: has(b"\x1b[?2004h") and has("中文输出开始"), 5)
    assert termios.tcgetattr(slave) != original_mode, "Raw mode was never installed"
    os.write(master, b"\x1b[200~" + "混合输入👩‍🔬e\u0301".encode("utf-8") + b"\x1b[201~")
    read_until(lambda: has("混合输入") and has("~保留~"), 3)
    before_resize = len(transcript)
    resize(64, 20)
    read_until(lambda: b"\x1b[20;1H" in transcript[before_resize:], 2)
    read_until(lambda: has("确认") and has(b"\x1b[9m"), 2)
    os.write(master, b"\x1b")
    time.sleep(3.6)
    os.write(master, b"\x13")
    read_until(lambda: has("编辑器已暂停"), 2)
    assert termios.tcgetattr(slave) == original_mode
    resume_at = len(transcript)
    os.write(master, b"\r")
    read_until(lambda: b"\x1b[?1049h" in transcript[resume_at:]
               and "混合输入".encode("utf-8") in re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", transcript[resume_at:]), 2)
    assert termios.tcgetattr(slave) != original_mode
    os.write(master, b"\x11")
    read_until(lambda: has(b"\x1b[?2004l") and has(b"\x1b[?1049l"), 5)
    assert child.wait(timeout=5) == 0
    assert termios.tcgetattr(slave) == original_mode
    assert not has("终端可以"), "Cancelled transcript continued streaming"
    print("80-column alternate screen, concurrent CJK paste and streamed Markdown, resize, cancel and terminal restoration: passed.")
    for terminating_signal in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        transcript.clear()
        child = spawn()
        read_until(lambda: has(b"\x1b[?2004h"), 5)
        child.send_signal(terminating_signal)
        read_until(lambda: has(b"\x1b[?1049l"), 5)
        assert child.wait(timeout=5) == 0
        assert termios.tcgetattr(slave) == original_mode

    child = spawn(subprocess.PIPE)
    stdout, _ = child.communicate(timeout=5)
    assert child.returncode != 0 and not stdout
    assert termios.tcgetattr(slave) == original_mode
    print("External termination signals restore the terminal and redirected stdout leaves it untouched: passed.")
finally:
    if child and child.poll() is None:
        child.kill()
        child.wait()
    os.close(slave)
    os.close(master)
