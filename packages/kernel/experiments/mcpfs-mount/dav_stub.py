#!/usr/bin/env python3
# A minimal WebDAV responder (one folder, one file) to see whether davfs2
# can list any directory on this machine. Diagnosis only.
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

FILES = {"/a.txt": b"hi\n"}


def resp(href, coll, size=0):
    rt = "<D:resourcetype><D:collection/></D:resourcetype>" if coll else "<D:resourcetype/>"
    extra = "" if coll else f"<D:getcontentlength>{size}</D:getcontentlength>"
    return (f"<D:response><D:href>{href}</D:href><D:propstat><D:prop>{rt}{extra}"
            "<D:getlastmodified>Sun, 06 Dec 2026 05:54:35 GMT</D:getlastmodified>"
            "</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>")


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def send(self, code, body=b"", ctype="text/xml; charset=utf-8", extra=()):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)

    def do_OPTIONS(self):
        self.send(200, extra=[("DAV", "1,2"), ("Allow", "OPTIONS, GET, HEAD, PROPFIND")])

    def do_PROPFIND(self):
        n = int(self.headers.get("Content-Length") or 0)
        self.rfile.read(n)
        p = self.path.rstrip("/") or "/"
        if p == "/":
            items = [resp("/", True)]
            if self.headers.get("Depth", "1") != "0":
                items += [resp(k, False, len(v)) for k, v in FILES.items()]
        elif p in FILES:
            items = [resp(p, False, len(FILES[p]))]
        else:
            return self.send(404)
        body = ('<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:">'
                + "".join(items) + "</D:multistatus>").encode()
        self.send(207, body)

    def do_GET(self):
        if self.path in FILES:
            return self.send(200, FILES[self.path], "text/plain")
        self.send(404)

    do_HEAD = do_GET

    def log_message(self, *a):
        pass


HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
