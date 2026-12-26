"""Tests for the terminal model that the TUI tests read (vikunja #1816)."""

import os
import re
import sys

import pytest

from tui_screen import Screen, Tui

FRAME_END = b"\x1b[0m\x1b[?25h"


def strip_escapes(data):
    """What the TUI tests searched before #1816: the stream, not the screen."""
    return re.sub(rb"\x1b\[[?0-9;:]*[a-zA-Z]", b"", data)


def test_text_that_reuses_cells_is_on_the_screen_but_not_in_the_stream():
    screen = Screen(3, 40)
    screen.feed(b"\x1b[2;1HPrompt preview: 300 prompt tokens" + FRAME_END)
    assert screen.shows("300 prompt tokens")
    # Ratatui sends only the cells that changed: "300" becomes "321".
    update = b"\x1b[2;18H21" + FRAME_END
    assert b"321 prompt tokens" not in strip_escapes(update)
    screen.feed(update)
    assert screen.shows("321 prompt tokens")
    assert not screen.shows("300 prompt tokens")


def test_a_frame_is_visible_only_when_it_is_complete():
    screen = Screen(2, 20)
    screen.feed(b"\x1b[2;1Hidle   " + FRAME_END)
    screen.feed(b"\x1b[1;1Hreply")
    assert not screen.shows("reply")
    screen.feed(b"\x1b[2;1Hrunning" + FRAME_END)
    assert screen.frame == ["reply", "running"]


def test_sequences_and_characters_may_be_split_between_reads():
    data = "\x1b[2J\x1b[1;3Hidle · ok│".encode() + FRAME_END
    whole = Screen(2, 20)
    whole.feed(data)
    split = Screen(2, 20)
    for index in range(len(data)):
        split.feed(data[index:index + 1])
    assert whole.frame == split.frame == ["  idle · ok│", ""]


def test_text_does_not_match_across_rows():
    screen = Screen(2, 5)
    screen.feed(b"\x1b[1;1Hfirst\x1b[2;1Hreply" + FRAME_END)
    assert not screen.shows("firstreply")


def test_clear_and_alternate_screen_remove_old_text():
    for sequence in (b"\x1b[2J", b"\x1b[?1049h"):
        screen = Screen(1, 10)
        screen.feed(b"old" + FRAME_END + sequence + FRAME_END)
        assert screen.frame == [""]


def test_terminal_queries_are_answered():
    screen = Screen(5, 20)
    assert screen.feed(b"\x1b[3;4H\x1b[6n") == b"\x1b[3;4R"
    assert screen.feed(b"\x1b[?u\x1b[c") == b"\x1b[?62c"


@pytest.mark.parametrize("data", [b"\x1b[2K", b"\x1b[3A", b"\x1b[1J", b"\x1bM", "漢".encode(), b"\t"])
def test_unsupported_output_fails_instead_of_drifting(data):
    with pytest.raises(AssertionError, match="terminal model"):
        Screen(2, 10).feed(data)


@pytest.fixture
def run_tui():
    """Run a Python snippet as the program behind a `Tui`."""
    opened = []

    def start(source):
        tui = Tui([sys.executable, "-c", source], dict(os.environ))
        opened.append(tui)
        return tui

    yield start
    for tui in opened:
        tui.close()


# Draw one frame, then one more frame for each line that arrives.
ECHO = r"""
import sys, tty
tty.setraw(0)
def frame(row, text):
    sys.stdout.write(f"\x1b[{row};1H{text}\x1b[?25h"); sys.stdout.flush()
frame(1, "ready")
for row in range(2, 9):
    line = ""
    while (key := sys.stdin.read(1)) != "\r":
        line += key
    frame(row, "got " + line)
"""


def test_press_waits_for_the_new_state(run_tui):
    tui = run_tui(ECHO)
    tui.wait_for("ready")
    tui.press("one\r", "got one")
    tui.press("two\r", "got two")


def test_press_refuses_text_that_is_already_on_the_screen(run_tui):
    tui = run_tui(ECHO)
    tui.wait_for("ready")
    tui.press("one\r", "got one")
    with pytest.raises(AssertionError, match="already"):
        tui.press("one\r", "got one")


def test_wait_failure_shows_the_screen(run_tui):
    tui = run_tui(ECHO)
    with pytest.raises(AssertionError, match="(?s)did not display 'absent'.*ready"):
        tui.wait_for("absent", timeout=1)


def test_wait_reports_the_stderr_of_a_program_that_exited(run_tui):
    tui = run_tui("import sys; sys.exit('startup failed')")
    with pytest.raises(AssertionError, match="startup failed"):
        tui.wait_for("ready")


def test_close_ends_the_program_and_releases_the_terminal(run_tui):
    tui = run_tui(ECHO)
    tui.wait_for("ready")
    tui.close()
    assert tui.process.poll() is not None
    with pytest.raises(OSError):
        os.fstat(tui.master)
    tui.close()


def test_the_program_sees_the_modelled_terminal_size(run_tui):
    tui = run_tui("import os, time; print(*os.get_terminal_size(), end='\\x1b[?25h', flush=True); time.sleep(30)")
    tui.wait_for("100 32")


def test_a_program_sees_the_modelled_terminal_as_its_own(tmp_path):
    # Crossterm reads the size from /dev/tty, not from stdout. Without its own
    # controlling terminal, a program gets the size of the terminal that pytest
    # was started from, and draws outside the model (vikunja #1859).
    program = "import os; rows = os.get_terminal_size(os.open('/dev/tty', os.O_RDWR)); " \
        "print(f'{rows.lines}x{rows.columns}\\x1b[?25h', end='', flush=True); input()"
    tui = Tui([sys.executable, "-c", program], dict(os.environ), rows=7, columns=43)
    try:
        tui.wait_for("7x43")
    finally:
        tui.close()
