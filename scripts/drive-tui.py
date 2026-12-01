"""Drives `peek open demo` in a real pseudo-terminal, prints each screen, and checks that the
terminal is restored on quit and on panic.

    cargo build --features demo
    uv run --with pyte==0.8.2 python scripts/drive-tui.py target/debug/peek
"""

import fcntl
import os
import select
import struct
import subprocess
import sys
import termios
import time

import pyte

COLS, ROWS = 100, 16
LEAVE_ALT_SCREEN = b"\x1b[?1049l"
END_BRACKETED_PASTE = b"\x1b[?2004l"
KEYS = {"enter": b"\r", "ctrl-u": b"\x15", "f12": b"\x1b[24~"}


class Session:
    def __init__(self, binary, *args):
        self.master, self.slave = os.openpty()
        fcntl.ioctl(self.slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
        self.cooked = termios.tcgetattr(self.slave)
        self.screen = pyte.Screen(COLS, ROWS)
        self.stream = pyte.ByteStream(self.screen)
        self.raw = b""
        env = {"PATH": os.environ["PATH"], "TERM": "xterm-256color", "HOME": os.environ["HOME"]}
        self.proc = subprocess.Popen(
            [binary, *args],
            stdin=self.slave,
            stdout=self.slave,
            stderr=self.slave,
            env=env,
        )

    def raw_mode(self):
        lflag = termios.tcgetattr(self.slave)[3]
        return not lflag & (termios.ICANON | termios.ECHO)

    def pump(self, seconds):
        deadline = time.time() + seconds
        while time.time() < deadline:
            ready, _, _ = select.select([self.master], [], [], 0.05)
            if ready:
                try:
                    chunk = os.read(self.master, 65536)
                except OSError:
                    return
                self.raw += chunk
                self.stream.feed(chunk)

    def text(self):
        return "\n".join(line.rstrip() for line in self.screen.display)

    def wait_for(self, marker, seconds=5):
        deadline = time.time() + seconds
        while time.time() < deadline:
            self.pump(0.1)
            if marker in self.text():
                return
        raise SystemExit(f"timed out waiting for {marker!r}:\n{self.text()}")

    def send(self, *keys):
        for key in keys:
            os.write(self.master, KEYS.get(key, key.encode()))
            self.pump(0.15)

    def show(self, label):
        print(f"--- {label} " + "-" * (COLS - len(label) - 5))
        print(self.text())
        print("-" * COLS)

    def finish(self, seconds=5):
        deadline = time.time() + seconds
        while self.proc.poll() is None and time.time() < deadline:
            self.pump(0.1)
        self.pump(0.2)
        code = self.proc.wait(timeout=1)
        restored = termios.tcgetattr(self.slave) == self.cooked
        return code, restored


def check(ok, what):
    print(f"{'ok  ' if ok else 'FAIL'} {what}")
    if not ok:
        sys.exit(1)


def browse(binary):
    s = Session(binary, "open", "demo")
    s.wait_for("Accounts ·")
    check(s.raw_mode(), "raw mode is on while peek runs")
    s.show("peek open demo")
    s.send("j", "j", "j", "l")
    s.show("after j j j l: cursor on B5")
    s.send("]")
    s.wait_for("Notes · 3 data rows")
    s.show("] switches to the Notes tab; the OSC 52 cell is inert")
    s.send("[", "e", "ctrl-u", "-", "6", "0")
    s.wait_for("Edit B5")
    s.show("e on B5, cleared, typed -60")
    s.send("enter")
    s.wait_for("Write to")
    s.show("Enter shows the diff")
    s.send("y")
    s.wait_for("Wrote 1 cell")
    s.show("y writes it")
    s.send("G")
    s.wait_for("1205")
    s.show("G jumps to the last row, on page 3")
    s.send("q")
    code, restored = s.finish()
    tail = s.raw[s.raw.rfind(b"Wrote 1 cell") :]
    check(code == 0, f"q exits 0 (got {code})")
    check(LEAVE_ALT_SCREEN in tail, "q leaves the alternate screen")
    check(END_BRACKETED_PASTE in tail, "q turns bracketed paste off")
    check(restored, "the terminal's termios settings match the ones before peek started")
    check(
        all(b not in s.raw for b in [b"\x1b]52", b"\x07"]),
        "no OSC 52 sequence or BEL byte ever reached the terminal",
    )


def panic(binary):
    s = Session(binary, "open", "demo")
    s.wait_for("Accounts ·")
    s.send("f12")
    code, restored = s.finish()
    after = s.raw[s.raw.find(LEAVE_ALT_SCREEN) :]
    print("--- what the terminal shows after the panic, past the alternate screen " + "-" * 29)
    print(after.decode(errors="replace").replace("\x1b", "\\e").strip())
    print("-" * COLS)
    check(code == 101, f"a panic exits 101 (got {code})")
    check(b"demo panic on F12" in after, "the panic message prints after leaving the alternate screen")
    check(restored, "the terminal's termios settings are restored after a panic")


def no_tty(binary):
    out = subprocess.run(
        [binary, "open", "demo"], stdin=subprocess.DEVNULL, capture_output=True, text=True
    )
    print(f"--- peek open demo with no terminal: exit {out.returncode}")
    print(out.stderr.strip())
    check(out.returncode == 1 and "interactive terminal" in out.stderr, "without a TTY it refuses")
    check(out.stdout == "", "and writes nothing to stdout")


if __name__ == "__main__":
    binary = sys.argv[1]
    browse(binary)
    panic(binary)
    no_tty(binary)
