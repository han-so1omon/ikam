"""A tiny stdio client for `ikam mcp` (line-delimited JSON-RPC 2.0)."""
import json, subprocess, time


class Mcp:
    def __init__(self, ikam, store, flags=()):
        self.p = subprocess.Popen([ikam, "--store", store, "mcp", *flags],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True, bufsize=1)
        self.n = 0
        self.req("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                "clientInfo": {"name": "layout-bench", "version": "0"}})
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")

    def req(self, method, params):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        line = self.p.stdout.readline()
        if not line:
            raise RuntimeError("server closed: " + self.p.stderr.read())
        r = json.loads(line)
        if "error" in r:
            raise RuntimeError(r["error"])
        return r["result"]

    def call(self, name, **args):
        r = self.req("tools/call", {"name": name, "arguments": args})
        text = r["content"][0]["text"]
        if r.get("isError"):
            raise RuntimeError(f"{name}: {text}")
        return text

    def close(self):
        self.p.stdin.close()
        out = self.p.stderr.read()
        self.p.wait()
        return out
