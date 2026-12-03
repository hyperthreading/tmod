#!/usr/bin/env python3
"""End-to-end checks: run tmod inside a pty we control and watch both sides.

    cargo build --release && python3 tests/e2e.py
"""
import base64
import fcntl
import hashlib
import os
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import termios
import time

BIN = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "target", "release", "tmod")


class Term:
    """A fake terminal: a pty of a given size with tmod running on it."""

    def __init__(self, args, cols=200, rows=50, cursor_reply=None):
        # cursor_reply: what to answer when asked where the cursor is, as a terminal would.
        self.cursor_reply = cursor_reply
        self.master, slave = pty.openpty()
        self.resize(cols, rows)
        self.pid = os.fork()
        if self.pid == 0:
            os.setsid()
            fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
            for fd in (0, 1, 2):
                os.dup2(slave, fd)
            os.closerange(3, 256)
            os.execv(BIN, [BIN, *args])
        self.slave = slave
        self.out = b""

    def resize(self, cols, rows):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, cols * 10, rows * 20))

    def send(self, data):
        os.write(self.master, data)

    def _read(self):
        try:
            chunk = os.read(self.master, 65536)
        except OSError:
            chunk = b""
        self.out += chunk
        if self.cursor_reply and b"\x1b[6n" in self.out:
            os.write(self.master, self.cursor_reply)
            self.cursor_reply = None
        return chunk

    def read_until(self, marker, timeout=5.0):
        deadline = time.time() + timeout
        while marker not in self.out:
            left = deadline - time.time()
            if left <= 0 or not select.select([self.master], [], [], left)[0]:
                raise AssertionError(f"timed out waiting for {marker!r}; got {self.out!r}")
            if not self._read():
                raise AssertionError(f"EOF before {marker!r}; got {self.out!r}")
        return self.out

    def wait(self, timeout=5.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if select.select([self.master], [], [], 0.05)[0]:
                self._read()
            pid, status = os.waitpid(self.pid, os.WNOHANG)
            if pid:
                return os.waitstatus_to_exitcode(status)
        raise AssertionError(f"tmod did not exit; got {self.out!r}")


def py(code):
    return [sys.executable, "-c", code]


SIZE = "import os; s = os.get_terminal_size(); print(f'size={s.columns}x{s.lines}', flush=True)"


def test_width_is_capped():
    t = Term(["-c", "80", *py(SIZE)])
    assert t.wait() == 0
    assert b"size=80x50" in t.out, t.out


def test_narrow_terminal_is_left_alone():
    t = Term(["-c", "80", *py(SIZE)], cols=60)
    assert t.wait() == 0
    assert b"size=60x50" in t.out, t.out


def test_env_default_and_option_forms():
    for args, env, want in [
        ([], {"TMOD_COLS": "72"}, b"size=72x"),
        (["--cols=90"], {"TMOD_COLS": "72"}, b"size=90x"),
        (["-c95", "--"], {}, b"size=95x"),
        ([], {}, b"size=100x"),
    ]:
        os.environ.pop("TMOD_COLS", None)
        os.environ.update(env)
        t = Term([*args, *py(SIZE)])
        assert t.wait() == 0
        assert want in t.out, (args, env, t.out)
    os.environ.pop("TMOD_COLS", None)


def test_resize_is_forwarded():
    code = (
        "import os, signal, sys\n"
        "def show(*_):\n"
        "    s = os.get_terminal_size(); print(f'size={s.columns}x{s.lines}', flush=True)\n"
        "signal.signal(signal.SIGWINCH, show)\n"
        "show()\n"
        "sys.stdin.readline()\n"
    )
    t = Term(["-c", "80", *py(code)])
    t.read_until(b"size=80x50")
    t.resize(70, 40)
    t.read_until(b"size=70x40")
    t.resize(300, 60)
    t.read_until(b"size=80x60")
    t.send(b"\r")
    assert t.wait() == 0


def test_signals_change_the_width():
    code = (
        "import os, signal, sys\n"
        "def show(*_):\n"
        "    s = os.get_terminal_size(); print(f'size={s.columns}x{s.lines}', flush=True)\n"
        "signal.signal(signal.SIGWINCH, show)\n"
        "show()\n"
        "sys.stdin.readline()\n"
    )
    t = Term(["-c", "85", *py(code)], cols=118)
    t.read_until(b"size=85x50")
    for sig, want in [
        (signal.SIGUSR1, b"size=90x50"),
        (signal.SIGUSR1, b"size=100x50"),
        (signal.SIGUSR2, b"size=90x50"),
        (signal.SIGUSR2, b"size=80x50"),
        (signal.SIGUSR1, b"size=90x50"),
        (signal.SIGUSR1, b"size=100x50"),
        (signal.SIGUSR1, b"size=110x50"),
        # No wider than the terminal, and from there back onto the tens.
        (signal.SIGUSR1, b"size=118x50"),
        (signal.SIGUSR2, b"size=110x50"),
    ]:
        t.out = b""
        os.kill(t.pid, sig)
        t.read_until(want)
    # The width asked for last holds when the window changes.
    t.resize(300, 40)
    t.read_until(b"size=110x40")
    t.send(b"\r")
    assert t.wait() == 0


def test_signals_move_a_centered_program():
    code = (
        "import os, signal, sys\n"
        "def show(*_):\n"
        "    s = os.get_terminal_size(); sys.stdout.write(f'\\rsize={s.columns}x{s.lines};'); sys.stdout.flush()\n"
        "signal.signal(signal.SIGWINCH, show)\n"
        "show()\n"
        "sys.stdin.readline()\n"
    )
    t = Term(["-c", "80", "--center", "--no-links", *py(code)], cursor_reply=b"\x1b[1;1R")
    t.read_until(b"\x1b[61Gsize=80x50;")
    os.kill(t.pid, signal.SIGUSR1)
    t.read_until(b"\x1b[56Gsize=90x50;")
    # One at a time: two of the same signal sent together arrive as one.
    t.out = b""
    os.kill(t.pid, signal.SIGUSR2)
    t.read_until(b"\x1b[61Gsize=80x50;")
    os.kill(t.pid, signal.SIGUSR2)
    t.read_until(b"\x1b[66Gsize=70x50;")
    t.send(b"\r")
    assert t.wait() == 0


SHOW_SIZE = (
    "import os, signal, sys\n"
    "def show(*_):\n"
    "    s = os.get_terminal_size(); sys.stdout.write(f'\\rsize={s.columns}x{s.lines};'); sys.stdout.flush()\n"
    "signal.signal(signal.SIGWINCH, show)\n"
    "show()\n"
    "sys.stdin.readline()\n"
)


def signal_and_read(t, sig, want):
    t.out = b""
    os.kill(t.pid, sig)
    t.read_until(want)


def test_a_signal_lifts_the_cap_and_puts_it_back():
    t = Term(["-c", "85", "--no-links", *py(SHOW_SIZE)], cols=118)
    t.read_until(b"size=85x50;")
    signal_and_read(t, signal.SIGURG, b"size=118x50;")
    # The whole width follows the window, and so does the cap when it is back.
    t.out = b""
    t.resize(140, 40)
    t.read_until(b"size=140x40;")
    signal_and_read(t, signal.SIGURG, b"size=85x40;")
    # Wider changes nothing at the whole width; the cap comes back as it was.
    signal_and_read(t, signal.SIGURG, b"size=140x40;")
    os.kill(t.pid, signal.SIGUSR1)
    time.sleep(0.3)
    signal_and_read(t, signal.SIGURG, b"size=85x40;")
    # Narrower at the whole width is a step in from the terminal's edge, and the new cap.
    signal_and_read(t, signal.SIGURG, b"size=140x40;")
    signal_and_read(t, signal.SIGUSR2, b"size=130x40;")
    signal_and_read(t, signal.SIGURG, b"size=140x40;")
    signal_and_read(t, signal.SIGURG, b"size=130x40;")
    t.send(b"\r")
    assert t.wait() == 0


def test_a_lifted_cap_leaves_no_margin():
    t = Term(["-c", "80", "--center", "--no-links", *py(SHOW_SIZE)], cursor_reply=b"\x1b[1;1R")
    t.read_until(b"\x1b[61Gsize=80x50;")
    signal_and_read(t, signal.SIGURG, b"size=200x50;")
    assert b"\x1b[61G" not in t.out, t.out
    signal_and_read(t, signal.SIGURG, b"\x1b[61Gsize=80x50;")
    t.send(b"\r")
    assert t.wait() == 0


def test_exit_status():
    assert Term(["-c", "80", "sh", "-c", "exit 7"]).wait() == 7
    assert Term(["-c", "80", "sh", "-c", "kill -TERM $$"]).wait() == 128 + signal.SIGTERM
    assert Term(["-c", "80", "/nonexistent/command"]).wait() == 127


def test_output_bytes_are_untouched():
    payload = (
        b"\x1b]8;;https://example.com/a/very/long/path\x1b\\link\x1b]8;;\x1b\\"
        b"\x1b[38;5;196mred\x1b[0m\x1b[5;150H" + "한글🙂".encode() + b"x" * 300
    )
    code = f"import sys; sys.stdout.buffer.write({payload!r}); sys.stdout.flush()"
    t = Term(["-c", "80", *py(code)])
    assert t.wait() == 0
    assert payload in t.out, t.out


def test_input_reaches_child_and_size_reports_are_capped():
    code = (
        "import os, sys, termios, tty\n"
        "tty.setraw(0)\n"
        "sys.stdout.write('ready\\r\\n'); sys.stdout.flush()\n"
        "data = b''\n"
        "while not data.endswith(b'!'):\n"
        "    data += os.read(0, 4096)\n"
        "sys.stdout.write(repr(data) + '\\r\\n'); sys.stdout.flush()\n"
    )
    t = Term(["-c", "80", *py(code)])
    t.read_until(b"ready")
    t.send(b"hi\x1b[A\x1b[8;50;200t\x1b[48;50;200;1000;2000t\x03!")
    assert t.wait() == 0
    want = rb"b'hi\x1b[A\x1b[8;50;80t\x1b[48;50;80;1000;800t\x03!'"
    assert want in t.out, t.out


def test_terminal_modes_are_restored():
    # Read the modes through the master: macOS revokes the slave when tmod exits.
    t = Term(["-c", "80", "sh", "-c", "echo up; read x"])
    t.read_until(b"up")
    assert not termios.tcgetattr(t.master)[3] & termios.ICANON, "terminal not raw while running"
    t.send(b"\r")
    assert t.wait() == 0
    after = termios.tcgetattr(t.master)[3]
    assert after & termios.ECHO and after & termios.ICANON and after & termios.ISIG


def test_large_paste_does_not_deadlock():
    # The child floods output before it starts reading, while 1 MB of input is queued.
    code = (
        "import os, sys, tty\n"
        "tty.setraw(0)\n"
        "sys.stdout.write('ready\\r\\n'); sys.stdout.flush()\n"
        "import time; time.sleep(0.3)\n"
        "sys.stdout.write('y' * 500000); sys.stdout.flush()\n"
        "n = 0\n"
        "while n < 1000000:\n"
        "    n += len(os.read(0, 65536))\n"
        "sys.stdout.write(f'\\r\\ngot={n}\\r\\n'); sys.stdout.flush()\n"
    )
    t = Term(["-c", "80", *py(code)])
    t.read_until(b"ready")
    data = b"p" * 1000000
    os.set_blocking(t.master, False)
    deadline = time.time() + 20
    while data and time.time() < deadline:
        r, w, _ = select.select([t.master], [t.master], [], 1)
        if r:
            t.out += os.read(t.master, 65536)
        if w:
            try:
                data = data[os.write(t.master, data[:4096]):]
            except BlockingIOError:
                pass
    assert not data, "input was never accepted"
    t.read_until(b"got=1000000", timeout=20)
    assert t.wait() == 0


def test_suspend_and_resume():
    t = Term(["-c", "80", "sh", "-c", "echo before; kill -STOP $$; echo after"])
    t.read_until(b"before")
    deadline = time.time() + 5
    while True:
        pid, status = os.waitpid(t.pid, os.WUNTRACED | os.WNOHANG)
        if pid and os.WIFSTOPPED(status):
            break
        assert time.time() < deadline, "tmod did not stop with its child"
        time.sleep(0.02)
    assert termios.tcgetattr(t.master)[3] & termios.ICANON, "terminal not handed back while stopped"
    os.kill(t.pid, signal.SIGCONT)
    t.read_until(b"after")
    assert t.wait() == 0


LONG_URL = "https://example.com/" + "/".join(f"segment{i:02d}" for i in range(24)) + "?q=1#end"

# Prints text hard-wrapped at the terminal width, the way a TUI draws a long URL.
PRINT_WRAPPED = (
    "import os, sys, time\n"
    "w = os.get_terminal_size().columns\n"
    f"text = {LONG_URL!r}\n"
    "sys.stdout.write('before\\n' + '\\n'.join(text[i:i + w] for i in range(0, len(text), w)) + '\\nafter\\n')\n"
    "sys.stdout.flush(); time.sleep(0.3); print('done', flush=True)\n"
)


def test_wrapped_url_becomes_one_link():
    for reply in (b"\x1b[1;1R", None):  # with and without a terminal that reports its cursor
        t = Term(["-c", "80", *py(PRINT_WRAPPED)], cursor_reply=reply)
        assert t.wait() == 0
        pieces = -(-len(LONG_URL) // 80)
        opened = t.out.count(b"\x1b]8;id=tmod2;" + LONG_URL.encode() + b"\x1b\\")
        assert opened == pieces, (reply, opened, pieces, t.out)
        assert t.out.count(b"\x1b]8;;\x1b\\") == pieces
        # The pieces are redrawn in place: up to the first row, and back down again.
        assert b"\x1b[%dA" % (pieces + 1) in t.out and b"\x1b[2B\x1b[1G" in t.out, t.out


def test_wrapped_url_is_linked_when_centered():
    t = Term(["-c", "80", "--center", *py(PRINT_WRAPPED)], cursor_reply=b"\x1b[1;1R")
    assert t.wait() == 0
    pieces = -(-len(LONG_URL) // 80)
    # Each piece is redrawn where it was put: 60 columns in.
    opened = t.out.count(b"\x1b[61G\x1b]8;id=tmod2;" + LONG_URL.encode() + b"\x1b\\")
    assert opened == pieces, (opened, pieces, t.out)


def test_no_links_leaves_the_stream_alone():
    t = Term(["-c", "80", "--no-links", *py(PRINT_WRAPPED)])
    assert t.wait() == 0
    rows = [LONG_URL[i:i + 80] for i in range(0, len(LONG_URL), 80)]
    assert t.out == ("before\r\n" + "\r\n".join(rows) + "\r\nafter\r\ndone\r\n").encode(), t.out


READ_UNTIL_BANG = (
    "import os, sys, termios, tty\n"
    "tty.setraw(0, termios.TCSANOW)  # the default would throw away keys typed before this\n"
    "sys.stdout.write('ready\\r\\n'); sys.stdout.flush()\n"
    "data = b''\n"
    "while not data.endswith(b'!'):\n"
    "    data += os.read(0, 4096)\n"
    "sys.stdout.write(repr(data) + '\\r\\n'); sys.stdout.flush()\n"
)


def test_cursor_reply_never_reaches_the_child():
    # Answered at once, with keys typed around it.
    t = Term(["-c", "80", *py(READ_UNTIL_BANG)])
    t.read_until(b"\x1b[6n")
    t.send(b"ab\x1b[7;3Rc")
    t.read_until(b"ready")
    t.send(b"!")
    assert t.wait() == 0
    assert b"b'abc!'" in t.out, t.out

    # Answered only after tmod stopped waiting and started the child.
    t = Term(["-c", "80", *py(READ_UNTIL_BANG)])
    t.read_until(b"ready")
    t.send(b"\x1b[7;3R")
    time.sleep(0.1)
    t.send(b"x!")
    assert t.wait() == 0
    assert b"b'x!'" in t.out, t.out


def test_reader_is_a_hundred_columns_in_the_middle():
    code = SIZE + "; import sys; sys.stdout.write('ab\\r'); sys.stdout.flush()"
    for args, env, cols, column in [
        (["-r"], {}, 100, 51),
        (["--reader"], {"TMOD_COLS": "72"}, 100, 51),
        (["-r", "-c", "80"], {}, 80, 61),
        (["-c", "80", "-r"], {}, 80, 61),
    ]:
        os.environ.update(env)
        t = Term(["--no-links", *args, *py(code)], cursor_reply=b"\x1b[1;1R")
        os.environ.pop("TMOD_COLS", None)
        assert t.wait() == 0
        assert b"size=%dx" % cols in t.out, (args, env, t.out)
        assert b"\x1b[%dG" % column in t.out, (args, env, t.out)


def test_center_draws_in_the_middle():
    code = "import sys; sys.stdout.write('ab\\rcd\\x1b[5;10Hx\\x1b[999;999Hy\\r'); sys.stdout.flush()"
    for args, env in ((["--center"], {}), ([], {"TMOD_CENTER": "1"})):
        os.environ.update(env)
        t = Term(["-c", "80", "--no-links", *args, *py(code)], cursor_reply=b"\x1b[1;1R")
        os.environ.pop("TMOD_CENTER", None)
        assert t.wait() == 0
        # 200 columns, 80 used: 60 spare on each side. The last \r is ours: the program ended
        # at the start of a line, so the shell starts at the start of one too.
        want = b"\x1b[6n\x1b[61Gab\r\x1b[61Gcd\x1b[5;70Hx\x1b[999;140Hy\r\x1b[61G\r"
        assert t.out == want, t.out


def test_center_sends_the_end_of_a_burst_at_once():
    # While output pours out it is passed on in pty-sized pieces, and what is left over
    # waits for the next piece. When no next piece comes it must follow by itself, not
    # when the program next writes something. 51200 bytes are read in whole pieces.
    code = "import sys, time; sys.stdout.buffer.write(b'x' * 51200); sys.stdout.flush(); time.sleep(3)"
    t = Term(["-c", "80", "--center", "--no-links", *py(code)], cursor_reply=b"\x1b[1;1R")
    deadline = time.time() + 2
    while t.out.count(b"x") < 51200:
        left = deadline - time.time()
        arrived = t.out.count(b"x")
        assert left > 0 and select.select([t.master], [], [], left)[0], f"only {arrived} of 51200 arrived"
        t._read()
    assert t.wait() == 0


def test_center_leaves_a_narrow_terminal_alone():
    payload = b"ab\rcd\x1b[5;10Hx\x1b[44m\x1b[K\t\x08z" + b"w" * 100
    code = f"import sys; sys.stdout.buffer.write({payload!r}); sys.stdout.flush()"
    for cols in (60, 80, 81):
        t = Term(["-c", "80", "--center", *py(code)], cols=cols)
        assert t.wait() == 0
        assert t.out == b"\x1b[6n" + payload, (cols, t.out)


def test_center_moves_reported_positions_back():
    code = (
        "import os, sys, termios, tty\n"
        "tty.setraw(0, termios.TCSANOW)\n"
        "sys.stdout.write('\\x1b[?1000h\\x1b[?1006h\\x1b[6nready\\r\\n'); sys.stdout.flush()\n"
        "data = b''\n"
        "while not data.endswith(b'!'):\n"
        "    data += os.read(0, 4096)\n"
        "sys.stdout.write(repr(data) + '\\r\\n'); sys.stdout.flush()\n"
    )
    t = Term(["-c", "80", "--center", *py(code)], cursor_reply=b"\x1b[1;1R")
    t.read_until(b"ready")
    # The cursor report the program asked for, a click on its column 10, one in each margin,
    # a report cut in two by the read, and Ctrl+F3, which only looks like a cursor report.
    t.send(b"\x1b[5;70R\x1b[<0;70;5M\x1b[<0;3;5M\x1b[<0;190;5m\x1b[<0;7")
    time.sleep(0.1)
    t.send(b"5;9M\x1b[1;5R\x1b[8;50;200t!")
    assert t.wait() == 0
    want = rb"b'\x1b[5;10R\x1b[<0;10;5M\x1b[<0;1;5M\x1b[<0;80;5m\x1b[<0;15;9M\x1b[1;5R\x1b[8;50;80t!'"
    # What the program printed is longer than its 80 columns, so it was wrapped on the way out.
    assert want in t.out.replace(b"\n\x1b[61G", b""), t.out


def test_center_follows_a_resize():
    code = (
        "import os, signal, sys\n"
        "def show(*_):\n"
        "    s = os.get_terminal_size(); sys.stdout.write(f'\\rsize={s.columns}x{s.lines};'); sys.stdout.flush()\n"
        "signal.signal(signal.SIGWINCH, show)\n"
        "show()\n"
        "sys.stdin.readline()\n"
    )
    t = Term(["-c", "80", "--center", "--no-links", *py(code)], cursor_reply=b"\x1b[1;1R")
    t.read_until(b"\x1b[61Gsize=80x50;")
    # Wider: the program's size is the same, but its screen moves, so it is made to redraw.
    t.resize(220, 50)
    t.read_until(b"size=80x49;")
    t.read_until(b"\x1b[71Gsize=80x50;")
    # Too narrow for a margin: nothing is moved any more.
    mark = len(t.out)
    t.resize(70, 50)
    t.read_until(b"size=70x50;")
    assert t.out[mark:].endswith(b"\r\x1b[1G\rsize=70x50;") or t.out[mark:].endswith(b"\rsize=70x50;"), t.out[mark:]
    t.send(b"\r")
    assert t.wait() == 0


def test_missing_locale_gets_utf8_on_macos():
    # Without a locale, pbcopy drops non-ASCII text and a TUI's copy leaves the clipboard empty.
    names = ("LANG", "LC_ALL", "LC_CTYPE")
    saved = {name: os.environ.pop(name, None) for name in names}
    try:
        show = "echo ctype=[$LC_CTYPE] lang=[$LANG]"
        t = Term(["-c", "80", "sh", "-c", show])
        assert t.wait() == 0
        want = b"ctype=[UTF-8] lang=[]" if sys.platform == "darwin" else b"ctype=[] lang=[]"
        assert want in t.out, t.out

        os.environ["LANG"] = "C"  # an explicit choice is kept
        t = Term(["-c", "80", "sh", "-c", show])
        assert t.wait() == 0
        assert b"ctype=[] lang=[C]" in t.out, t.out
        del os.environ["LANG"]

        out = subprocess.run([BIN, "sh", "-c", show], stdin=subprocess.DEVNULL, capture_output=True)
        assert out.stdout == b"ctype=[] lang=[]\n", out  # not a terminal: nothing is changed
    finally:
        for name, value in saved.items():
            os.environ.pop(name, None)
            if value is not None:
                os.environ[name] = value


TOKEN = "the-terminals-own-token"
REPORT = (
    "import base64, hashlib, os, sys, time; "
    "argv = ','.join(base64.b64encode(a.encode()).decode() for a in ['prog', '--resume', 'abc']); "
    "said = 'pid=%d:time=%d:argv=%s' % (os.getpid(), time.time(), argv); "
    "mac = hashlib.sha256((said + ':' + os.environ['OSC7577_TOKEN']).encode()).hexdigest(); "
    "sys.stdout.write('one\\x1b]7577;%s:mac=%s\\x1b\\\\two' % (said, mac)); sys.stdout.flush()"
)


def test_resume_report_is_made_about_tmod():
    for args in (["--no-links"], [], ["--center"]):
        os.environ["OSC7577_TOKEN"] = TOKEN
        t = Term([*args, "-c", "80", *py(REPORT)], cursor_reply=b"\x1b[1;1R")
        del os.environ["OSC7577_TOKEN"]
        assert t.wait() == 0
        found = re.findall(rb"\x1b\]7577;((pid=(\d+):time=\d+:argv=([^:]*)):mac=([0-9a-f]{64}))\x1b\\", t.out)
        assert len(found) == 1 and t.out.count(b"\x1b]7577;") == 1, (args, t.out)
        _, said, pid, argv, mac = found[0]
        assert int(pid) == t.pid, (args, t.out)
        words = [base64.b64decode(word).decode() for word in argv.split(b",")]
        assert words == [BIN, *args, "-c", "80", "prog", "--resume", "abc"], (args, words)
        assert mac.decode() == hashlib.sha256(said + b":" + TOKEN.encode()).hexdigest(), (args, t.out)
        rest = re.sub(rb"\x1b\]7577;[^\x1b]*\x1b\\", b"", t.out)
        assert b"onetwo" in rest and TOKEN.encode() not in t.out, (args, t.out)


def test_the_program_never_sees_the_terminals_token():
    code = "import os; print('token:', os.environ.get('OSC7577_TOKEN', 'none') == '%s', len(os.environ.get('OSC7577_TOKEN', '')))" % TOKEN
    for token, seen in ((TOKEN, b"token: False 22"), ("not one", b"token: False 0"), (None, b"token: False 0")):
        os.environ.pop("OSC7577_TOKEN", None)
        if token:
            os.environ["OSC7577_TOKEN"] = token
        t = Term(["--no-links", *py(code)])
        os.environ.pop("OSC7577_TOKEN", None)
        assert t.wait() == 0
        assert seen in t.out, (token, t.out)


def test_pipes_bypass_the_pty():
    out = subprocess.run([BIN, "-c", "80", "sh", "-c", "cat; exit 3"], input=b"piped", capture_output=True)
    assert (out.returncode, out.stdout) == (3, b"piped"), out


if __name__ == "__main__":
    failed = 0
    for name, fn in sorted(globals().items()):
        if name.startswith("test_") and callable(fn):
            try:
                fn()
                print(f"ok    {name}")
            except Exception as e:  # noqa: BLE001
                failed += 1
                print(f"FAIL  {name}: {e!r}")
    sys.exit(1 if failed else 0)
