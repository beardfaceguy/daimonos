"""A small terminal model, so a test can read the TUI screen (vikunja #1816).

Ratatui sends only the cells that changed. When new text is drawn over a screen
that already has some of the same characters in place, those characters are
never sent. The text is then on the screen but not in the output stream, so a
test must search the screen.

The model knows only the sequences that daimonos sends. Any other sequence that
could move or change text fails the test: add it here, do not ignore it.
"""

import codecs
import fcntl
import os
import pty
import re
import select
import subprocess
import termios
import time
import unicodedata

CSI = re.compile(r"\x1b\[([<=>?]?)([0-9;:]*)([@-~])")
CSI_PREFIX = re.compile(r"\x1b(\[[<=>?]?[0-9;:]*)?")


class Screen:
    """The text of a terminal, rebuilt from every byte that it received."""

    def __init__(self, rows, columns):
        self.rows, self.columns = rows, columns
        self.row = self.column = 0
        self.pending = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")()
        self.clear()
        # The rows of the last complete frame. A half-drawn frame can pair new
        # text with an old status line.
        self.frame = [""] * rows

    def clear(self):
        self.cells = [[" "] * self.columns for _ in range(self.rows)]

    def shows(self, wanted):
        """Whether one row of the last complete frame has a text or a pattern."""
        if isinstance(wanted, re.Pattern):
            return any(wanted.search(row) for row in self.frame)
        return any(wanted in row for row in self.frame)

    def feed(self, data):
        """Apply output. Return the replies that a terminal gives to queries."""
        text = self.pending + self.decoder.decode(data)
        self.pending = ""
        replies = b""
        position = 0
        while position < len(text):
            if text[position] != "\x1b":
                self._print(text[position])
                position += 1
                continue
            match = CSI.match(text, position)
            if match is None:
                assert CSI_PREFIX.fullmatch(text, position), \
                    f"terminal model: unsupported escape {text[position:position + 12]!r}"
                self.pending = text[position:]
                break
            replies += self._control(*match.groups())
            position = match.end()
        return replies

    def _print(self, character):
        if character == "\r":
            self.column = 0
        elif character == "\n":
            assert self.row + 1 < self.rows, "terminal model: scrolling is not supported"
            self.row += 1
        else:
            assert character.isprintable() and not unicodedata.combining(character) \
                and unicodedata.east_asian_width(character) not in "WF", \
                f"terminal model: unsupported character {character!r}"
            assert self.column < self.columns, "terminal model: line wrap is not supported"
            self.cells[self.row][self.column] = character
            self.column += 1

    def _control(self, private, parameters, final):
        if (private, final) == ("", "H"):
            row, column = (int(p or 1) for p in (parameters or "1;1").split(";"))
            self.row, self.column = row - 1, column - 1
        elif (private, parameters, final) == ("", "2", "J"):
            self.clear()
        elif private == "?" and final in "hl":
            if parameters == "1049":
                self.clear()
            elif parameters == "25":
                # Ratatui shows or hides the cursor at the end of each frame.
                self.frame = ["".join(cells).rstrip() for cells in self.cells]
        elif (private, parameters, final) == ("", "6", "n"):
            return f"\x1b[{self.row + 1};{self.column + 1}R".encode()
        elif (private, final) == ("", "c"):
            return b"\x1b[?62c"
        else:
            # Colours, and the keyboard protocol query, which stays unanswered:
            # this terminal does not support that protocol.
            assert final == "m" or (private, final) == ("?", "u"), \
                f"terminal model: unsupported sequence CSI {private}{parameters}{final}"
        return b""


class Tui:
    """A program that runs on a modelled terminal."""

    def __init__(self, command, env, rows=32, columns=100):
        self.screen = Screen(rows, columns)
        self.master, slave = pty.openpty()
        try:
            termios.tcsetwinsize(slave, (rows, columns))
            # Crossterm reads the size from /dev/tty. The program needs this
            # terminal as its controlling terminal, or it gets the size of the
            # one that pytest was started from (vikunja #1859).
            self.process = subprocess.Popen(command, env=env, stdin=slave, stdout=slave,
                                            stderr=subprocess.PIPE, start_new_session=True,
                                            preexec_fn=lambda: fcntl.ioctl(0, termios.TIOCSCTTY, 0))
        except BaseException:
            os.close(self.master)
            raise
        finally:
            os.close(slave)
        self.closed = False

    def send(self, keys):
        os.write(self.master, keys.encode())

    def wait_for(self, *wanted, timeout=10):
        """Wait until one complete frame shows everything in `wanted`.

        The screen keeps old text. Use `press` when the text must be new.
        """
        deadline = time.monotonic() + timeout
        while not all(self.screen.shows(item) for item in wanted):
            left = deadline - time.monotonic()
            assert left > 0, f"TUI did not display {self._missing(wanted)}:\n" + "\n".join(self.screen.frame)
            self._read(min(left, 0.1))

    def press(self, keys, new, *also, timeout=10):
        """Send keys, then wait for the new state that they cause.

        `new` must not be on the screen before the keys are sent. Otherwise the
        wait would accept old text. `also` must hold in the same frame.
        """
        while self._read(0):
            pass
        assert not self.screen.shows(new), \
            f"{new!r} is already on the screen, so it cannot prove a new state:\n" + "\n".join(self.screen.frame)
        self.send(keys)
        self.wait_for(new, *also, timeout=timeout)

    def _missing(self, wanted):
        return ", ".join(repr(getattr(item, "pattern", item)) for item in wanted if not self.screen.shows(item))

    def _read(self, timeout):
        """Apply the output that is available. Return whether there was any."""
        if not select.select([self.master], [], [], timeout)[0]:
            assert self.process.poll() is None, self._exit_report()
            return False
        try:
            data = os.read(self.master, 65536)
        except OSError:
            # Linux reports EIO when the program closed its side.
            self.process.wait(timeout=5)
            raise AssertionError(self._exit_report()) from None
        replies = self.screen.feed(data)
        if replies:
            os.write(self.master, replies)
        return True

    def _exit_report(self):
        return f"TUI exited with {self.process.returncode}: {self.process.stderr.read().decode(errors='replace')}"

    def close(self):
        """Stop the program if it still runs, and release the terminal."""
        if self.closed:
            return
        self.closed = True
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait(timeout=5)
        self.process.stderr.close()
        os.close(self.master)
