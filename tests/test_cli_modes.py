import json

import pytest
import os
import pty
import select
import signal
import socket
import subprocess
import time
from pathlib import Path


def test_normalized_mcp_subcommand_performs_handshake(daimonos_binary, tmp_path):
    process = subprocess.Popen(
        [daimonos_binary, "--workspace", str(tmp_path), "mcp"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        request = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "pytest", "version": "1.0.0"},
            },
        }
        process.stdin.write(json.dumps(request) + "\n")
        process.stdin.flush()
        response_line = process.stdout.readline()
        assert response_line, process.stderr.read()
        response = json.loads(response_line)
        assert response["id"] == 1
        assert response["result"]["serverInfo"]["name"] == "daimonos"
    finally:
        process.terminate()
        process.wait(timeout=5)


def test_help_lists_normalized_runtime_subcommands(daimonos_binary):
    completed = subprocess.run(
        [daimonos_binary, "--help"],
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    )
    assert "mcp " in completed.stdout
    assert "daemon " in completed.stdout
    assert "session-daemon " in completed.stdout
    assert "session " in completed.stdout


def test_agent_help_lists_explicit_interactive_and_print_modes(daimonos_binary):
    completed = subprocess.run(
        [daimonos_binary, "agent", "--help"],
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    )

    assert "--interactive" in completed.stdout
    assert "--no-color" in completed.stdout
    assert "--print" in completed.stdout
    assert "--debug-thoughts" in completed.stdout
    assert "--debug-thoughts-path" in completed.stdout


