"""Measure real RTC datagrams on two private loopback queues, without system QoS changes."""
import argparse
import heapq
import itertools
import json
from pathlib import Path
from queue import Queue
import secrets
import select
import socket
import tempfile
from threading import Event, Lock, Thread
from time import perf_counter as now, sleep
from http.server import ThreadingHTTPServer

from websockets.exceptions import ConnectionClosed
from websockets.sync.server import serve
from interop import HERE, WEB, digest, exchange, login, native, pack


class Link:
    """A separate upstream FIFO for each peer. The game shares that sender's queue."""

    def __init__(self, kbps, loss):
        self.kbps, self.loss = kbps, loss
        self.free = self.num = self.bytes = self.drops = self.peak = 0
        self.lock = Lock()

    def due(self, size, datagram=False):
        with self.lock:
            t = now()
            self.free = max(t, self.free) + (size + 28) * .008 / self.kbps
            if datagram:
                self.num += 1
                self.bytes += size
                self.peak = max(self.peak, round((self.free - t) * 1000))
                if self.loss and self.num % self.loss == 0:
                    self.drops += 1
                    return None
            return self.free + .032

    def probe(self, seq):
        return self.due(72) + .032 + .001 * ((seq * 7) % 13 - 6)

    def report(self):
        return dict(bytes=self.bytes, drop=self.drops, peakMs=self.peak)


class Relay:
    def __init__(self, up, loss, slow):
        self.slow = slow
        self.down = [0., 0.]
        self.paths = [Link(up, loss), Link(up, loss)]
        self.ends = []
        self.stopped = Event()
        for _ in range(2):
            sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
            sock.bind(("127.0.0.1", 0))
            self.ends.append(sock)

    def route(self, side, sdp):
        # Only the two local fixture peers. Do not pass through external ICE candidates.
        port = self.ends[side].getsockname()[1]
        lines = [line for line in sdp.splitlines() if line and
                 not line.startswith(("a=candidate:", "a=end-of-candidates"))]
        lines.extend([f"a=candidate:1 1 udp 2130706431 127.0.0.1 {port} typ host",
                      "a=end-of-candidates", ""])
        return "\r\n".join(lines)

    def forward(self):
        pending, targets = [], [None, None]
        serial = itertools.count()
        while not self.stopped.is_set():
            while pending and pending[0][0] <= now():
                _, _, side, packet = heapq.heappop(pending)
                if targets[side]:
                    self.ends[side].sendto(packet, targets[side])
            wait = max(0, min(.025, pending[0][0] - now())) if pending else .025
            for sock in select.select(self.ends, [], [], wait)[0]:
                side = self.ends.index(sock)
                try:
                    data, src = sock.recvfrom(65536)
                except ConnectionResetError:
                    continue
                if src[0] != "127.0.0.1" or len(pending) >= 256:
                    continue
                targets[side] = src
                due = self.paths[side].due(len(data), True)
                if due:
                    # Isolate a slow transit hop from the player's game uplink.
                    if self.slow:
                        due = max(self.down[side], due) + (len(data)+28)*.008/320
                        self.down[side] = due
                    heapq.heappush(pending, (due, next(serial), 1-side, data))
        for sock in self.ends:
            sock.close()

    def echo(self, ws):
        # Timestamp on receipt, even when an earlier reply is still in flight.
        queue = Queue(64)

        def send():
            while True:
                item = queue.get()
                if not item:
                    return
                due, msg = item
                sleep(max(0, due - now()))
                try:
                    ws.send(msg)
                except (OSError, ConnectionClosed):
                    return

        Thread(target=send, daemon=True).start()
        try:
            for seq, msg in enumerate(ws):
                queue.put_nowait((self.paths[0].probe(seq), msg))
        finally:
            queue.put_nowait(None)

    def telemetry(self, control, pressure):
        # Native game samples use the second FIFO's simulated service times.
        seq, pending, clock, jitter, last = 0, [], 64, 0, 64
        while not self.stopped.is_set():
            t = now()
            if pending and pending[0][0] <= t:
                _, start = pending.pop(0)
                rtt = round((t-start)*1000)
                clock = round(.75*clock + .25*rtt)
                jitter = round(.75*jitter + .25*abs(last-rtt))
                last = rtt
                # A deterministic host signal after upload has actually started.
                stressed = pressure and self.paths[1].bytes >= 16384
                control("tick", clock, max(18, jitter) if stressed else jitter)
            if not pending or t - pending[-1][1] >= .05:
                pending.append((self.paths[1].probe(seq), t))
                seq += 1
            sleep(.001)


class Broker(exchange.Exchange):
    def handle(self, credential, body, **options):
        status, headers, reply = super().handle(credential, body, **options)
        for signal in reply.get("signals", []):
            who = login.identity(self.login_key, credential)
            if not who:
                return 401, {}, {}
            signal["sdp"] = self.relay.route(0 if who[0] == 22 else 1, signal["sdp"])
        return status, headers, reply


LEFT = bytes(range(256)) * 1024
RIGHT = bytes(reversed(range(256))) * 1024
FILES = {"/map.bin": LEFT, "/right.bin": RIGHT, "/client.wasm": b"test", "/scene.json": b"{}"}
MANIFEST = json.dumps(dict(format=1, files={
    k: dict(size=len(v), blocks=[digest(v)]) for k, v in FILES.items()
})).encode()
PIN = "/assets/releases/" + digest(MANIFEST) + ".json"
BLOCKS = {f"/assets/blocks/{digest(p)[:2]}/{digest(p)}.bin": p for p in (LEFT, RIGHT)}
PAGE = b"""<!doctype html><meta charset=utf-8><title>RTC load test</title>
<style>body{margin:0}canvas{width:1280px;height:720px}
pre{position:absolute;top:0;background:white;color:#111;padding:1em}</style>
<canvas></canvas><pre>Measuring...</pre><script type=module src=/work.mjs></script>"""


