"""Exercise the native Windows binary with console input and a clean exit."""
from pathlib import Path
import select
import time

from pyte import Screen, Stream
from winpty import Backend, PtyProcess

child = PtyProcess.spawn(
    [str(Path("target/debug/vesicle-terminal-probe.exe").resolve()), "en"],
    dimensions=(24, 80),
    backend=Backend.ConPTY,
)
screen = Screen(80, 24)
stream = Stream(screen)

def observe(needle, timeout=8):
    expires = time.monotonic() + timeout
    while not any(needle in line for line in screen.display):
        remaining = expires - time.monotonic()
        assert remaining > 0 and select.select([child.fileobj], [], [], remaining)[0], f"Missing terminal marker {needle!r}"
        stream.feed(child.read(8192))

try:
    observe("0 graphemes")
    child.write("x")
    observe("1 grapheme ")
    child.write("\x1a")  # Ctrl+Z restores the original draft.
    observe("0 graphemes")
    child.write("\x13")
    observe("Editor paused.")
    child.write("\r")
    observe("Transcript")
    child.write("\x11")  # Ctrl+Q takes the editor's cleanup path.
    expires = time.monotonic() + 8
    while child.isalive():
        assert time.monotonic() < expires, "Terminal probe did not exit after receiving Ctrl+Q"
        time.sleep(0.05)
    assert child.exitstatus == 0, f"Unexpected exit status {child.exitstatus}"
    print("Windows ConPTY accepted keys, applied undo and exited cleanly.")
finally:
    child.close(force=True)