def test_session_daemon_serves_local_attach_and_cleans_socket(
    daimonos_binary, tmp_path
):
    agent_env = tmp_path / "agent.env"
    agent_env.write_text(
        "\n".join(
            [
                "DAIMONOS_AGENT_PROVIDER=openrouter",
                "DAIMONOS_AGENT_MODEL=test/model",
                "DAIMONOS_AGENT_BASE_URL=http://127.0.0.1:1",
                "DAIMONOS_AGENT_APPROVAL_MODE=auto",
                "DAIMONOS_AGENT_API_KEY=test",
                "DAIMONOS_AGENT_COMPACTION=off",
                "",
            ]
        )
    )
    socket_path = tmp_path / "session.sock"
    process = subprocess.Popen(
        [
            daimonos_binary,
            "--workspace",
            str(tmp_path),
            "session-daemon",
            "--socket",
            str(socket_path),
            "--agent-env",
            str(agent_env),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        deadline = time.monotonic() + 5
        while not socket_path.exists() and time.monotonic() < deadline:
            assert process.poll() is None, process.stderr.read()
            time.sleep(0.01)
        assert socket_path.exists()
        client.connect(str(socket_path))
        stream = client.makefile("rw")
        stream.write(
            json.dumps(
                {
                    "type": "attach",
                    "protocol_version": 3,
                    "client": {
                        "id": "pytest",
                        "kind": "headless",
                        "label": "pytest",
                    },
                    "requested_capabilities": ["observe"],
                }
            )
            + "\n"
        )
        stream.write(json.dumps({"type": "detach"}) + "\n")
        stream.flush()

        attached = json.loads(stream.readline())
        snapshot = json.loads(stream.readline())
        assert attached["type"] == "attach_ok"
        assert attached["session_id"]
        assert snapshot["type"] == "snapshot"
        assert snapshot["state"]["session_id"] == attached["session_id"]
    finally:
        client.close()
        process.terminate()
        process.wait(timeout=5)

    assert process.returncode == 0
    assert not socket_path.exists()


def test_interactive_without_tty_falls_back_before_loading_agent_env(
    daimonos_binary, tmp_path
):
    completed = subprocess.run(
        [
            daimonos_binary,
            "--workspace",
            str(tmp_path),
            "agent",
            "--interactive",
            "--provider",
            "openrouter",
            "--model",
            "test/model",
            "--agent-env",
            str(tmp_path / "missing.env"),
        ],
        capture_output=True,
        text=True,
        timeout=5,
    )

    assert completed.returncode != 0
    assert "agent task is required in print mode" in completed.stderr
    assert "--interactive was disabled because stdin or stdout is not a TTY" in completed.stderr
    assert "agent config" not in completed.stderr


def test_concurrent_interactive_ttys_share_bootstrapped_daemon_and_detach(
    daimonos_binary, tmp_path
):
    agent_env = tmp_path / "agent.env"
    agent_env.write_text(
        "\n".join(
            [
                "DAIMONOS_AGENT_PROVIDER=openrouter",
                "DAIMONOS_AGENT_MODEL=test/model",
                "DAIMONOS_AGENT_BASE_URL=http://127.0.0.1:1",
                "DAIMONOS_AGENT_APPROVAL_MODE=auto",
                "DAIMONOS_AGENT_API_KEY=test",
                "DAIMONOS_AGENT_COMPACTION=off",
                "",
            ]
        )
    )
    socket_path = tmp_path / "bootstrapped.sock"
    config_path = tmp_path / "daimonos-bootstrap.toml"
    config_path.write_text(
        "\n".join(
            [
                "[session]",
                f'socket_path = "{socket_path}"',
                "bootstrap_timeout_secs = 5",
                "bootstrap_retry_interval_ms = 10",
                "client_command_timeout_secs = 30",
                "",
            ]
        )
    )
    processes = []
    for _ in range(2):
        master_fd, slave_fd = pty.openpty()
        process = subprocess.Popen(
            [
                daimonos_binary,
                "--workspace",
                str(tmp_path),
                "--config",
                str(config_path),
                "agent",
                "--interactive",
                "--provider",
                "openrouter",
                "--model",
                "test/model",
                "--agent-env",
                str(agent_env),
            ],
            stdin=slave_fd,
            stdout=slave_fd,
            stderr=subprocess.PIPE,
            text=True,
        )
        os.close(slave_fd)
        processes.append((process, master_fd))
    instance_path = tmp_path / "bootstrapped.sock.pid"
    daemon_pid = None
    try:
        deadline = time.monotonic() + 10
        while not instance_path.exists() and time.monotonic() < deadline:
            for process, _ in processes:
                assert process.poll() is None, process.stderr.read()
            time.sleep(0.01)
        assert instance_path.exists()
        daemon_pid = json.loads(instance_path.read_text())["pid"]
        daemon_status = (Path("/proc") / str(daemon_pid) / "status").read_text()
        daemon_ppid = int(
            next(
                line.split()[1]
                for line in daemon_status.splitlines()
                if line.startswith("PPid:")
            )
        )
        assert daemon_ppid not in {process.pid for process, _ in processes}

        terminal_output = {master_fd: b"" for _, master_fd in processes}
        pending = set(terminal_output)
        deadline = time.monotonic() + 15
        while pending and time.monotonic() < deadline:
            for process, _ in processes:
                assert process.poll() is None, process.stderr.read()
            readable, _, _ = select.select(list(pending), [], [], 0.05)
            for master_fd in readable:
                try:
                    terminal_output[master_fd] += os.read(master_fd, 65_536)
                except OSError as error:
                    if error.errno != 5:
                        raise
                    process = next(
                        process
                        for process, process_master in processes
                        if process_master == master_fd
                    )
                    process.wait(timeout=5)
                    raise AssertionError(process.stderr.read()) from error
                if b"\x1b[6n" in terminal_output[master_fd]:
                    os.write(master_fd, b"\x1b[1;1R")
                    pending.remove(master_fd)
        assert not pending
        time.sleep(0.05)
        for _, master_fd in processes:
            os.write(master_fd, b"/quit\r")
        for process, _ in processes:
            process.wait(timeout=10)
            stderr = process.stderr.read()
            assert process.returncode == 0, stderr
        assert socket_path.exists()
    finally:
        for process, _ in processes:
            if process.poll() is None:
                process.terminate()
                process.wait(timeout=5)
        if daemon_pid is not None:
            try:
                os.kill(daemon_pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            deadline = time.monotonic() + 5
            while socket_path.exists() and time.monotonic() < deadline:
                time.sleep(0.01)
        for _, master_fd in processes:
            os.close(master_fd)

    assert not socket_path.exists()
    assert not instance_path.exists()


def test_interactive_context_panel_reads_last_request_without_calling_provider(daimonos_binary, tmp_path):
    import re
    import termios
    from test_agent_oneshot_sessions import FakeProvider, Harness, text_reply
    from test_agent_env_precedence import stop_session_daemons

    provider = FakeProvider([text_reply("panel-check-complete", {"prompt_tokens": 321, "completion_tokens": 7})])
    harness = Harness(daimonos_binary, tmp_path, provider.port)
    sock = tmp_path / "panel.sock"
    harness.config.write_text(f'[session]\nsocket_path="{sock}"\n[analytics]\nenabled=false\n')
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (32, 100))
    proc = subprocess.Popen(harness.command("--interactive", "--no-color"), env=harness.environment(),
                            stdin=slave, stdout=slave, stderr=subprocess.PIPE)
    os.close(slave)

    def wait_for(text):
        data = b""
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            assert proc.poll() is None, proc.stderr.read()
            if not select.select([master], [], [], 0.1)[0]:
                continue
            chunk = os.read(master, 65536)
            if b"\x1b[6n" in chunk:
                os.write(master, b"\x1b[1;1R")
            data += chunk
            # Ratatui can move the cursor over spaces rather than write them.
            visible = re.sub(rb"\x1b\[[?0-9;:]*[a-zA-Z]", b"", data).replace(b" ", b"")
            if text.replace(b" ", b"") in visible:
                return
        raise AssertionError(f"TUI did not display {text!r}: {data[-1000:]!r}")

    try:
        wait_for(b"session")
        os.write(master, b"/context\r")
        wait_for(b"Prompt preview")
        assert not provider.requests
        os.write(master, b"qhello\r")
        wait_for(b"panel-check-complete")
        os.write(master, b"/context\r")
        wait_for(b"321 prompt tokens (provider)")
        os.write(master, b"q/quit\r")
        assert proc.wait(timeout=5) == 0
        assert len(provider.requests) == 1
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(master)
        stop_session_daemons(sock)
        provider.close()


@pytest.mark.parametrize("apply", [False, True], ids=["discard", "apply"])
def test_manual_compaction_preview_discard_or_apply_next_request(daimonos_binary, tmp_path, apply):
    import re
    import termios
    from test_agent_oneshot_sessions import FakeProvider, Harness, text_reply
    from test_agent_env_precedence import stop_session_daemons

    replies = ["first-reply", "second-reply", "private-draft"]
    if apply:
        replies.extend(["other attachment draft", "after failed write draft"])
    provider = FakeProvider([text_reply(s) for s in [*replies, "last-reply"]])
    harness = Harness(daimonos_binary, tmp_path, provider.port)
    sock = tmp_path / "preview.sock"
    harness.config.write_text(f'[session]\nsocket_path="{sock}"\n[analytics]\nenabled=false\n')
    harness.agent_env.write_text(harness.agent_env.read_text().replace("COMPACTION=off", "COMPACTION=on") +
                                "DAIMONOS_AGENT_CONTEXT_WINDOW=100000\nDAIMONOS_AGENT_OUTPUT_RESERVATION=10\n"
                                "DAIMONOS_AGENT_COMPACTION_HIGH_WATER=0.9\nDAIMONOS_AGENT_COMPACTION_LOW_WATER=0.00001\n")
    # A second local attachment gets its own draft and must observe a canonical
    # snapshot after Apply, not a private draft or an unknown v3 event variant.
    peer = None
    wire = None
    def send(frame):
        wire.write((json.dumps(frame) + "\n").encode())
    def receive(kind, **fields):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            line = wire.readline()
            assert line, ("peer disconnected", kind)
            frame = json.loads(line)
            if frame["type"] == kind and all(frame.get(k) == v for k, v in fields.items()):
                return frame
        raise AssertionError(f"no {kind} frame")
    instructions = harness.workspace / "agent-instructions.md"
    instructions.write_text("original launch rules")
    master, slave = pty.openpty()
    termios.tcsetwinsize(slave, (32, 100))
    proc = subprocess.Popen(harness.command("--interactive", "--no-color"), env=harness.environment(),
                            stdin=slave, stdout=slave, stderr=subprocess.PIPE)
    os.close(slave)

    def wait_for(marker):
        deadline = time.monotonic() + 10
        output = b""
        while time.monotonic() < deadline:
            assert proc.poll() is None, proc.stderr.read()
            if not select.select([master], [], [], 0.1)[0]:
                continue
            chunk = os.read(master, 65536)
            if b"\x1b[6n" in chunk:
                os.write(master, b"\x1b[1;1R")
            output += chunk
            if marker in re.sub(rb"\x1b\[[?0-9;:]*[a-zA-Z]", b"", output):
                return
        raise AssertionError(f"Missing {marker!r}: {output[-1000:]!r}")

    try:
        wait_for(b"session")
        for prompt, reply in [(b"alpha", b"first-reply"), (b"bravo", b"second-reply"), (b"/compact", b"private-draft")]:
            os.write(master, prompt + b"\r")
            wait_for(reply)
        if apply:
            import sqlite3
            database=next(harness.home.rglob("sessions.sqlite3"))
            with sqlite3.connect(database.as_uri()+"?mode=ro",uri=True) as db:
                session_id, = db.execute("SELECT session_id FROM sessions").fetchone()
            peer=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
            peer.settimeout(5)
            peer.connect(str(sock))
            wire=peer.makefile("rwb",buffering=0)
            send({"type":"attach","protocol_version":3,"session_id":session_id,"ticket":None,"client":{"id":"second","kind":"terminal","label":"test"},"requested_capabilities":["observe","prompt","configure"]})
            receive("attach_ok")
            before = receive("snapshot")["seq"]
            send({"type":"preview_compaction","request_id":"second-preview"})
            own=receive("compaction_preview",request_id="second-preview")["draft_id"]
            send({"type":"apply_compaction","request_id":"forged","draft_id":"not-this-attachment","summary":"wrong"})
            receive("error",request_id="forged",code="preview_stale")
            # Simulate an I/O failure after archive insertion, before replacement.
            # The TUI still owns an independent live draft when the failed request ends.
            with sqlite3.connect(database) as db:
                db.execute("CREATE TRIGGER reject_apply BEFORE UPDATE ON sessions BEGIN SELECT RAISE(ABORT,'test write failure'); END")
            send({"type":"apply_compaction","request_id":"broken","draft_id":own,"summary":"not committed"})
            receive("error",request_id="broken",code="archive_write_failed")
            with sqlite3.connect(database) as db:
                assert db.execute("SELECT count(*) FROM sqlite_master WHERE name='compaction_archives'").fetchone()[0]==0
                saved=json.loads(db.execute("SELECT payload FROM sessions").fetchone()[0])
                assert "alpha" in json.dumps(saved["messages"]) and "not committed" not in json.dumps(saved)
                db.execute("DROP TRIGGER reject_apply")
            send({"type":"preview_compaction","request_id":"retry-preview"})
            own=receive("compaction_preview",request_id="retry-preview")["draft_id"]
            instructions.write_text("refreshed launch rules")
            os.write(master, b"e" + b"\x7f" * len("private-draft") + b"approved edit\r")
            # The TUI redraws changed cells, not a complete line. Observe the public
            # durability boundary before sending the next ordinary prompt.
            deadline=time.monotonic()+8
            while time.monotonic()<deadline:
                database=next(harness.home.rglob("sessions.sqlite3"),None)
                if database:
                    with sqlite3.connect(database.as_uri()+"?mode=ro",uri=True) as db:
                        row=db.execute("SELECT payload FROM sessions").fetchone()
                        if row and "approved edit" in row[0].decode():
                            assert db.execute("SELECT count(*) FROM compaction_archives").fetchone()[0]==1
                            break
                time.sleep(0.025)
            else:
                raise AssertionError("edited summary was not committed")
            snapshot=receive("snapshot")["state"]
            assert "approved edit" in json.dumps(snapshot["timeline"])
            assert "alpha" not in json.dumps(snapshot["timeline"])
            # A client resuming from the pre-apply watermark needs a full v3 snapshot.
            # Do not satisfy a stale cursor with the old event stream or an empty replay.
            send({"type":"sync_request","last_seen_seq":before})
            repaired=receive("snapshot")["state"]
            assert repaired["timeline"] == snapshot["timeline"]
            send({"type":"apply_compaction","request_id":"stale","draft_id":own,"summary":"must not replace"})
            receive("error",request_id="stale",code="preview_stale")
        else:
            os.write(master, b"q")
        os.write(master, b"charlie\r")
        wait_for(b"last-reply")
        os.write(master, b"/quit\r")
        assert proc.wait(timeout=5) == 0
        assert len(provider.requests) == len(replies) + 1
        summary_request = provider.requests[2]
        assert not summary_request.get("tools")
        assert "alpha" in summary_request["messages"][-1]["content"]
        original = provider.requests[1]["messages"]
        following = provider.requests[-1]["messages"]
        if apply:
            assert "refreshed launch rules" in following[0]["content"]
            assert "original launch rules" not in following[0]["content"]
            assert [m["content"] for m in following[1:-2]] == ["[Summary of earlier conversation: approved edit]", "bravo"]
        else:
            assert following[:-2] == original
        assert [m["content"] for m in following[-2:]] == ["second-reply", "charlie"]
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)
        os.close(master)
        if wire is not None:
            wire.close()
        if peer is not None:
            peer.close()
        stop_session_daemons(sock)
        provider.close()


def test_interactive_bootstrap_failure_is_actionable(daimonos_binary, tmp_path):
    socket_path = tmp_path / "failed-bootstrap.sock"
    config_path = tmp_path / "failed-bootstrap.toml"
    config_path.write_text(
        "\n".join(
            [
                "[session]",
                f'socket_path = "{socket_path}"',
                "bootstrap_timeout_secs = 1",
                "bootstrap_retry_interval_ms = 10",
                "",
            ]
        )
    )
    master_fd, slave_fd = pty.openpty()
    process = subprocess.Popen(
        [
            daimonos_binary,
            "--workspace",
            str(tmp_path),
            "--config",
            str(config_path),
            "agent",
            "--interactive",
            "--agent-env",
            str(tmp_path / "missing.env"),
        ],
        stdin=slave_fd,
        stdout=slave_fd,
        stderr=subprocess.PIPE,
        text=True,
    )
    os.close(slave_fd)
    try:
        process.wait(timeout=5)
        stderr = process.stderr.read()
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=5)
        os.close(master_fd)

    assert process.returncode != 0
    assert "timed out waiting for session daemon" in stderr
    assert "run `daimonos" in stderr
    assert "directly for startup diagnostics" in stderr
    assert not socket_path.exists()


