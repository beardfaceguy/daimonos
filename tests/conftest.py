from __future__ import annotations

import atexit
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import List, Optional

import pytest

# A `cargo` availability probe is a rustup shim; inside a project pinning a
# toolchain via rust-toolchain.toml it would download and install that toolchain
# (~615 MB, network) when $HOME lacks .rustup. Forbid auto-install for every
# daimonos subprocess a test starts (including tests that replace HOME), so the
# suite never triggers a toolchain download. setdefault leaves an explicit
# outer value untouched.
os.environ.setdefault("RUSTUP_AUTO_INSTALL", "0")

# Folders of the real home that tools need: cargo and rustup, the sign-in of
# `gh`, and Python packages installed with `pip install --user`.
TOOL_DIRS = (".cargo", ".rustup", ".config/gh", ".local/lib")


def _isolate_home():
    """Give the test run its own home, so that no test uses the real
    `~/.daimonos` or `~/.config/daimonos` (vikunja #1619).

    This runs on import, before a test module can read HOME. A pytest-xdist
    worker inherits the home of the process that started it.
    """
    if os.environ.get("HOME") == os.environ.get("DAIMONOS_TEST_HOME", ""):
        return
    real_home = Path.home()
    home = Path(tempfile.mkdtemp(prefix="daimonos-test-home-")).resolve()
    # This removes the links below, not the folders they point to.
    atexit.register(shutil.rmtree, home, ignore_errors=True)
    for name in TOOL_DIRS:
        if (real_home / name).is_dir():
            (home / name).parent.mkdir(parents=True, exist_ok=True)
            (home / name).symlink_to(real_home / name)
    os.environ["HOME"] = os.environ["DAIMONOS_TEST_HOME"] = str(home)
    for name in ("XDG_CONFIG_HOME", "XDG_STATE_HOME"):
        os.environ.pop(name, None)


_isolate_home()


class DaimonosClient:
    """Manages a daimonos subprocess and sends JSON-RPC over stdio."""

    def __init__(self, process, workspace):
        self.process = process
        self.workspace = workspace
        self._id = 0
        # Server-initiated notifications (no "id") seen while reading responses.
        self.notifications: List[dict] = []

    def _next_id(self):
        self._id += 1
        return self._id

    def send_raw(self, msg: dict) -> Optional[dict]:
        """Send a JSON-RPC message. Returns the response, or None for notifications.

        Server-initiated notifications (messages without an ``id``) may be
        interleaved with responses — e.g. ``notifications/tools/list_changed``.
        They are stashed in ``self.notifications`` and skipped so the returned
        value always matches the request ``id`` we sent.
        """
        line = json.dumps(msg) + "\n"
        self.process.stdin.write(line.encode())
        self.process.stdin.flush()
        if "id" not in msg:
            return None
        want_id = msg["id"]
        while True:
            resp_line = self.process.stdout.readline()
            if not resp_line:
                raise RuntimeError("daimonos process closed stdout unexpectedly")
            parsed = json.loads(resp_line)
            if parsed.get("id") == want_id:
                return parsed
            # Anything else (notification or unrelated id) is not our response.
            self.notifications.append(parsed)

    def drain_notifications(self, method: Optional[str] = None) -> List[dict]:
        """Return collected notifications, optionally filtered by method."""
        if method is None:
            return list(self.notifications)
        return [n for n in self.notifications if n.get("method") == method]

    def call_tool(self, name: str, arguments: Optional[dict] = None) -> dict:
        req = {
            "jsonrpc": "2.0",
            "id": self._next_id(),
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments or {}},
        }
        resp = self.send_raw(req)
        if "error" in resp:
            raise RuntimeError(f"RPC error: {resp['error']}")
        return resp.get("result", {})

    def list_tools(self) -> List[dict]:
        req = {
            "jsonrpc": "2.0",
            "id": self._next_id(),
            "method": "tools/list",
            "params": {},
        }
        resp = self.send_raw(req)
        if "error" in resp:
            raise RuntimeError(f"RPC error: {resp['error']}")
        return resp.get("result", {}).get("tools", [])


