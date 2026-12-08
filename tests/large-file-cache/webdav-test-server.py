"""Minimal local WebDAV server for cache and timestamp integration tests.

Usage: python webdav-test-server.py <port> <root-dir> [log-file] [no-proppatch]
Supports OPTIONS / PROPFIND / PROPPATCH / GET (with Range) / PUT / MKCOL /
DELETE / MOVE / COPY.

This copy is kept under tests/ so the cache test suite is self-contained. The
original under scripts/ remains the timestamp-test fixture.
"""
import email.utils
import http.server
import os
import pathlib
import sys
import time
import urllib.parse
import xml.etree.ElementTree as ET

DAV_NS = "DAV:"
ET.register_namespace("d", DAV_NS)

PORT = int(sys.argv[1])
ROOT = pathlib.Path(sys.argv[2]).resolve()
ROOT.mkdir(parents=True, exist_ok=True)
LOG = pathlib.Path(sys.argv[3]) if len(sys.argv) > 3 else None
# Simulate servers (e.g. Synology DSM) that answer PROPPATCH successfully but
# do not actually apply a writable getlastmodified.
NO_PROPPATCH = len(sys.argv) > 4 and sys.argv[4] == "no-proppatch"


def log(msg):
    line = f"{time.strftime('%H:%M:%S')} {msg}\n"
    if LOG:
        with LOG.open("a", encoding="utf-8") as f:
            f.write(line)
    sys.stderr.write(line)
    sys.stderr.flush()


def q(tag):
    return f"{{{DAV_NS}}}{tag}"


def href_for(rel):
    parts = [urllib.parse.quote(p) for p in rel.strip("/").split("/") if p]
    return "/" + "/".join(parts) + ("/" if rel.endswith("/") else "")


def target(rel):
    rel = urllib.parse.unquote(rel).strip("/")
    p = ROOT
    if rel:
        p = ROOT.joinpath(*rel.split("/"))
    return p


def parse_range(header, total):
    """Return (start, end) for a single 'bytes=a-b' range, or (None, None).

    The client only ever sends one explicit range. Open-ended and suffix
    forms are handled for completeness; multiple ranges are treated as
    unsatisfiable so the client never receives a multipart body it cannot
    parse.
    """
    if not header or not header.startswith("bytes=") or "," in header:
        return None, None
    spec = header[6:].strip()
    if "-" not in spec:
        return None, None
    first, _, last = spec.partition("-")
    try:
        if first == "":
            length = int(last)
            if length <= 0:
                return None, None
            start = max(0, total - length)
            end = total - 1
        else:
            start = int(first)
            end = int(last) if last else total - 1
    except ValueError:
        return None, None
    if total == 0 or start < 0 or start >= total or end < start:
        return None, None
    return start, min(end, total - 1)


def prop_stat(path):
    st = path.stat()
    is_dir = path.is_dir()
    props = ET.Element(q("prop"))
    ET.SubElement(props, q("displayname")).text = path.name or "/"
    rt = ET.SubElement(props, q("resourcetype"))
    if is_dir:
        ET.SubElement(rt, q("collection"))
    ET.SubElement(props, q("getcontentlength")).text = "0" if is_dir else str(st.st_size)
    ET.SubElement(props, q("getlastmodified")).text = email.utils.formatdate(st.st_mtime, usegmt=True)
    ET.SubElement(props, q("getcontenttype")).text = "application/octet-stream"
    ET.SubElement(props, q("getetag")).text = f'"{int(st.st_mtime_ns)}-{st.st_size}"'
    ps = ET.Element(q("propstat"))
    ps.append(props)
    ET.SubElement(ps, q("status")).text = "HTTP/1.1 200 OK"
    return ps


