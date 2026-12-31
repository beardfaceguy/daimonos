"""Signed thinking of Claude models in a changed conversation (vikunja #2079).

The server applies the prefix check that Anthropic documents for Sonnet 5.6: a
signed thinking block is valid only after the same system prompt, tools, earlier
messages and earlier thinking that it was produced after. Otherwise it answers
400, and the run fails.

A test can also make the server refuse a signature that it accepted before, as a
gateway did in vikunja #2082.
"""

import hashlib
import json
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

CALLS = 9


def _digest(*parts):
    return hashlib.sha256(json.dumps(parts, sort_keys=True).encode()).hexdigest()


def _check(body):
    """Return the state after the last message and the blocks that fail."""
    state = _digest(body.get("system"), body.get("tools"))
    failed, sent = [], 0
    for m, message in enumerate(body["messages"]):
        state = _digest(state, message["role"])
        for b, block in enumerate(message["content"]):
            if block["type"] in ("thinking", "redacted_thinking"):
                sent += 1
                signature = block.get("signature") or block.get("data")
                if signature != _digest("signed", state):
                    failed.append(f"messages.{m}.content.{b}")
                state = _digest(state, signature)
            else:
                block = {k: v for k, v in block.items() if k != "cache_control"}
                state = _digest(state, block)
    return state, failed, sent


class _Claude(BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["content-length"])))
        state, failed, sent = _check(body)
        requests = self.server.requests
        requests.append({"failed": failed, "thinking": sent, "settings": (
            body.get("thinking"), body.get("output_config"))})
        if failed:
            self._refuse(f"{failed[0]}: is bound to a different conversation")
            return
        position = self._refused_signature(body, len(requests))
        if position:
            requests[-1]["refused"] = position
            self._refuse(f"{position}: Invalid `signature` in `thinking` block")
            return
        n = sum("refused" not in request for request in requests)
        signature = _digest("signed", _digest(state, "assistant"))
        # One block is redacted, which must be sent back like the others.
        if n == 3:
            blocks = [({"type": "redacted_thinking", "data": signature}, None)]
        else:
            blocks = [({"type": "thinking", "thinking": "", "signature": ""},
                       {"type": "signature_delta", "signature": signature})]
        call = self.server.calls[n - 1] if n <= len(self.server.calls) else None
        if call:
            name, arguments = call
            blocks.append(({"type": "tool_use", "id": f"t{n}", "name": name, "input": {}},
                           {"type": "input_json_delta", "partial_json": json.dumps(arguments)}))
        else:
            blocks.append(({"type": "text", "text": ""}, {"type": "text_delta", "text": "done"}))
        events = [{"type": "message_start", "message": {"usage": {"input_tokens": 5}}}]
        for index, (start, delta) in enumerate(blocks):
            events.append({"type": "content_block_start", "index": index, "content_block": start})
            if delta:
                events.append({"type": "content_block_delta", "index": index, "delta": delta})
            events.append({"type": "content_block_stop", "index": index})
        events.append({"type": "message_delta", "usage": {"output_tokens": 1},
                       "delta": {"stop_reason": "tool_use" if call else "end_turn"}})
        self._send(200, "text/event-stream",
                   "".join(f"data: {json.dumps(event)}\n\n" for event in events))

    def _refused_signature(self, body, request):
        """Position of the first block whose signature the server refuses."""
        thinking = [(f"messages.{m}.content.{b}", block["signature"])
                    for m, message in enumerate(body["messages"])
                    for b, block in enumerate(message["content"])
                    if block["type"] == "thinking"]
        if request in self.server.refuse:
            self.server.refused.add(thinking[self.server.refuse[request]][1])
        return next((position for position, signature in thinking
                     if signature in self.server.refused), None)

    def _refuse(self, message):
        self._send(400, "application/json", json.dumps({"type": "error", "error": {
            "type": "invalid_request_error", "message": message}}))

    def _send(self, status, content_type, text):
        self.send_response(status)
        self.send_header("request-id", f"req_{len(self.server.requests)}")
        self.send_header("content-type", content_type)
        self.end_headers()
        self.wfile.write(text.encode())