def test_session_daemon_recovers_socket_after_sigkill(daimonos_binary, tmp_path):
    def wait_for_listener(process, path):
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            assert process.poll() is None
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
                try:
                    client.connect(str(path))
                except (FileNotFoundError, ConnectionRefusedError):
                    time.sleep(0.01)
                else:
                    return
        raise AssertionError(f"session daemon did not listen on {path}")

    agent_env = tmp_path / "agent.env"
    agent_env.write_text(
        "\n".join(
            [
                "DAIMONOS_AGENT_PROVIDER=openrouter",
                "DAIMONOS_AGENT_MODEL=test/model",
                "DAIMONOS_AGENT_BASE_URL=http://127.0.0.1:1",
                "DAIMONOS_AGENT_APPROVAL_MODE=auto",
                "DAIMONOS_AGENT_API_KEY=test",
                "DAIMONOS_AGENT_COMPACTION=off",
                "",
            ]
        )
    )
    socket_path = tmp_path / "stale.sock"
    instance_path = tmp_path / "stale.sock.pid"
    command = [
        daimonos_binary,
        "--workspace",
        str(tmp_path),
        "session-daemon",
        "--socket",
        str(socket_path),
        "--agent-env",
        str(agent_env),
    ]

    first = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    second = None
    try:
        deadline = time.monotonic() + 10
        while not instance_path.exists() and time.monotonic() < deadline:
            assert first.poll() is None
            time.sleep(0.01)
        first_pid = json.loads(instance_path.read_text())["pid"]
        wait_for_listener(first, socket_path)
        first.kill()
        first.wait(timeout=5)
        assert socket_path.exists()

        second = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.monotonic() + 10
        second_pid = first_pid
        while second_pid == first_pid and time.monotonic() < deadline:
            assert second.poll() is None
            if instance_path.exists():
                second_pid = json.loads(instance_path.read_text())["pid"]
            time.sleep(0.01)
        assert second_pid == second.pid
        wait_for_listener(second, socket_path)
    finally:
        if first.poll() is None:
            first.kill()
            first.wait(timeout=5)
        if second is not None and second.poll() is None:
            second.terminate()
            second.wait(timeout=5)

    assert not socket_path.exists()
    assert not instance_path.exists()