def multistatus(responses):
    root = ET.Element(q("multistatus"))
    for rel, path in responses:
        r = ET.SubElement(root, q("response"))
        ET.SubElement(r, q("href")).text = href_for(rel)
        r.append(prop_stat(path))
    return ET.tostring(root, encoding="utf-8", xml_declaration=True)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        log("HTTP " + (fmt % args))

    def handle_expect_100(self):
        log("EXPECT 100-continue")
        return super().handle_expect_100()

    def send_error(self, code, message=None, explain=None):
        log(f"send_error {code} {message!r} headers={dict(self.headers)}")
        return super().send_error(code, message, explain)

    def _body(self):
        n = int(self.headers.get("Content-Length", "0") or 0)
        return self.rfile.read(n) if n else b""

    def _send(self, code, body=b"", headers=None, content_length=None):
        self.send_response(code)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        length = len(body) if content_length is None else content_length
        self.send_header("Content-Length", str(length))
        self.end_headers()
        if body:
            self.wfile.write(body)

    def do_OPTIONS(self):
        log("OPTIONS")
        self._send(200, headers={
            "DAV": "1,2",
            "Allow": "OPTIONS,PROPFIND,PROPPATCH,GET,HEAD,PUT,DELETE,MKCOL,MOVE,COPY",
        })

    def do_PROPFIND(self):
        self._body()  # consume the request XML so keep-alive stays in sync
        rel = urllib.parse.urlsplit(self.path).path
        depth = self.headers.get("Depth", "1")
        p = target(rel)
        log(f"PROPFIND {rel} depth={depth}")
        if not p.exists():
            self._send(404)
            return
        entries = [(rel, p)]
        if p.is_dir() and depth != "0":
            for child in sorted(p.iterdir()):
                child_rel = (rel.rstrip("/") + "/" + child.name).lstrip("/")
                entries.append((child_rel, child))
        self._send(207, multistatus(entries), {"Content-Type": "application/xml; charset=utf-8"})

    def do_PROPPATCH(self):
        rel = urllib.parse.urlsplit(self.path).path
        p = target(rel)
        body = self._body().decode("utf-8", "replace")
        log(f"PROPPATCH {rel} body={body[:300]}")
        if not p.exists():
            self._send(404)
            return
        try:
            root = ET.fromstring(body)
            for prop in root.iter(q("getlastmodified")):
                if prop.text:
                    dt = email.utils.parsedate_to_datetime(prop.text.strip())
                    ts = dt.timestamp()
                    if NO_PROPPATCH:
                        log(f"PROPPATCH ignored (simulated), wanted mtime={ts}")
                    else:
                        os.utime(p, (ts, ts))
                        log(f"PROPPATCH applied mtime={ts} ({prop.text})")
        except Exception as e:
            log(f"PROPPATCH parse error {e!r}")
            self._send(400)
            return
        resp = ET.Element(q("multistatus"))
        r = ET.SubElement(resp, q("response"))
        ET.SubElement(r, q("href")).text = href_for(rel)
        ps = ET.SubElement(r, q("propstat"))
        prop = ET.SubElement(ps, q("prop"))
        ET.SubElement(prop, q("getlastmodified")).text = email.utils.formatdate(p.stat().st_mtime, usegmt=True)
        ET.SubElement(ps, q("status")).text = "HTTP/1.1 200 OK"
        self._send(207, ET.tostring(resp, encoding="utf-8", xml_declaration=True),
                   {"Content-Type": "application/xml; charset=utf-8"})

    def do_PUT(self):
        rel = urllib.parse.urlsplit(self.path).path
        p = target(rel)
        body = self._body()
        log(f"PUT {rel} bytes={len(body)}")
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_bytes(body)
        self._send(201)

    def do_GET(self):
        rel = urllib.parse.urlsplit(self.path).path
        p = target(rel)
        rng = self.headers.get("Range")
        log(f"GET {rel} range={rng or '-'}")
        if not p.exists() or p.is_dir():
            self._send(404)
            return
        data = p.read_bytes()
        total = len(data)
        if rng:
            start, end = parse_range(rng, total)
            if start is None:
                # Unsatisfiable: RFC 7233 asks for 416 with Content-Range.
                self._send(416, headers={"Content-Range": f"bytes */{total}"})
                return
            chunk = data[start:end + 1]
            self._send(206, chunk, {
                "Content-Type": "application/octet-stream",
                "Content-Range": f"bytes {start}-{end}/{total}",
                "Accept-Ranges": "bytes",
            })
            return
        self._send(200, data, {
            "Content-Type": "application/octet-stream",
            "Accept-Ranges": "bytes",
        })

    def do_HEAD(self):
        rel = urllib.parse.urlsplit(self.path).path
        p = target(rel)
        exists = p.exists()
        headers = {"Accept-Ranges": "bytes"} if exists else None
        length = p.stat().st_size if exists and p.is_file() else 0
        self._send(200 if exists else 404, headers=headers,
                   content_length=length)

    def do_MKCOL(self):
        rel = urllib.parse.urlsplit(self.path).path
        p = target(rel)
        log(f"MKCOL {rel}")
        p.mkdir(parents=True, exist_ok=True)
        self._send(201)

    def do_DELETE(self):
        rel = urllib.parse.urlsplit(self.path).path
        p = target(rel)
        log(f"DELETE {rel}")
        if p.is_dir():
            import shutil
            shutil.rmtree(p, ignore_errors=True)
        elif p.exists():
            p.unlink()
        self._send(204)

    def do_MOVE(self):
        rel = urllib.parse.urlsplit(self.path).path
        dest = urllib.parse.urlsplit(self.headers.get("Destination", "")).path
        src, dst = target(rel), target(dest)
        log(f"MOVE {rel} -> {dest}")
        dst.parent.mkdir(parents=True, exist_ok=True)
        src.replace(dst)
        self._send(201)

    def do_COPY(self):
        import shutil
        rel = urllib.parse.urlsplit(self.path).path
        dest = urllib.parse.urlsplit(self.headers.get("Destination", "")).path
        src, dst = target(rel), target(dest)
        log(f"COPY {rel} -> {dest}")
        if not src.exists():
            self._send(404)
            return
        dst.parent.mkdir(parents=True, exist_ok=True)
        if src.is_dir():
            import shutil
            if dst.exists():
                shutil.rmtree(dst, ignore_errors=True)
            shutil.copytree(src, dst)
        else:
            shutil.copyfile(src, dst)
        self._send(201)


if __name__ == "__main__":
    log(f"serving {ROOT} on 127.0.0.1:{PORT}")
    http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
