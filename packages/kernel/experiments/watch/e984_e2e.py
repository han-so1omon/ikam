#!/usr/bin/env python3
"""E984 end to end: an `ikam watch` with its feed on (E964), an `ikam host`
with the MCP front door (`connector FILE`), and a client that does what
Claude's connector client does: reads the 401 and the metadata, registers,
signs in through the form with PKCE, trades the code, then lists and calls
tools over Streamable HTTP. The project declares an alerts tool in its own
tree (E987). The host is restarted in the middle: the client refreshes and
reads on from its cursor. Then strangers, guesses and a copied refresh
token are tried.

    python3 e984_e2e.py /path/to/ikam      (prints one JSON line)
"""
import base64
import hashlib
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

DOOR = "door.example-host"
BACK = "https://claude.ai/api/mcp/auth_callback"


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a, **k):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def call(port, method, path, body=None, headers=None, host=DOOR):
    h = {"Host": host}
    h.update(headers or {})
    data = body.encode() if isinstance(body, str) else body
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=data, method=method, headers=h)
    t = time.perf_counter()
    try:
        with OPENER.open(req, timeout=10) as r:
            return r.status, dict(r.headers), r.read().decode(), (time.perf_counter() - t) * 1000
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read().decode(), (time.perf_counter() - t) * 1000


def wait_port(port, secs=20):
    end = time.time() + secs
    while time.time() < end:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.2).close()
            return True
        except OSError:
            time.sleep(0.1)
    return False


