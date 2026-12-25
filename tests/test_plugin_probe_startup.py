"""Which tools the startup probes offer, and that they run at the same time.

Daimonos runs `<tool> --version` for each built-in plugin before it answers the
first request. One after another, these took about 190 of the 210 ms that a
start needed (vikunja #1836).
"""

from __future__ import annotations

import re
import shutil
import subprocess

# Startup puts these folders first when PATH lacks them, before the stubs.
SYSTEM_TOOL_DIRS = ["/usr/local/bin", "/opt/homebrew/bin"]


def registered_tools(binary, tmp_path, stubs):
    """Start daimonos with these programs first on PATH. Return what it offers, in order."""
    bin_dir, home, workspace = (tmp_path / name for name in ("bin", "home", "ws"))
    for folder in (bin_dir, home, workspace):
        folder.mkdir()
    for name, body in stubs.items():
        (bin_dir / name).write_text(f"#!/bin/sh\n{body}\n")
        (bin_dir / name).chmod(0o755)
    path = ":".join([str(bin_dir), *SYSTEM_TOOL_DIRS])
    missing = [name for name in ("docker", "shellcheck", "curl") if shutil.which(name, path=path) is None]
    result = subprocess.run([binary, "--workspace", str(workspace), "--verbose", "mcp"], stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=30, env={"HOME": str(home), "PATH": path})
    return re.findall(r"^auto-registered (\S+) tool plugin$", result.stderr, re.MULTILINE), missing


def test_only_tools_that_run_are_offered(daimonos_binary, tmp_path):
    offered, missing = registered_tools(daimonos_binary, tmp_path, {
        "npm": "exit 0",
        "gh": "exit 0",
        # On PATH but not usable, like a version manager's stub.
        "pytest": "exit 1",
    })
    assert {"npm", "gh"} <= set(offered)
    assert "pytest" not in offered
    assert missing and not set(missing) & set(offered)
    # The order does not depend on which probe ends first.
    assert offered.index("gh") < offered.index("npm")


def test_probes_run_at_the_same_time(daimonos_binary, tmp_path):
    # Each stub succeeds only if the other one is running too.
    def meet(own, other):
        return f"""cd '{tmp_path}'
: > {own}.started
tries=0
while [ ! -e {other}.started ]; do
  tries=$((tries + 1))
  [ $tries -lt 300 ] || exit 1
  /bin/sleep 0.01
done"""

    offered, _ = registered_tools(daimonos_binary, tmp_path, {"gh": meet("gh", "npm"), "npm": meet("npm", "gh")})
    assert {"gh", "npm"} <= set(offered)
