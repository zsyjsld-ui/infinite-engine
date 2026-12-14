#!/usr/bin/python3
"""Loopback session broker. No SSH, deployment, voter or owner credentials."""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import hmac
import http.client
import http.server
import ipaddress
import json
from pathlib import Path
import re
import sys
import threading
import time

SESSION = "/session"
PROBE = "/session/maintenance"
COOKIE = "__Host-infinite"
FAIL = (503, {"Retry-After": "2"}, {})
ERRORS = (OSError, http.client.HTTPException, ValueError, KeyError, TypeError, AttributeError)


def key(text):
    if not re.fullmatch("[0-9a-f]{64}", text) or not int(text, 16):
        raise ValueError("expected a random independent login key")
    return bytes.fromhex(text)


def sign(secret, text):
    return text+"."+hmac.new(secret, text.encode("ascii"), hashlib.sha256).hexdigest()


def issue(secret, account, slot, ttl=300):
    """Call only after the account service has resolved the player's saved slot."""
    if not (0 < account < 2**64 and 0 < slot <= 8 and 0 < ttl <= 300):
        raise ValueError("invalid admission")
    return sign(secret, "IEPLAY1.%d.%d.%d" % (int(time.time())+ttl, account, slot))


def identity(secret, token):
    if not token.isascii() or len(token) > 128:
        return None
    body, _, tag = token.rpartition(".")
    if not re.fullmatch(r"IEPLAY1\.\d{1,12}\.\d{1,20}\.[1-8]", body):
        return None
    if not hmac.compare_digest(sign(secret, body), token):
        return None
    _, expiry, account, slot = body.split(".")
    if 0 < int(expiry)-int(time.time()) <= 300 and 0 < int(account) < 2**64:
        return int(account), int(slot)
    return None


class Node:
    def __init__(self, row):
        self.id, self.host, self.secret = row["id"], row["ip"], key(row["key"])
        ip = ipaddress.ip_address(self.host)
        nets = ("10.0.0.0/8","172.16.0.0/12","192.168.0.0/16","fc00::/7")
        if not (ip.is_loopback or any(ip in ipaddress.ip_network(net) for net in nets)):
            raise ValueError("expected an encrypted private route")
        self.public = row["wss"]
        if not re.fullmatch(r"wss://[A-Za-z0-9.-]+(?::[0-9]{1,5})?", self.public):
            raise ValueError("invalid game WSS origin")

    def request(self, slot, account, path):
        # Never forward player cookies, query parameters, credentials or Host.
        auth = sign(self.secret, "IEHOP1.%d.%s.%d.%d.%d" %
                    (self.id, path, int(time.time())+8, account, slot))
        conn = http.client.HTTPConnection(self.host, 19099+slot, timeout=1.3)
        try:
            conn.request("GET", path, headers={"Authorization":"Bearer "+auth})
            r = conn.getresponse()
            headers = {}
            for name in ("X-Reconnect-Ms","X-Reconnect-Queue","Retry-After","X-World-Maintenance"):
                value = r.getheader(name, "")
                if re.fullmatch("[0-9]{1,10}", value):
                    headers[name] = value
            if r.status in (429, 503):
                return r.status, headers, {}
            if r.status != 200:
                return FAIL
            data = json.loads(r.read(16384))
            if path == PROBE:
                if type(data.get("maintenance")) is not bool or not int(data["epoch"]):
                    return FAIL
                return 200, {}, {"epoch":data["epoch"], "maintenance":data["maintenance"]}
            if data["nodeId"] != self.id or not data["token"]:
                return FAIL
            # No private endpoints or unverified transport hints reach the browser.
            result = {name:data[name] for name in ("mapId","channelId","mapEpoch","nodeId","token")}
            if "wireBootstrap" in data:
                result["wireBootstrap"] = data["wireBootstrap"]
            result.update(ws=f"{self.public}/line/{slot}/ws", maintenanceCheck=True)
            return 200, {}, result
        except ERRORS:
            return FAIL
        finally:
            conn.close()


class Broker:
    def __init__(self, cfg):
        self.secret = key(cfg["secret"])
        self.nodes = [Node(row) for row in cfg["nodes"]]
        n = len(self.nodes)
        if (not 3 <= n <= 12 or len({self.secret, *(p.secret for p in self.nodes)}) != n+1 or
                any(type(p.id) is not int or not 0 < p.id <= 2**32-1 for p in self.nodes) or
                any(len({getattr(p,field) for p in self.nodes}) != n for field in ("id","host","public"))):
            raise ValueError("expected distinct game machines and independent keys")
        self.pool = ThreadPoolExecutor(max_workers=16)
        self.locks = {i:threading.Lock() for i in range(1,9)}
        self.cache = {}

    def route(self, slot):
        # One discovery per active slot, shared by concurrent reconnects.
        with self.locks[slot]:
            until, result = self.cache.get(slot, (0, None))
            if time.monotonic() >= until:
                replies = self.pool.map(lambda p:p.request(slot, 0, PROBE), self.nodes)
                active = [(p,r[2]) for p,r in zip(self.nodes,replies) if r[0] == 200]
                result = active[0] if len(active) == 1 else None
                self.cache[slot] = time.monotonic() + (2 if result else 1), result
            return result

    def handle(self, token, path):
        if path not in (SESSION, PROBE):
            return 404, {}, {}
        player = identity(self.secret, token)
        if not player:
            return 401, {}, {}
        account, slot = player
        route = self.route(slot)
        if not route:
            return FAIL
        node, state = route
        if path == PROBE:
            return 200, {}, state
        if state["maintenance"]:
            return 503, {"X-World-Maintenance":"1","Retry-After":"15"}, {}
        code, headers, grant = node.request(slot, account, SESSION)
        if code == 200 and grant["mapEpoch"] != state["epoch"]:
            return FAIL
        return code, headers, grant


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        auth = self.headers.get_all("Authorization", [])
        cookies = [v.strip()[len(COOKIE)+1:] for line in self.headers.get_all("Cookie", [])
                   for v in line.split(";") if v.strip().startswith(COOKIE+"=")]
        if len(auth) == 1 and auth[0].startswith("Bearer "):
            token = auth[0][7:]
        elif not auth and len(cookies) == 1:
            token = cookies[0]
        else:
            token = ""
        code, headers, data = self.server.broker.handle(token, self.path.split("?", 1)[0])
        body = json.dumps(data).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        for name,value in headers.items():
            self.send_header(name,value)
        self.end_headers()
        self.wfile.write(body)


class Server(http.server.ThreadingHTTPServer):
    def __init__(self, broker, port=8922):
        self.broker = broker
        self.capacity = threading.BoundedSemaphore(32)
        super().__init__(("127.0.0.1", port), Handler)

    def process_request(self, sock, addr):
        sock.settimeout(4)
        if not self.capacity.acquire(blocking=False):
            self.shutdown_request(sock)
            return
        try:
            super().process_request(sock, addr)
        except Exception:
            self.capacity.release()
            raise

    def process_request_thread(self, sock, addr):
        try:
            super().process_request_thread(sock, addr)
        finally:
            self.capacity.release()


if __name__ == "__main__":
    with Server(Broker(json.loads(Path(sys.argv[1]).read_text()))) as server:
        server.serve_forever()