def test_version_reports_build_identity_without_starting_services(daimonos_binary, tmp_path):
    import re
    import tomllib

    embedded = os.environ.get("DAIMONOS_SOURCE_COMMIT", "unknown")
    override = "1" * 40 if embedded != "1" * 40 else "2" * 40
    package = tomllib.loads((Path(__file__).resolve().parents[1] / "Cargo.toml").read_text())["package"]["version"]
    run = subprocess.run([daimonos_binary, "--version"], cwd=tmp_path,
                         env={"HOME": str(tmp_path), "PATH": "", "DAIMONOS_SOURCE_COMMIT": override},
                         text=True, capture_output=True, timeout=5)
    assert run.returncode == 0 and not run.stderr, run.stderr
    lines = run.stdout.splitlines()
    assert lines[0] == f"daimonos {package}"
    assert lines[1] == f"source_commit {embedded}" and override not in run.stdout
    for args in (["--version", "mcp"], ["daemon", "--version"]):
        other = subprocess.run([daimonos_binary, *args], cwd=tmp_path, text=True, capture_output=True, timeout=5)
        assert other.returncode == 0 and other.stdout == run.stdout
    bad = subprocess.run([daimonos_binary, "--version", "--not-a-real-option"], text=True, capture_output=True, timeout=5)
    assert bad.returncode == 2 and not bad.stdout
    assert re.fullmatch(r"tool_contract_version [0-9]+\.[0-9]+\.[0-9]+", lines[2])
    assert not list(tmp_path.iterdir())
