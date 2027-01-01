"""A request that the API key's monthly budget refuses (vikunja #2295).

CheaperInference answers it with status 429, like a rate limit. A rate limit is
temporary, so that request is sent again. A spent budget is not.
"""

import json
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

BUDGET = "This request would exceed the API key's monthly budget"


@pytest.mark.parametrize("provider", ["anthropic", "openai", "openrouter"])
@pytest.mark.parametrize("message, requests", [(BUDGET, 1), ("Too many requests", 3)])
def test_only_a_rate_limit_is_sent_again(daimonos_binary, tmp_path, provider, message, requests):
    received = []

    class Refuse(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            self.send_error(404)

        def do_POST(self):
            received.append(self.rfile.read(int(self.headers["content-length"])))
            body = json.dumps({"type": "error", "error": {
                "type": "rate_limit_error", "message": message}}).encode()
            self.send_response(429)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Refuse)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    env_file = tmp_path / "agent.env"
    env_file.write_text("\n".join([
        f"DAIMONOS_AGENT_PROVIDER={provider}", "DAIMONOS_AGENT_MODEL=test-model",
        "DAIMONOS_AGENT_API_KEY=test", "DAIMONOS_AGENT_APPROVAL_MODE=auto",
        f"DAIMONOS_AGENT_BASE_URL=http://127.0.0.1:{server.server_port}",
        "DAIMONOS_AGENT_COMPACTION=off",
    ]) + "\n")
    env_file.chmod(0o600)
    workspace = tmp_path / "ws"
    workspace.mkdir()
    # Turn resumes wait for seconds, and only the rate limit gets them.
    resumes = {} if message == BUDGET else {"DAIMONOS_AGENT_ERROR_RESUME": "0"}
    try:
        result = subprocess.run(
            [daimonos_binary, "-w", workspace, "agent", "--output", "json", "go"],
            env={"HOME": str(tmp_path), "PATH": "/usr/bin:/bin",
                 "DAIMONOS_AGENT_ENV": str(env_file), **resumes},
            stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60,
        )
    finally:
        server.shutdown()
        server.server_close()

    assert result.returncode == 1, result.stdout + result.stderr
    assert message in json.loads(result.stdout)["error_message"]
    assert len(received) == requests