def _handshake(proc, workspace) -> DaimonosClient:
    """Wrap a spawned daimonos process in a client and run the MCP handshake."""
    client = DaimonosClient(proc, str(workspace))
    init_resp = client.send_raw({
        "jsonrpc": "2.0",
        "id": client._next_id(),
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "pytest", "version": "1.0.0"},
        },
    })
    assert "result" in init_resp, f"initialize failed: {init_resp}"
    # WP14: the dynamic server instructions (project/VCS/dir detection) are
    # observable here, so tests can assert no-follow does not probe through links.
    client.instructions = init_resp.get("result", {}).get("instructions", "")
    client.send_raw({"jsonrpc": "2.0", "method": "notifications/initialized"})
    return client


def _terminate(proc):
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def _find_binary():
    """Return path to daimonos binary, building if necessary."""
    repo_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    binary = os.path.join(repo_root, "target", "debug", "daimonos")
    return binary, repo_root


@pytest.fixture(scope="session")
def daimonos_binary():
    """Build the daimonos binary once per test session."""
    binary, repo_root = _find_binary()
    result = subprocess.run(
        ["cargo", "build"],
        cwd=repo_root,
        capture_output=True,
        text=True,
        timeout=120,
    )
    if result.returncode != 0:
        pytest.fail(f"cargo build failed:\n{result.stderr}")
    assert os.path.isfile(binary), f"binary not found at {binary}"
    return binary


@pytest.fixture
def daimonos(daimonos_binary, tmp_path):
    """
    Spawn a daimonos MCP subprocess, perform the handshake,
    and yield a DaimonosClient. Tears down on cleanup.
    """
    proc = subprocess.Popen(
        [daimonos_binary, "--mcp", "-w", str(tmp_path)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )

    client = DaimonosClient(proc, str(tmp_path))

    # MCP handshake: initialize
    init_resp = client.send_raw({
        "jsonrpc": "2.0",
        "id": client._next_id(),
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "pytest", "version": "1.0.0"},
        },
    })
    assert "result" in init_resp, f"initialize failed: {init_resp}"

    # MCP handshake: initialized notification
    client.send_raw({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
    })

    yield client

    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


@pytest.fixture
def daimonos_observe(daimonos_binary, tmp_path):
    """Like `daimonos`, but with KGL observed-provenance capture enabled
    (DAIMONOS_KGL_OBSERVE=1)."""
    proc = subprocess.Popen(
        [daimonos_binary, "--mcp", "-w", str(tmp_path)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env={**os.environ, "DAIMONOS_KGL_OBSERVE": "1"},
    )
    client = DaimonosClient(proc, str(tmp_path))
    init_resp = client.send_raw({
        "jsonrpc": "2.0",
        "id": client._next_id(),
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "pytest", "version": "1.0.0"},
        },
    })
    assert "result" in init_resp, f"initialize failed: {init_resp}"
    client.send_raw({"jsonrpc": "2.0", "method": "notifications/initialized"})

    yield client

    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


@pytest.fixture
def daimonos_factory(daimonos_binary):
    """Spawn one *or more* daimonos MCP subprocesses within a single test.

    Yields a ``spawn(workspace, env=None, args=None)`` callable returning a
    handshaken :class:`DaimonosClient`. Unlike the single-process ``daimonos``
    fixture, the caller controls the workspace and the spawn moment - required
    for tests that must write a ``daimonos.toml`` *before* startup (config is
    read once, at launch) or that need two processes sharing one workspace to
    exercise cross-process state. Every spawned process is torn down.

    ``env`` is merged *over* the inherited environment (add/override only): it
    cannot unset an inherited variable. A test that must hide an inherited var
    from the child should delete it from ``os.environ`` first (e.g. pytest's
    ``monkeypatch.delenv``, which is restored at teardown).
    """
    procs = []

    def spawn(workspace, env=None, args=None):
        cmd = [daimonos_binary, "--mcp", "-w", str(workspace)]
        if args:
            cmd.extend(args)
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env={**os.environ, **(env or {})} if env else None,
        )
        procs.append(proc)
        return _handshake(proc, workspace)

    yield spawn

    for proc in procs:
        _terminate(proc)
