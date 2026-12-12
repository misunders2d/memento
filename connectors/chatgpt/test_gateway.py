"""Private local transport test. No real service, account, tunnel or memory data."""

import json
import socket
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

import httpx
import jwt
import pytest
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

from gateway import MAX_BYTES, READ, project

ISSUER = "https://auth.example.test/"
RESOURCE = "https://chat.example.test/mcp"
FACT = dict(id="123456789abc", tier="durable", category="memory", type="decision",
            scope=["professional"], confirmed=True, state="active", text="Apricot RZ-8152",
            source_occurred_at="2026-10-20T08:00:00+00:00", text_truncated=False,
            evidence=[{"quote_excerpt": "PRIVATE"}], related=[{"text": "PRIVATE"}],
            full_text="PRIVATE", last_change={"actor": "PRIVATE"}, loop={"details": "PRIVATE"})


@pytest.mark.parametrize("change", [
    {"tier": "raw"}, {"tier": "reference"}, {"tier": "candidate"}, {"confirmed": False},
    {"state": "retired"}, {"type": "person"}, {"type": "credential"}, {"type": "media"},
    {"category": "entity_context"}, {"category": "behavioral_suggestion"},
    {"scope": ["unknown"]}, {"scope": []}, {"scope": None},
])
def test_visibility(change):
    assert project({"memories": [FACT | change]}) == {
        "status": "no_visible_match", "memories": []}


def test_minimal_projection():
    row = FACT | {"type": "knowledge", "text_truncated": True, "scope": ["personal"]}
    value = project({"memories": [row] * 6, "recall_status": "index_behind"})
    assert value == {"status": "incomplete", "memories": [
        dict(id=FACT["id"], text=FACT["text"], truncated=True,
             source_date="2026-10-20", kind="knowledge")] * 4}


def test_terminal_summary_excludes_graph_and_preserves_truncation():
    summary = "a" * 240
    row = FACT | {"text": f"Source 2026-10-20: {summary} (Connected: PRIVATE [person; edge abcd])",
                  "text_truncated": True}
    result = project({"memories": [row], "recall_status": "index_behind"})
    assert result["status"] == "incomplete"
    assert result["memories"] == [dict(id=FACT["id"], text=summary, kind="decision",
                                       truncated=True, source_date="2026-10-20")]


def test_bad_rows_do_not_hide_valid_facts():
    missing_flag = FACT.copy()
    del missing_flag["text_truncated"]
    bad = [missing_flag, FACT | {"id": "invalid"}, FACT | {"source_occurred_at": None},
           FACT | {"source_occurred_at": "2026-10-20"}, FACT | {"text": "\ud800"}]
    assert project({"memories": [*bad, FACT]}) == (
        project({"memories": [FACT]}) | {"status": "incomplete"})
    with pytest.raises(ValueError, match="Incomplete search"):
        project({"memories": bad})