def main(ikam):
    d = tempfile.mkdtemp(prefix="e984-")
    feed_port, host_port = free_port(), free_port()
    feed_token = secrets.token_hex(24)
    env = dict(os.environ, IKAM_FEED_TOKEN=feed_token)
    open(f"{d}/w.yaml", "w").write(f"""apiVersion: ikam/v1
kind: Build
metadata:
  name: node
spec:
  watch:
    every: 1
    feed:
      listen: "127.0.0.1:{feed_port}"
      token_env: IKAM_FEED_TOKEN
      rate: 600
    check:
      collect:
        kind: command
        run: [/bin/sh, "-c", 'test ! -e {d}/bad']
        fail_after: 1
    notify:
      phone:
        kind: file
        path: {d}/phone.jsonl
""")
    watch = subprocess.Popen([ikam, "--store", f"{d}/wstore", "watch", f"{d}/w.yaml"],
                             stdout=open(f"{d}/w.log", "ab"), stderr=subprocess.STDOUT, env=env,
                             start_new_session=True)
    pw = secrets.token_hex(12)
    line = subprocess.run([ikam, "passwd", "owner"], input=pw + "\n", capture_output=True,
                          text=True, check=True).stdout.strip().split("=", 1)[1]
    open(f"{d}/door.yaml", "w").write(f"""apiVersion: ikam/v1
kind: Build
spec:
  connector:
    public_url: https://{DOOR}/ikam/mcp
    hosts: [{DOOR}]
    state: door.state
    limits:
      rate: "600/m"
    project:
      alerts:
        tools: [list, read, alerts_recent, alerts_open]
""")
    open(f"{d}/host.conf", "w").write(f"""port {host_port}
project alerts {d}/alerts
host alerts alerts.example-host
user alerts owner {line}
project other {d}/other
host other other.example-host
user other owner {line}
connector {d}/door.yaml
""")

    def start_host():
        p = subprocess.Popen([ikam, "host", "--config", f"{d}/host.conf"],
                             stdout=open(f"{d}/h.log", "ab"), stderr=subprocess.STDOUT, env=env,
                             start_new_session=True)
        assert wait_port(host_port), "host did not start"
        return p

    host = start_host()
    out = {}
    # The project declares its tools in its own tree.
    tools = f"""apiVersion: ikam/v1
kind: Build
spec:
  tools:
    alerts_recent:
      kind: feed
      description: The node's alert notices.
      sources:
        node:
          url: http://127.0.0.1:{feed_port}/feed
          token_env: IKAM_FEED_TOKEN
    alerts_open:
      kind: feed
      answer: open
      sources:
        node:
          url: http://127.0.0.1:{feed_port}/feed
          token_env: IKAM_FEED_TOKEN
"""
    basic = "Basic " + base64.b64encode(f"owner:{pw}".encode()).decode()
    st, _, b, _ = call(host_port, "POST", "/api/tool/write",
                       json.dumps({"path": "tools.yaml", "content": tools}),
                       {"Authorization": basic, "X-Ikam": "1"}, host="alerts.example-host")
    assert st == 200, b
    st, _, b, _ = call(host_port, "POST", "/api/tool/commit", json.dumps({"message": "tools"}),
                       {"Authorization": basic, "X-Ikam": "1"}, host="alerts.example-host")
    assert st == 200, b

    # 1. What Claude's client sees first.
    st, h, _, _ = call(host_port, "POST", "/mcp", "{}")
    meta_url = re.search(r'resource_metadata="([^"]+)"', h.get("WWW-Authenticate", "")).group(1)
    out["challenge"] = st
    prm_path = urllib.parse.urlparse(meta_url).path.replace("/ikam", "", 1)
    st, _, b, _ = call(host_port, "GET", prm_path)
    prm = json.loads(b)
    issuer = prm["authorization_servers"][0]
    st, _, b, _ = call(host_port, "GET", "/mcp/.well-known/oauth-authorization-server")
    asm = json.loads(b)
    out["metadata"] = prm["resource"] == issuer == asm["issuer"] and asm["code_challenge_methods_supported"] == ["S256"]

    def local(u):
        return urllib.parse.urlparse(u).path.replace("/ikam", "", 1)

    # 2. Register, sign in, trade the code.
    st, _, b, _ = call(host_port, "POST", local(asm["registration_endpoint"]),
                       json.dumps({"client_name": "Claude", "redirect_uris": [BACK]}),
                       {"Content-Type": "application/json"})
    client = json.loads(b)["client_id"]
    verifier = secrets.token_urlsafe(48)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    q = urllib.parse.urlencode({"client_id": client, "redirect_uri": BACK, "response_type": "code",
                                "state": "s1", "code_challenge": challenge,
                                "code_challenge_method": "S256", "resource": prm["resource"],
                                "scope": "read offline_access"})
    st, _, page, _ = call(host_port, "GET", local(asm["authorization_endpoint"]) + "?" + q)
    out["sign_in_page"] = st == 200 and 'type="password"' in page
    form = {k: v[0] for k, v in urllib.parse.parse_qs(q).items()}

    def sign_in(user, password):
        f = dict(form, user=user, password=password)
        return call(host_port, "POST", local(asm["authorization_endpoint"]), urllib.parse.urlencode(f),
                    {"Content-Type": "application/x-www-form-urlencoded"})

    st, h, _, _ = sign_in("owner", pw)
    loc = h.get("Location", "")
    code = urllib.parse.parse_qs(urllib.parse.urlparse(loc).query)["code"][0]
    out["code_redirect"] = st == 302 and loc.startswith(BACK) and "state=s1" in loc

    def token(fields):
        f = dict(fields, client_id=client)
        st, _, b, ms = call(host_port, "POST", local(asm["token_endpoint"]), urllib.parse.urlencode(f),
                            {"Content-Type": "application/x-www-form-urlencoded"})
        return st, json.loads(b), ms

    st, t, token_ms = token({"grant_type": "authorization_code", "code": code, "redirect_uri": BACK,
                             "code_verifier": verifier, "resource": prm["resource"]})
    access, refresh = t["access_token"], t["refresh_token"]
    out["token_ms"] = round(token_ms, 2)

    def mcp(msg, tok):
        st, _, b, ms = call(host_port, "POST", "/mcp", json.dumps(msg),
                            {"Authorization": f"Bearer {tok}", "Content-Type": "application/json",
                             "Accept": "application/json, text/event-stream"})
        return st, (json.loads(b) if b.strip() and st == 200 else None), ms

    st, init, _ = mcp({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                       "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                                  "clientInfo": {"name": "e984", "version": "1"}}}, access)
    out["initialize"] = init["result"]["protocolVersion"]
    st, lst, _ = mcp({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, access)
    out["tools"] = [t["name"] for t in lst["result"]["tools"]]

    # 3. Flap the check; read notices with a cursor across a host restart.
    cursor, seen, lat, gaps = 0, [], [], 0

    def read():
        nonlocal cursor, access, refresh, gaps
        st, a, ms = mcp({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                         "params": {"name": "alerts_recent", "arguments": {"since": {"node": cursor}}}}, access)
        if st == 401:
            s2, t2, _ = token({"grant_type": "refresh_token", "refresh_token": refresh})
            assert s2 == 200, t2
            access, refresh = t2["access_token"], t2["refresh_token"]
            out["refreshed_after_restart"] = True
            return read()
        lat.append(ms)
        src = json.loads(a["result"]["content"][0]["text"])["sources"][0]
        if not src.get("ok"):
            return
        gaps += 1 if src["gap"] else 0
        for n in src["notices"]:
            seen.append(n["seq"])
        cursor = src["next_since"]

    for i in range(6):
        if i % 2 == 0:
            open(f"{d}/bad", "w").close()
        else:
            os.remove(f"{d}/bad")
        time.sleep(2.5)
        read()
        if i == 2:
            host.terminate()
            host.wait(10)
            host = start_host()
    time.sleep(1)
    read()
    out["notices_read"] = len(seen)
    out["in_order_once"] = seen == sorted(set(seen)) and len(seen) > 0
    out["gaps"] = gaps
    out["call_ms_median"] = round(sorted(lat)[len(lat) // 2], 2)
    st, a, _ = mcp({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                    "params": {"name": "alerts_open", "arguments": {}}}, access)
    out["open_answers"] = json.loads(a["result"]["content"][0]["text"])["sources"][0].get("ok")

    # 4. The other project, writes, strangers, guesses, a copied token.
    st, a, _ = mcp({"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                    "params": {"name": "read", "arguments": {"project": "other", "path": "x"}}}, access)
    out["other_project_refused"] = "error" in a
    st, a, _ = mcp({"jsonrpc": "2.0", "id": 6, "method": "tools/call",
                    "params": {"name": "write", "arguments": {"project": "alerts", "path": "x", "content": "y"}}}, access)
    out["write_refused"] = "error" in a
    st, _, _ = mcp({"jsonrpc": "2.0", "id": 7, "method": "tools/list"}, "ikc_" + "0" * 16 + "_" + "0" * 64)
    out["stranger_401"] = st == 401
    tries = [sign_in("owner", "wrong")[0] for _ in range(6)]
    out["guesses"] = tries
    old = refresh
    s2, t2, _ = token({"grant_type": "refresh_token", "refresh_token": old})
    s3, t3, _ = token({"grant_type": "refresh_token", "refresh_token": old})
    s4, _, _ = mcp({"jsonrpc": "2.0", "id": 8, "method": "tools/list"}, t2["access_token"])
    out["copied_refresh_ends_grant"] = s2 == 200 and s3 == 400 and s4 == 401
    log = open(f"{d}/h.log").read()
    out["secrets_in_log"] = any(x in log for x in [pw, feed_token, verifier, code.split("_")[-1]])
    for p in (host, watch):
        p.terminate()
    print(json.dumps(out))


if __name__ == "__main__":
    main(sys.argv[1])