class Page(exchange.Handler):
    def local(self):
        return (self.headers.get("Host") == self.server.host and
                self.headers.get("Origin", self.server.url) == self.server.url and
                self.headers.get("Sec-Fetch-Site", "none") in ("none", "same-origin"))

    def do_POST(self):
        if not self.local():
            return self.reply(403, {}, {})
        super().do_POST()

    def do_GET(self):
        s = self.server
        if not self.local():
            return self.reply(403, {}, {})
        name = self.path
        mime = "application/octet-stream"
        offset = 0
        if name == "/":
            data, mime = PAGE, "text/html"
        elif name == "/init":
            return self.reply(200, {}, s.config)
        elif name in ("/status", "/load"):
            return self.reply(200, {}, s.control("read" if name == "/load" else "status"))
        elif name == "/done":
            self.reply(200, {}, dict(native=s.control("status"), origin=s.sent,
                                     paths=[link.report() for link in s.exchange.relay.paths]))
            s.finished.set()
            return
        elif name == "/browser.iepack":
            data = pack(RIGHT)
        elif name == PIN:
            data = MANIFEST
        elif name in s.modules:
            data, mime = s.modules[name].read_bytes(), "text/javascript"
        elif name in BLOCKS:
            data = BLOCKS[name]
            if self.headers.get("Range"):
                import re
                match = re.fullmatch(r"bytes=([0-9]{1,6})-", self.headers["Range"])
                if not match or not 0 < int(match[1]) < len(data):
                    return self.reply(416, {}, {})
                offset = int(match[1])
        else:
            return self.reply(404, {}, {})
        self.send_response(206 if offset else 200)
        if offset:
            self.send_header("Content-Range", f"bytes {offset}-{len(data)-1}/{len(data)}")
        self.send_header("Content-Length", str(len(data)-offset))
        self.send_header("Content-Type", mime)
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        if name not in BLOCKS:
            return self.wfile.write(data)
        start = now() + .064
        for i in range(offset, len(data), 4096):
            packet = data[i:i+4096]
            sleep(max(0, start + (i-offset+len(packet))*.008/s.rate - now()))
            self.wfile.write(packet)
            s.sent += len(packet)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", type=Path)
    parser.add_argument("--on", action="store_true", help="enable peer delivery")
    parser.add_argument("--send", action="store_true", help="browser uploads before combat")
    parser.add_argument("--fast", action="store_true", help="use the higher capacity profile")
    parser.add_argument("--slow-peer", action="store_true", help="320 kbps peer-only transit hop")
    parser.add_argument("--pressure", action="store_true", help="inject 18 ms native game jitter during upload")
    args = parser.parse_args()
    if args.pressure and (not args.on or args.slow_peer or args.send or args.fast):
        parser.error("use --pressure with --on in the default receive profile")
    relay = Relay(4096, 0, args.slow_peer) if args.fast else Relay(1280, 125, args.slow_peer)
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Page) as s:
        s.finished = Event()
        s.rate, s.sent = (1024 if args.fast else 768), 0
        s.host = f"127.0.0.1:{s.server_port}"
        s.url = "http://" + s.host
        s.modules = {"/"+folder.name+"/"+p.name: p for folder in (WEB, WEB.parent/"examples")
                     for p in folder.glob("*.mjs")}
        s.modules["/work.mjs"] = HERE / "weak_link.mjs"
        path = Path(tmp) / "delivery.json"
        key, group = secrets.token_hex(32), secrets.token_hex(6)
        path.write_text(json.dumps(f"IEAS1 {group} {secrets.token_hex(8)} {s.rate} {secrets.token_hex(32)}"))
        s.exchange = Broker(dict(secret=key, group=group), path)
        s.exchange.relay = relay
        local = Path(tmp) / "native.iepack"
        local.write_bytes(pack(LEFT))
        with serve(relay.echo, "127.0.0.1", 0, origins=[s.url], compression=None, max_size=256) as ws:
            s.config = dict(token=login.issue(bytes.fromhex(key), 22, 1), pin=PIN, on=args.on, slow=args.slow_peer, fast=args.fast, pressure=args.pressure,
                            mode="tx" if args.send else "rx", port=ws.socket.getsockname()[1])
            for run in (relay.forward, ws.serve_forever, s.serve_forever):
                Thread(target=run, daemon=True).start()
            config = dict(manifest_url=s.url+PIN, exchange_url=s.url+"/session/assets",
                          token=login.issue(bytes.fromhex(key), 11, 1), pack_path=str(local))
            s.control = native(args.library.resolve(), config, args.on, args.on and not args.send, RIGHT)
            game = Thread(target=relay.telemetry, args=(s.control, args.pressure), daemon=True)
            game.start()
            try:
                print(s.url, flush=True)
                s.finished.wait(90)
            except KeyboardInterrupt:
                pass
            finally:
                relay.stopped.set()
                game.join()
                s.control("stop")
                ws.shutdown()
                s.shutdown()


if __name__ == "__main__":
    main()