class Source(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.server.calls.append(self.path)
        code, body = self.server.response
        self.send_response(code)
        self.send_header("Location", "/episodes")
        self.end_headers()
        self.wfile.write(body if isinstance(body, bytes) else json.dumps(body).encode())


@pytest.fixture(scope="module")
def key():
    return rsa.generate_private_key(public_exponent=65537, key_size=2048)


def signed(key, typ="at+jwt", **overrides):
    now = int(time.time())
    claims = dict(sub="owner", iss=ISSUER, client_id="chat", scope=READ,
                  aud=RESOURCE, exp=now+300, iat=now)
    return jwt.encode(claims | overrides, key, algorithm="RS256", headers={"typ": typ})


@pytest.fixture
def pair(tmp_path, key):
    public = tmp_path / "test.pem"
    public.write_bytes(key.public_key().public_bytes(Encoding.PEM, PublicFormat.SubjectPublicKeyInfo))
    with ThreadingHTTPServer(("127.0.0.1", 0), Source) as upstream, socket.socket() as sock:
        upstream.calls = []
        upstream.response = (200, {"memories": [FACT]})
        threading.Thread(target=upstream.serve_forever, daemon=True).start()
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
        sock.close()
        process = subprocess.Popen([
            sys.executable, "-I", str(Path(__file__).with_name("gateway.py")),
            "--public-key", str(public), "--owner", "owner", "--client", "chat",
            "--issuer", ISSUER, "--resource", RESOURCE, "--port", str(port),
            "--memento-port", str(upstream.server_port),
        ], cwd=tmp_path, stderr=subprocess.PIPE, text=True)
        try:
            with httpx.Client(base_url=f"http://127.0.0.1:{port}", trust_env=False,
                              headers={"Accept": "application/json, text/event-stream"}) as client:
                for _ in range(100):
                    if process.poll() is not None:
                        pytest.fail(process.stderr.read())
                    try:
                        response = client.get("/.well-known/oauth-protected-resource/mcp")
                    except httpx.ConnectError:
                        time.sleep(.1)
                        continue
                    assert response.status_code == 200
                    assert response.json()["resource"] == RESOURCE
                    assert response.json()["authorization_servers"] == [ISSUER]
                    break
                else:
                    pytest.fail("gateway did not start")
                yield client, upstream
        finally:
            process.terminate()
            log = process.communicate(timeout=10)[1]
            upstream.shutdown()
            assert all(word not in log for word in ["PRIVATE", "Apricot", "Dovewick", "eyJ"])


def rpc(client, method, params):
    return client.post("/mcp", json={"jsonrpc": "2.0", "id": 1, "method": method, "params": params})


def call(client, query="Dovewick", name="recall", **extra):
    response = rpc(client, "tools/call", {"name": name, "arguments": {"query": query, **extra}})
    assert response.status_code == 200
    body = response.json()
    assert "PRIVATE" not in response.text
    return body.get("result", body)


def test_oauth(pair, key):
    client, upstream = pair
    unauth = rpc(client, "tools/list", {})
    assert unauth.status_code == 401 and "resource_metadata" in unauth.headers["www-authenticate"]
    for invalid in [dict(typ="JWT"), dict(sub="other"), dict(iss="https://wrong.example/"), dict(client_id="other"),
                    dict(aud="https://other.example/mcp"), dict(scope="write"), dict(exp=1),
                    dict(exp=None), dict(exp=int(time.time()) + 7200), dict(iat=int(time.time())+60)]:
        client.headers["Authorization"] = "Bearer " + signed(key, **invalid)
        assert rpc(client, "tools/call", {"name": "recall", "arguments": {"query": "test"}}).status_code == 401
    client.headers["Authorization"] = "Bearer " + signed(rsa.generate_private_key(public_exponent=65537, key_size=2048))
    assert rpc(client, "tools/list", {}).status_code == 401
    client.headers["Authorization"] = "Bearer " + signed(key)
    assert client.get("/episodes").status_code == 404
    assert client.post("/work").status_code == 404
    request = {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}
    assert client.post("/mcp", json=request).status_code == 200
    assert client.post("/mcp", headers={"Host": "public.example.test"}, json=request).status_code == 421
    assert client.post("/mcp", headers={"Origin": "https://public.example.test"}, json=request).status_code == 403
    assert upstream.calls == []


def test_mcp(pair, key):
    client, upstream = pair
    client.headers["Authorization"] = "Bearer " + signed(key)
    init = rpc(client, "initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                                      "clientInfo": {"name": "test", "version": "1"}}).json()["result"]
    assert init["protocolVersion"] == "2025-11-25" and "drafting" in init["instructions"]
    tool, = rpc(client, "tools/list", {}).json()["result"]["tools"]
    assert tool["name"] == "recall" and tool["annotations"]["readOnlyHint"]
    assert list(tool["inputSchema"]["properties"]) == ["query"]
    for name in ["work", "link", "remember", "history", "loop", "reconcile", "supersede"]:
        assert call(client, name=name).get("isError")
    for query in ["", "  ", "x"*321, "test\x00", 4]:
        assert call(client, query).get("isError")
    for arg in ["scope", "source", "since", "effort", "limit", "url", "automatic", "context", "memory_since"]:
        assert call(client, **{arg:"personal"}).get("isError")
    assert upstream.calls == []
    query = "Dovewick&scope=personal#?since=now"
    upstream.response = 200, {"memories": [
        FACT, FACT | {"scope": ["personal"], "id": "123456789abd"},
        FACT | {"scope": ["personal", "professional"], "id": "123456789abe"},
    ]}
    result = call(client, query)["structuredContent"]
    assert [m["id"] for m in result["memories"]] == ["123456789abc", "123456789abd", "123456789abe"]
    assert result["status"] == "matches" and result["memories"][0]["text"] == FACT["text"]
    path, = upstream.calls
    assert urlsplit(path).path == "/recall"
    assert parse_qs(urlsplit(path).query) == {
        "q": [query], "effort": ["cheap"],
        "limit": ["6"], "automatic": ["true"]}


def test_failure_and_recovery(pair, key):
    client, upstream = pair
    client.headers["Authorization"] = "Bearer " + signed(key)
    for code, payload in [(503, b"PRIVATE"), (302, b""), (200, b"not-json"), (200, {}),
                          (200, {"memories": [], "recall_status": "incomplete"}),
                          (200, b" " * (MAX_BYTES+1)), (200, {"memories": [None]})]:
        upstream.response = code, payload
        response = call(client)
        assert response["isError"] and "unavailable" in response["content"][0]["text"].lower()
    upstream.response = 200, {"memories": []}
    assert call(client)["structuredContent"]["status"] == "no_visible_match"
    upstream.response = 200, {"memories": [FACT]}
    assert call(client)["structuredContent"]["status"] == "matches"
    assert call(client)["structuredContent"]["status"] == "matches"
    assert call(client)["isError"]
    assert len(upstream.calls) == 10