@pytest.fixture
def claude(daimonos_binary, tmp_path):
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Claude)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    server.requests, server.calls = [], []
    # Number of a request -> which of its thinking blocks to refuse from then on.
    server.refuse, server.refused = {}, set()
    workspace = tmp_path / "ws"
    workspace.mkdir()
    for n in range(CALLS + 1):
        (workspace / f"f{n}").write_text(f"line {n} " * 1500)

    def run(*args, tool_output="", exit_code=0, level=None):
        config = tmp_path / "daimonos.toml"
        config.write_text(f"[analytics]\nenabled = false\n[tool_output]\n{tool_output}\n")
        env_file = tmp_path / "agent.env"
        env_file.write_text("\n".join([
            "DAIMONOS_AGENT_PROVIDER=anthropic", "DAIMONOS_AGENT_MODEL=claude-sonnet-5.6",
            "DAIMONOS_AGENT_API_KEY=test", "DAIMONOS_AGENT_APPROVAL_MODE=auto",
            f"DAIMONOS_AGENT_BASE_URL=http://127.0.0.1:{server.server_port}",
            "DAIMONOS_AGENT_COMPACTION=off",
            *([f"DAIMONOS_AGENT_THINKING={level}"] if level else []),
        ]) + "\n")
        env_file.chmod(0o600)
        result = subprocess.run(
            [daimonos_binary, "-w", workspace, "--config", config, "agent", "--output", "json",
             *args, "go"],
            env={"HOME": str(tmp_path), "PATH": "/usr/bin:/bin",
                 "DAIMONOS_AGENT_ENV": str(env_file)},
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60,
        )
        assert result.returncode == exit_code, result.stdout + result.stderr
        return json.loads(result.stdout)

    yield server, run
    server.shutdown()
    server.server_close()


def _reads(count):
    return [("read_file", {"path": f"f{n}"}) for n in range(1, count + 1)]


@pytest.mark.parametrize("level, thinking, effort", [
    (None, {"type": "adaptive"}, "medium"),
    ("high", {"type": "adaptive"}, "high"),
    ("off", None, "low"),
])
def test_thinking_level_is_sent_as_effort(claude, level, thinking, effort):
    """vikunja #2187. This model cannot turn thinking off."""
    server, run = claude
    server.calls = _reads(1)
    run(level=level)
    assert [r["settings"] for r in server.requests] == [(thinking, {"effort": effort})] * 2


def test_unchanged_conversation_keeps_all_signed_thinking(claude):
    server, run = claude
    server.calls = _reads(4)
    run("--session-id", "s1")
    run("--resume", "s1")
    assert [r["thinking"] for r in server.requests] == [0, 1, 2, 3, 4, 5]


def test_shortened_argument_drops_the_thinking_after_it(claude):
    server, run = claude
    server.calls = [("read_file", {"path": "f0"}),
                    ("write_file", {"path": "new", "content": "x = 1\n" * 600}),
                    *_reads(CALLS - 2)]
    assert run()["stop_reason"] == "end_turn"
    assert not any(r["failed"] for r in server.requests)
    # The thinking before the write and all new thinking are still sent.
    assert [r["thinking"] for r in server.requests] == [0, 1, 2, 3, 4, 5, 6, 2, 3, 4]


def test_dropped_result_drops_the_thinking_after_it(claude):
    server, run = claude
    server.calls = _reads(CALLS)
    run(tool_output="intra_turn_result_budget_tokens = 5000")
    assert not any(r["failed"] for r in server.requests)
    assert len(server.requests) == CALLS + 1


def test_refused_signature_costs_only_that_thinking_and_the_thinking_after_it(claude, tmp_path):
    server, run = claude
    server.calls = _reads(5)
    server.refuse = {5: 1}
    result = run("--session-id", "s1")
    assert result["stop_reason"] == "end_turn"
    # Request 5 is refused. Its second attempt keeps the first block only.
    assert [r["thinking"] for r in server.requests] == [0, 1, 2, 3, 4, 1, 2]
    # The refused request did no work, so the totals are still known.
    assert result["usage"]["output_tokens"] == 6

    # The saved session does not send the refused block again.
    run("--resume", "s1")
    assert [r["thinking"] for r in server.requests[7:]] == [3]
    assert sum("refused" in r for r in server.requests) == 1

    logs = "".join(path.read_text() for path in (tmp_path / ".local/state/daimonos/logs").iterdir())
    warning = [line for line in logs.splitlines() if "provider_rejected_thinking" in line]
    assert len(warning) == 1 and json.loads(warning[0])["level"] == "WARN"
    assert "messages.3.content.0" in warning[0] and "req_5" in warning[0]


def test_a_second_refusal_in_a_row_ends_the_run(claude):
    server, run = claude
    server.calls = _reads(5)
    server.refuse = {5: 1, 6: 0}
    result = run(exit_code=1)
    assert result["stop_reason"] == "error"
    assert "Invalid `signature` in `thinking` block" in result["error_message"]
    assert "req_6" in result["error_message"]
    assert len(server.requests) == 6


def test_a_later_refusal_is_handled_again(claude):
    server, run = claude
    server.calls = _reads(5)
    server.refuse = {3: 1, 5: 0}
    assert run()["stop_reason"] == "end_turn"
    assert [r["thinking"] for r in server.requests] == [0, 1, 2, 1, 2, 0, 1, 2]
