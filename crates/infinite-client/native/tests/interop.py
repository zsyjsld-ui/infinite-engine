"""Loopback-only browser smoke test. Run with Python 3 and a native library."""
import ctypes as ffi
import hashlib
import json
from http.server import ThreadingHTTPServer
from pathlib import Path
import secrets
import struct
import sys
import tempfile
import threading

HERE = Path(__file__).resolve().parent
WEB = HERE.parents[1] / "web"
sys.path.insert(0, str(HERE.parents[3] / "tools/fleet"))
if sys.platform == "win32":
    # The fleet test broker imports the Linux node agent for validation only.
    # No node commands or file locking are used in this loopback process.
    import types
    from unittest.mock import patch
    with patch.dict(sys.modules, {"fcntl": types.ModuleType("fcntl")}):
        import exchange
        import login
else:
    import exchange
    import login


def digest(data):
    return hashlib.sha256(data).hexdigest()


def pack(*blocks):
    index = b"".join(hashlib.sha256(b).digest() + struct.pack("<I", len(b)) for b in blocks)
    return b"IEPACK1\n" + struct.pack("<I", len(blocks)) + index + b"".join(blocks)


def native(library, config, receive=True, share=True, expected=None):
    lib = ffi.CDLL(str(library))
    u, key, size, ptr = ffi.c_uint32, ffi.c_uint64, ffi.c_size_t, ffi.c_void_p

    def bind(name, result, *args):
        f = getattr(lib, "ie_assets_" + name)
        f.argtypes = args
        f.restype = result
        return f

    data = json.dumps(config).encode()
    handle = bind("open", key, ptr, size)(data, len(data))
    if not handle:
        raise RuntimeError("cannot open native release")
    consent = bind("consent", None, key, u, u)
    sample = bind("sample", None, key, u, u, u, u, u)
    status = bind("status", ffi.c_int64, key, ptr, size)
    read = bind("read", ffi.c_int64, key, ptr, size, ptr, size)
    close = bind("close", None, key)
    consent(handle, int(receive), int(share))
    expected = RIGHT if expected is None else expected

    def control(action, rtt=30, jitter=2):
        if action == "stop":
            close(handle)
            return
        if action in ("tick", "fight"):
            sample(handle, 11 if action == "fight" else 3, rtt, jitter, 14, 0)
        if action == "tick":
            return
        if action == "read":
            buf = ffi.create_string_buffer(len(expected))
            if read(handle, b"/right.bin", 10, buf, len(expected)) != len(expected) or buf.raw != expected:
                raise ValueError("native digest mismatch")
        buf = ffi.create_string_buffer(512)
        length = status(handle, buf, len(buf))
        return json.loads(buf.raw[:length])

    return control


LEFT = b"!" * 524288
RIGHT = b"," * 196639
SECOND = b"%" * 524288
FILES = {"/scene.json": b"{}", "/map.bin": b"x", "/client.wasm": b"test",
         "/left.bin": LEFT, "/right.bin": RIGHT, "/second.bin": SECOND}
MANIFEST = json.dumps(dict(format=1, files={
    path: dict(size=len(data), blocks=[digest(data)]) for path, data in FILES.items()
})).encode()
PIN = "/assets/releases/" + digest(MANIFEST) + ".json"


class TestPage(exchange.Handler):
    def do_GET(self):
        if self.headers.get("Host") != self.server.host:
            return self.reply(403, {}, {})
        if self.path == self.server.route:
            return self.send_file(b'<meta charset="utf-8"><title>Native RTC</title>'
                                  b'<pre>Loading...</pre><script type="module" src="/test.mjs"></script>',
                                  "text/html")
        if self.path in self.server.modules:
            return self.send_file(self.server.modules[self.path].read_bytes(), "text/javascript")
        if self.path == PIN:
            return self.send_file(MANIFEST)
        if self.path == "/browser.iepack":
            return self.send_file(pack(RIGHT))
        if self.path.startswith("/assets/blocks/"):
            self.server.requests.append(self.path)
            key = digest(SECOND)
            if self.path == f"/assets/blocks/{key[:2]}/{key}.bin":
                return self.send_file(SECOND)
        return self.reply(404, {}, {})

    def send_file(self, data, mime="application/octet-stream"):
        self.send_response(200)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        if self.headers.get("Host") != self.server.host:
            return self.reply(403, {}, {})
        if self.path == "/session/assets":
            return super().do_POST()
        if self.headers.get("X-Test") != self.server.route:
            return self.reply(403, {}, {})
        if self.path == "/init":
            return self.reply(200, {}, dict(pin=PIN, token=self.server.player))
        if self.path in ("/status", "/read", "/fight"):
            state = self.server.control(self.path[1:])
            return self.reply(200, {}, dict(**state, blocks=len(self.server.requests)))
        return self.reply(404, {}, {})


def main(library):
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), TestPage) as server:
        path = Path(tmp) / "delivery.json"
        key, group = secrets.token_hex(32), secrets.token_hex(6)
        path.write_text(json.dumps(f"IEAS1 {group} {secrets.token_hex(8)} 2048 {secrets.token_hex(32)}"))
        server.exchange = exchange.Exchange(dict(secret=key, group=group), path)
        server.player = login.issue(bytes.fromhex(key), 22, 1)
        server.host = f"127.0.0.1:{server.server_port}"
        server.route = "/" + secrets.token_hex(12)
        server.requests = []
        server.modules = {"/" + name + ".mjs": WEB / (name + ".mjs") for name in (
            "asset-format", "asset-cache", "asset-pack", "asset-release", "delivery", "upload-guard", "transfer-policy")}
        server.modules["/test.mjs"] = HERE / "interop.mjs"
        local = Path(tmp) / "native.iepack"
        local.write_bytes(pack(LEFT, SECOND))
        url = "http://" + server.host
        threading.Thread(target=server.serve_forever, daemon=True).start()
        server.control = native(library, dict(manifest_url=url + PIN, exchange_url=url + "/session/assets",
                                             token=login.issue(bytes.fromhex(key), 11, 1), pack_path=str(local)))
        try:
            import time
            for _ in range(4):
                server.control("tick")
                time.sleep(0.1)
            print(url + server.route, flush=True)
            for _ in range(900):
                server.control("tick")
                time.sleep(0.1)
        except KeyboardInterrupt:
            pass
        finally:
            server.control("stop")
            server.shutdown()


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
