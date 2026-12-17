"""Tests for exec MCP tool."""

import json
import time


def test_exec_captures_stdout(daimonos):
    result = daimonos.call_tool("exec", {
        "command": "echo",
        "args": ["hello world"],
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert content["out"] == "hello world"


def test_exec_captures_stderr_and_exit_code(daimonos):
    result = daimonos.call_tool("exec", {
        "command": "sh",
        "args": ["-c", "echo oops >&2; exit 7"],
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 7
    assert content["err"] == "oops"


def test_exec_with_env(daimonos):
    result = daimonos.call_tool("exec", {
        "command": "sh",
        "args": ["-c", "echo $MY_TEST_VAR"],
        "env": {"MY_TEST_VAR": "from_test"},
    })
    content = json.loads(result["content"][0]["text"])
    assert content["out"] == "from_test"


def test_exec_nonexistent_command(daimonos):
    result = daimonos.call_tool("exec", {
        "command": "/nonexistent_binary_xyz",
    })
    assert result.get("isError") is True


def test_exec_uses_workspace_cwd(daimonos):
    result = daimonos.call_tool("exec", {
        "command": "pwd",
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert content["out"] == daimonos.workspace


def test_exec_inherits_path_with_common_tool_dirs(daimonos):
    """Verify PATH includes auto-detected tool directories."""
    result = daimonos.call_tool("exec", {
        "command": "sh",
        "args": ["-c", "echo $PATH"],
    })
    content = json.loads(result["content"][0]["text"])
    path = content["out"]
    # PATH should contain the parent's PATH entries
    assert "/usr" in path, f"PATH should contain system dirs: {path}"


def test_exec_finds_cargo_directly(daimonos):
    """cargo should be found without sh -c wrapper if ~/.cargo/bin exists."""
    import os
    cargo_bin = os.path.expanduser("~/.cargo/bin/cargo")
    if not os.path.isfile(cargo_bin):
        import pytest
        pytest.skip("cargo not installed")

    result = daimonos.call_tool("exec", {
        "command": "cargo",
        "args": ["--version"],
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert "cargo" in content["out"]


def test_exec_large_output_is_capped(daimonos):
    """Very large stdout should be truncated with a notice."""
    result = daimonos.call_tool("exec", {
        "command": "sh",
        "args": ["-c", "seq 1 200000"],
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    out = content["out"]
    assert "truncated" in out
    assert "1\n" in out
    assert "200000" in out


def test_exec_filter_pip_install_success(daimonos):
    """Successful pip install should be compressed to summary."""
    result = daimonos.call_tool("exec", {
        "command": "sh",
        "args": ["-c",
                 "echo 'Collecting requests\\n"
                 "  Downloading requests-2.31.0.tar.gz (110 kB)\\n"
                 "Installing collected packages: requests\\n"
                 "Successfully installed requests-2.31.0'"],
    })
    # This goes through sh -c echo, which the classifier won't match
    # (it's "sh" not "pip"). Test the actual filter via a real pip call:
    # Instead, test with a direct command that the classifier will match.
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0


def test_exec_filter_build_success(daimonos):
    """Successful cargo build via exec should return structured output (plugin redirect)."""
    import os
    cargo_bin = os.path.expanduser("~/.cargo/bin/cargo")
    if not os.path.isfile(cargo_bin):
        import pytest
        pytest.skip("cargo not installed")

    daimonos.call_tool("write_file", {
        "path": "filter_test/Cargo.toml",
        "content": '[package]\nname = "filter_test"\nversion = "0.1.0"\nedition = "2021"\n',
    })
    daimonos.call_tool("exec", {
        "command": "mkdir",
        "args": ["-p", "filter_test/src"],
    })
    daimonos.call_tool("write_file", {
        "path": "filter_test/src/main.rs",
        "content": "fn main() { println!(\"hello\"); }\n",
    })

    result = daimonos.call_tool("exec", {
        "command": "cargo build",
        "cwd": "filter_test",
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    out = content["out"]
    # Plugin redirect returns structured JSON; filter returns "ok"
    assert "ok" in out
    # Should NOT contain verbose compile output
    assert "Compiling" not in out


def test_exec_filter_test_runner(daimonos):
    """cargo test via exec should return compact output (plugin redirect or filter)."""
    import os
    cargo_bin = os.path.expanduser("~/.cargo/bin/cargo")
    if not os.path.isfile(cargo_bin):
        import pytest
        pytest.skip("cargo not installed")

    daimonos.call_tool("write_file", {
        "path": "filter_test2/Cargo.toml",
        "content": '[package]\nname = "filter_test2"\nversion = "0.1.0"\nedition = "2021"\n',
    })
    daimonos.call_tool("exec", {
        "command": "mkdir",
        "args": ["-p", "filter_test2/src"],
    })
    daimonos.call_tool("write_file", {
        "path": "filter_test2/src/lib.rs",
        "content": (
            "#[cfg(test)]\nmod tests {\n"
            "    #[test]\n    fn test_a() { assert!(true); }\n"
            "    #[test]\n    fn test_b() { assert!(true); }\n"
            "    #[test]\n    fn test_c() { assert!(true); }\n"
            "}\n"
        ),
    })

    result = daimonos.call_tool("exec", {
        "command": "cargo test",
        "cwd": "filter_test2",
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    out = content["out"]
    # Plugin redirect: structured JSON with "passed":3
    # Filter fallback: text with "3 passed"
    assert "passed" in out or "3 passed" in out
    # Should NOT contain verbose individual test lines
    assert "test tests::test_a ... ok" not in out


def test_exec_filter_passthrough_for_unknown_commands(daimonos):
    """Unknown commands should pass through unfiltered."""
    result = daimonos.call_tool("exec", {
        "command": "echo",
        "args": ["raw output preserved"],
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert content["out"] == "raw output preserved"


def test_exec_plugin_redirect_cargo_test(daimonos):
    """exec('cargo test') should redirect through native cargo plugin."""
    import os
    cargo_bin = os.path.expanduser("~/.cargo/bin/cargo")
    if not os.path.isfile(cargo_bin):
        import pytest
        pytest.skip("cargo not installed")

    daimonos.call_tool("write_file", {
        "path": "redirect_test/Cargo.toml",
        "content": '[package]\nname = "redirect_test"\nversion = "0.1.0"\nedition = "2021"\n',
    })
    daimonos.call_tool("exec", {"command": "mkdir", "args": ["-p", "redirect_test/src"]})
    daimonos.call_tool("write_file", {
        "path": "redirect_test/src/lib.rs",
        "content": (
            "#[cfg(test)]\nmod tests {\n"
            "    #[test]\n    fn passes() { assert!(true); }\n"
            "}\n"
        ),
    })

    result = daimonos.call_tool("exec", {
        "command": "cargo test",
        "cwd": "redirect_test",
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    # Should have the via:plugin marker indicating redirect happened
    assert content.get("via") == "plugin", f"expected plugin redirect, got: {content}"
    # Output should be structured JSON from the cargo plugin
    out = content["out"]
    parsed = json.loads(out)
    assert "passed" in parsed or "ok" in parsed, f"expected structured output, got: {out}"


def test_exec_plugin_redirect_git_status(daimonos):
    """exec('git status') should redirect through native git plugin."""
    # Init a git repo in the workspace
    daimonos.call_tool("exec", {"command": "git init"})
    daimonos.call_tool("exec", {
        "command": "git",
        "args": ["config", "user.email", "test@test.com"],
    })
    daimonos.call_tool("exec", {
        "command": "git",
        "args": ["config", "user.name", "Test"],
    })

    result = daimonos.call_tool("exec", {"command": "git status"})
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert content.get("via") == "plugin", f"expected plugin redirect, got: {content}"
    out = json.loads(content["out"])
    assert "clean" in out or "untracked" in out or "modified" in out, f"got: {out}"


def test_exec_plugin_redirect_preserves_raw_for_unknown(daimonos):
    """Commands that don't match a plugin should go through raw exec."""
    result = daimonos.call_tool("exec", {"command": "echo via-test"})
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert content.get("via") is None
    assert content["out"] == "via-test"


def test_exec_argv_git_is_verbatim_plugin_passthrough(daimonos):
    """`exec("git", [...])` keeps git's exact text but counts as a redirect (#1540).

    Scripts parse exec stdout, so the argv form must never be swapped for the
    plugin's structured JSON; it runs verbatim under the git plugin's
    non-interactive environment and is attributed to the plugin.
    """
    import subprocess
    import time

    ws = daimonos.workspace
    for args in (
        ["init", "-b", "main"],
        ["config", "user.email", "t@t"],
        ["config", "user.name", "T"],
        ["config", "commit.gpgsign", "false"],
        ["commit", "--allow-empty", "-m", "first line"],
    ):
        subprocess.run(["git", *args], cwd=ws, check=True, capture_output=True)

    def redirects():
        time.sleep(0.3)
        info = json.loads(daimonos.call_tool("workspace_info", {})["content"][0]["text"])
        return info["analytics"]["redirects"]

    before = redirects()
    result = daimonos.call_tool("exec", {"command": "git", "args": ["log", "-1", "--format=%s"]})
    content = json.loads(result["content"][0]["text"])
    assert content == {"exit": 0, "out": "first line"}
    assert redirects() == before + 1


def test_exec_reports_a_background_process_it_killed(daimonos):
    """#1612: exec owns its child's process group and SIGKILLs it at settlement,
    so a detached job dies moments after a successful-looking result. The result
    said `exit 0` and printed a live pid, which cost a reported session of
    debugging. It must now say what it destroyed, and name the supported tool."""
    result = daimonos.call_tool("exec", {
        "command": "bash",
        "args": ["-c", "nohup sleep 30 >/dev/null 2>&1 </dev/null & echo pid=$!"],
    })
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert content["retired_descendants"] is True, content
    assert "background" in content["warn"], content["warn"]


def test_exec_stays_quiet_when_it_kills_nothing(daimonos):
    """The other half: an ordinary command must not carry the warning, or it
    becomes noise on every call and stops being read."""
    result = daimonos.call_tool("exec", {"command": "echo", "args": ["plain"]})
    content = json.loads(result["content"][0]["text"])
    assert content["exit"] == 0
    assert "retired_descendants" not in content, content
    assert "warn" not in content, content


def test_background_job_outlives_the_call_that_started_it(daimonos):
    """#1612 part two: the bg/poll/kill opcodes existed but were never exported,
    so no MCP or agent client had any supported way to run a long job. Starting
    one must survive a later exec call -- the exact thing `nohup` could not do."""
    started = daimonos.call_tool("background", {
        "action": "start",
        "command": "bash",
        "args": ["-c", "sleep 2; echo survived > marker.txt"],
    })
    pid = json.loads(started["content"][0]["text"])["pid"]

    waited = daimonos.call_tool("exec", {
        "command": "bash",
        "args": ["-c", "sleep 4; cat marker.txt 2>/dev/null || echo NO_MARKER"],
    })
    assert json.loads(waited["content"][0]["text"])["out"] == "survived"

    polled = daimonos.call_tool("background", {"action": "poll", "pid": pid})
    assert json.loads(polled["content"][0]["text"])["running"] is False


def test_background_kill_stops_a_running_job(daimonos):
    started = daimonos.call_tool("background", {
        "action": "start",
        "command": "sleep",
        "args": ["60"],
    })
    pid = json.loads(started["content"][0]["text"])["pid"]
    killed = daimonos.call_tool("background", {"action": "kill", "pid": pid})
    assert json.loads(killed["content"][0]["text"])["ok"] is True
    gone = daimonos.call_tool("background", {"action": "poll", "pid": pid})
    assert gone.get("isError") is True, gone
    assert "no process with pid" in gone["content"][0]["text"], gone


def test_background_list_recovers_a_pid_the_caller_lost(daimonos):
    """#1752: poll and kill both need the pid start returned. An agent that
    lost it -- compacted context, new session, crash between turns -- had no
    way back to a running job. list is that way back."""
    started = daimonos.call_tool(
        "background", {"action": "start", "command": "sleep", "args": ["60"]}
    )
    pid = json.loads(started["content"][0]["text"])["pid"]

    # Everything below uses only the listing, never the pid above.
    listed = daimonos.call_tool("background", {"action": "list"})
    payload = json.loads(listed["content"][0]["text"])
    jobs = payload["jobs"]
    assert len(jobs) == 1, payload
    assert jobs[0]["running"] is True, payload
    assert jobs[0]["command"] == "sleep 60", payload

    recovered = jobs[0]["pid"]
    assert recovered == pid, payload

    killed = daimonos.call_tool("background", {"action": "kill", "pid": recovered})
    assert json.loads(killed["content"][0]["text"])["ok"] is True, killed

    after = json.loads(
        daimonos.call_tool("background", {"action": "list"})["content"][0]["text"]
    )
    assert after["jobs"] == [], after


def test_background_list_is_empty_with_no_jobs(daimonos):
    listed = daimonos.call_tool("background", {"action": "list"})
    assert json.loads(listed["content"][0]["text"])["jobs"] == []


def test_background_list_takes_no_pid(daimonos):
    """A pid must not be required: needing one would defeat the purpose."""
    listed = daimonos.call_tool("background", {"action": "list"})
    assert listed.get("isError") is not True, listed
    assert "jobs" in json.loads(listed["content"][0]["text"])


def test_background_list_shows_a_finished_job_that_was_never_polled(daimonos):
    """#1752 (reviewer S3): discovering that a job finished should not require
    already knowing its pid. The entry stays until poll collects it."""
    daimonos.call_tool("background", {"action": "start", "command": "true"})

    deadline = time.time() + 10
    while time.time() < deadline:
        jobs = json.loads(
            daimonos.call_tool("background", {"action": "list"})["content"][0]["text"]
        )["jobs"]
        assert len(jobs) == 1, jobs
        if jobs[0]["running"] is False:
            break
        time.sleep(0.1)
    else:
        raise AssertionError("the finished job never showed as not running")

    # Exited normally, so a code is reported and no signal is.
    assert jobs[0]["exit"] == 0, jobs
    assert "signal" not in jobs[0], jobs

    # Listing is observation only: poll, not list, collects and removes it.
    polled = json.loads(
        daimonos.call_tool("background", {"action": "poll", "pid": jobs[0]["pid"]})[
            "content"
        ][0]["text"]
    )
    assert polled.get("exit") == 0 or polled.get("code") == 0, polled
    after = json.loads(
        daimonos.call_tool("background", {"action": "list"})["content"][0]["text"]
    )
    assert after["jobs"] == [], after


def test_background_list_names_the_signal_for_a_signalled_job(daimonos):
    """#1752 (reviewer S1): a signalled process has no exit code, so flattening
    it to exit: -1 cannot be told apart from a genuine -1.

    Note the job signals itself: `kill` removes the entry, so a job stopped
    through the tool never appears in a listing at all. This branch is reached
    by a job that dies by signal on its own -- self-signalled, OOM-killed, or
    killed by something outside the session.

    Two details are load-bearing, and earlier versions of this test got both
    wrong (reporting `exit: 143`, then `exit: 137`, in CI only):

    - `command` and `args` are passed separately. `build_command` wraps a
      single spaced command in `sh -c`, so "sh -c '...'" becomes two shells:
      the inner one dies by the signal and the outer reports it as an exit
      code. Whether the outer execs the inner, collapsing them, is
      shell-dependent -- hence passing locally and failing in CI. Split this
      way, `sh` is the direct child and `$$` is its own pid.
    - SIGKILL, not SIGTERM: SIGTERM can be handled, and a shell that handles
      it exits with 128+15 instead of dying by it. SIGKILL cannot be caught."""
    daimonos.call_tool(
        "background",
        {"action": "start", "command": "sh", "args": ["-c", "kill -KILL $$"]},
    )

    deadline = time.time() + 10
    while time.time() < deadline:
        jobs = json.loads(
            daimonos.call_tool("background", {"action": "list"})["content"][0]["text"]
        )["jobs"]
        assert len(jobs) == 1, jobs
        if jobs[0]["running"] is False:
            break
        time.sleep(0.1)
    else:
        raise AssertionError("the signalled job never showed as not running")

    assert jobs[0].get("signal") == 9, jobs
    assert "exit" not in jobs[0], jobs
