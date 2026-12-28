"""Fresh-session handoffs (ADR-009 amendment), end to end.

One agent leaves a handoff with the `handoff` MCP tool; another process on the
same workspace claims it, or `daimonos agent --handoff` starts a fresh session
whose first prompt is the handoff body. Every process here shares the test
HOME, and so the workspace's coordination DB.
"""

import json
import subprocess


def _payload(result):
    assert not result.get("isError"), result
    return json.loads(result["content"][0]["text"])


def _create(client, title="Finish the parser", body="Do X, then Y."):
    return _payload(
        client.call_tool(
            "handoff",
            {"action": "create", "sender": "BlueLake", "title": title, "body": body},
        )
    )


def _agent(binary, workspace, *args):
    return subprocess.run(
        [binary, "--workspace", str(workspace), "agent", *args],
        capture_output=True,
        text=True,
        timeout=30,
    )


def test_handoff_tool_is_listed_with_its_actions(daimonos):
    tools = {tool["name"]: tool for tool in daimonos.list_tools()}
    assert "handoff" in tools
    schema = tools["handoff"]["inputSchema"]
    assert schema["properties"]["action"]["enum"] == ["create", "list", "claim"]


def test_second_process_claims_a_handoff_exactly_once(daimonos_factory, tmp_path):
    writer = daimonos_factory(tmp_path)
    reader = daimonos_factory(tmp_path)

    created = _create(writer)
    handoff_id = created["handoff_id"]
    assert f"agent --handoff {handoff_id}" in created["start_command"]

    listed = _payload(reader.call_tool("handoff", {"action": "list", "pending_only": True}))
    assert [h["id"] for h in listed["handoffs"]] == [handoff_id]
    assert "body" not in listed["handoffs"][0]

    claimed = _payload(
        reader.call_tool(
            "handoff", {"action": "claim", "latest": True, "claimant": "GreenCastle"}
        )
    )
    assert claimed["handoff"]["body"] == "Do X, then Y."
    assert claimed["handoff"]["claimed_by"] == "GreenCastle"

    again = writer.call_tool(
        "handoff", {"action": "claim", "id": handoff_id, "claimant": "Other"}
    )
    assert again.get("isError"), again
    assert "GreenCastle" in again["content"][0]["text"]


def test_agent_dry_run_previews_the_handoff_without_claiming(
    daimonos_binary, daimonos_factory, tmp_path
):
    client = daimonos_factory(tmp_path)
    handoff_id = _create(client, body="Refactor the lexer; tests are in tests/lexer.")[
        "handoff_id"
    ]

    run = _agent(daimonos_binary, tmp_path, "--handoff", "latest", "--dry-run")
    assert run.returncode == 0, run.stderr
    assert "Refactor the lexer; tests are in tests/lexer." in run.stdout
    assert '"BlueLake"' in run.stdout
    assert f"handoff #{handoff_id}" in run.stderr

    pending = _payload(client.call_tool("handoff", {"action": "list", "pending_only": True}))
    assert [h["id"] for h in pending["handoffs"]] == [handoff_id], "dry-run must not claim"


def test_agent_handoff_errors_are_clear(daimonos_binary, tmp_path):
    missing = _agent(daimonos_binary, tmp_path, "--handoff", "latest", "--dry-run")
    assert missing.returncode != 0
    assert "no unclaimed handoff" in missing.stderr

    bad = _agent(daimonos_binary, tmp_path, "--handoff", "soon", "--dry-run")
    assert bad.returncode != 0
    assert "--handoff" in bad.stderr

    both = _agent(daimonos_binary, tmp_path, "do this", "--handoff", "7")
    assert both.returncode == 2
    assert "cannot be used with" in both.stderr
