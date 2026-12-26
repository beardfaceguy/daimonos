"""The tests must not use the home directory of the developer (vikunja #1619)."""
import os
import pwd
import sqlite3
from contextlib import closing
from pathlib import Path


def test_daimonos_keeps_its_state_in_the_home_of_the_test_run(daimonos):
    real_home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    assert Path.home() != real_home
    assert "XDG_STATE_HOME" not in os.environ and "XDG_CONFIG_HOME" not in os.environ

    result = daimonos.call_tool("exec", {"command": "echo", "args": ["isolated"]})
    assert not result.get("isError"), result

    # Without `db_path`, the database is in the home that the server sees.
    with closing(sqlite3.connect(Path.home() / ".daimonos" / "analytics.db")) as db:
        assert db.execute("SELECT count(*) FROM tool_calls WHERE tool_name = 'exec'").fetchone()[0] >= 1


def test_the_home_of_the_test_run_has_the_tools_of_the_real_one():
    """A test that needs cargo or `gh` must not be skipped because of the isolation."""
    real_home = Path(pwd.getpwuid(os.getuid()).pw_dir)
    for tool_dir in (".cargo", ".rustup", ".config/gh"):
        assert (Path.home() / tool_dir).exists() == (real_home / tool_dir).exists(), tool_dir
