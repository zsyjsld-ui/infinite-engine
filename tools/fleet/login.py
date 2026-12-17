#!/usr/bin/python3
"""Loopback session broker. No SSH, deployment, voter or owner credentials."""
from collections import Counter, OrderedDict, deque
from concurrent.futures import ThreadPoolExecutor
import base64
import hashlib
import hmac
import http.client
import http.server
import ipaddress
import json
import math
from pathlib import Path
import re
import sys
from urllib.parse import urlsplit
import threading
import time

SESSION = "/session"
PROBE = "/session/maintenance"
CHOICES = "/session/choices"
QUALITY = "/session/quality"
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


def issue_choices(secret, slots, ttl=60):
    """Short-lived permission to compare lines. Cannot mint a game ticket."""
    if not 0 < len(slots) <= 4 or not 0 < ttl <= 90 or any(type(i)!=int or not 1<=i<=8 for i in slots):
        raise ValueError("invalid choices")
    return sign(secret, "IEPICK1.%d.%s" % (int(time.time())+ttl, "".join(map(str,sorted(set(slots))))))


def choices(secret, token):
    body = token.rpartition(".")[0]
    if (len(token) > 96 or not re.fullmatch(r"IEPICK1\.[0-9]{1,12}\.[1-8]{1,4}", body)
            or not token.isascii() or not hmac.compare_digest(sign(secret, body), token)):
        return []
    _, expiry, slots = body.split(".")
    return list(map(int,slots)) if 0 < int(expiry)-int(time.time()) <= 90 else []


def endpoint(url):
    if not re.fullmatch(r"wss://[A-Za-z0-9.-]{1,253}(?::[1-9][0-9]{0,4})?", url):
        raise ValueError("invalid game WSS origin")
    parts = urlsplit(url)
    if any(not re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", x)
           for x in parts.hostname.split(".")):
        raise ValueError("invalid host")
    return parts.hostname, parts.port or 443


class Node:
    def __init__(self, row):
        self.id, self.host, self.secret = row["id"], row["ip"], key(row["key"])
        ip = ipaddress.ip_address(self.host)
        nets = ("10.0.0.0/8","172.16.0.0/12","192.168.0.0/16","fc00::/7")
        if not (ip.is_loopback or any(ip in ipaddress.ip_network(net) for net in nets)):
            raise ValueError("expected an encrypted private route")
        self.public = row["wss"]
        alt = row.get("alternates", [])
        if not isinstance(alt, list) or len(alt)>2:
            raise ValueError("expected up to two alternate origins")
        self.paths = [self.public, *alt]
        self.transports = row.get("webtransport", {})
        if not isinstance(self.transports,dict):
            raise ValueError("expected per-slot WebTransport endpoints")
        for slot, url in self.transports.items():
            if not re.fullmatch("[1-8]",slot) or not re.fullmatch(
                    r"https://[A-Za-z0-9.-]+(?::[1-9][0-9]{0,4})?/[A-Za-z0-9_/-]*",url):
                raise ValueError("invalid WebTransport URL")
            endpoint("wss://"+urlsplit(url).netloc)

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
                status = {"epoch":data["epoch"], "maintenance":data["maintenance"]}
                for name in ("compute","used"):
                    if type(data.get(name)) is int and 0 <= data[name] <= 100:
                        status[name] = data[name]
                for name in ("pressure","closed","slow"):
                    if type(data.get(name)) is bool:
                        status[name] = data[name]
                return 200, {}, status
            if data["nodeId"] != self.id or not data["token"]:
                return FAIL
            # No private endpoints or unverified transport hints reach the browser.
            result = {name:data[name] for name in ("mapId","channelId","mapEpoch","nodeId","token")}
            ttl = data.get("ticketTtlMs")
            if type(ttl) is int and 0 < ttl <= 60000:
                result["ticketTtlMs"] = ttl
            if "wireBootstrap" in data:
                result["wireBootstrap"] = data["wireBootstrap"]
            # Public UDP forwarding is opt-in. Use the pin from this exact
            # ticket issuer, never expose the listener's private address.
            wt = self.transports.get(str(slot))
            pin = data.get("wtCertHashSha256")
            if wt and data.get("wt") and isinstance(pin,str) and re.fullmatch(r"[A-Za-z0-9+/]{43}=",pin):
                raw = base64.b64decode(pin)
                if len(raw)==32 and any(raw):
                    result.update(wt=wt, wtCertHashSha256=pin)
                    if type(data.get("wtCommandAssist")) is int and data["wtCommandAssist"] == 1:
                        result["wtCommandAssist"] = 1
            result.update(ws=f"{self.public}/line/{slot}/ws", maintenanceCheck=True)
            return 200, {}, result
        except ERRORS:
            return FAIL
        finally:
            conn.close()


class RequestBudget:
    """Charge only verified identities, before discovery or a node request.

    The one-second limit bounds the four-second history as well. No token
    strings, IP headers or unverified account numbers are retained.
    """
    def __init__(self, per_second, concurrent):
        self.per_second = per_second
        self.concurrent = concurrent
        self.lock = threading.Lock()
        self.starts = deque()
        self.recent = deque()
        self.counts = Counter()
        self.active = set()
        self.busy = 0
        self.rejected = 0

    def reserve(self, account):
        now = time.monotonic()
        while self.starts and self.starts[0] <= now - 1:
            self.starts.popleft()
        while self.recent and self.recent[0][0] <= now - 4:
            _, old = self.recent.popleft()
            self.counts[old] -= 1
            if not self.counts[old]:
                del self.counts[old]
        if self.busy >= self.concurrent or len(self.starts) >= self.per_second:
            return 1
        if account is not None:
            if account in self.active:
                return 1
            if self.counts[account] >= 4:
                return 4
            self.active.add(account)
            self.counts[account] += 1
            self.recent.append((now, account))
        self.starts.append(now)
        self.busy += 1
        return 0

    def run(self, account, operation, *args):
        with self.lock:
            retry = self.reserve(account)
            if retry:
                self.rejected += 1
                return 429, {"Retry-After":str(retry), "X-Reconnect-Ms":str(retry*1000)}, {}
        try:
            return operation(*args)
        finally:
            with self.lock:
                self.busy -= 1
                self.active.discard(account)


class SourceProtection:
    """The trusted local proxy must replace X-Infinite-Source on public requests.
    Forwarding chains and arbitrary client identifiers are never trusted.
    """
    WINDOW, MIN_SPAN, STRIKES, PAUSE, CAPACITY = 30, 2, 8, 60, 4096

    def __init__(self, enabled):
        if type(enabled) is not bool:
            raise ValueError("proxySource must be boolean")
        self.enabled = enabled
        self.lock = threading.Lock()
        self.watching = OrderedDict()
        self.blocked = OrderedDict()
        self.bans = self.denied = self.untracked = 0

    @staticmethod
    def source(headers):
        values = headers.get_all("X-Infinite-Source", [])
        if len(values) != 1 or len(values[0]) > 45 or "%" in values[0]:
            return None
        try:
            ip = ipaddress.ip_address(values[0])
        except ValueError:
            return None
        if ip.version == 6 and ip.ipv4_mapped:
            ip = ip.ipv4_mapped
        return ip.packed[:8]

    def expire(self, now):
        for table in (self.watching, self.blocked):
            while table and next(iter(table.values()))[0] <= now:
                table.popitem(last=False)

    def snapshot(self):
        with self.lock:
            self.expire(time.monotonic())
            return dict(enabled=self.enabled, active=len(self.blocked), bans=self.bans,
                        denied=self.denied, untracked=self.untracked)

    def request(self, headers, secret, token, operation, *args):
        if not self.enabled:
            return operation(token, *args)
        peer = self.source(headers)
        if peer is None:
            return 400, {}, {}
        with self.lock:
            now = time.monotonic()
            self.expire(now)
            if peer in self.blocked:
                self.denied += 1
                seconds = max(1, math.ceil(self.blocked[peer][0] - now))
                return 429, {"Retry-After":str(seconds), "X-Reconnect-Ms":str(seconds*1000)}, {}
        result = operation(token, *args)
        if result[0] != 401 or not token:
            return result
        # Missing, expired or wrong-purpose but authentically signed tokens
        # are ordinary login failures, not evidence against a shared address.
        if len(token) <= 128 and token.isascii() and hmac.compare_digest(
                sign(secret, token.rpartition(".")[0]), token):
            return result
        with self.lock:
            now = time.monotonic()
            self.expire(now)
            if peer in self.blocked:
                return result
            if peer not in self.watching and len(self.watching)+len(self.blocked) >= self.CAPACITY:
                self.untracked += 1
                return result
            until, count = self.watching.get(peer, (now+self.WINDOW, 0))
            if count+1 >= self.STRIKES and now-(until-self.WINDOW) >= self.MIN_SPAN:
                del self.watching[peer]
                self.blocked[peer] = (now+self.PAUSE,)
                self.bans += 1
            else:
                self.watching[peer] = (until, count+1)
        return result


class Broker:
    def __init__(self, cfg):
        self.secret = key(cfg["secret"])
        self.sources = SourceProtection(cfg.get("proxySource", False))
        self.nodes = [Node(row) for row in cfg["nodes"]]
        n = len(self.nodes)
        self.starter = cfg.get("starter")
        if self.starter is not None and (type(self.starter)!=int or self.starter not in {p.id for p in self.nodes}):
            raise ValueError("missing starter host")
        if (not (1 if self.starter else 3) <= n <= 12 or len({self.secret, *(p.secret for p in self.nodes)}) != n+1 or
                any(type(p.id) is not int or not 0 < p.id <= 2**32-1 for p in self.nodes) or
                any(len({getattr(p,field) for p in self.nodes}) != n for field in ("id","host","public"))):
            raise ValueError("expected distinct game machines and independent keys")
        self.probe = cfg.get("probe",False)
        self.group = cfg.get("group")
        if self.starter and self.group is not None and not re.fullmatch("[a-f0-9]{12}",self.group):
            raise ValueError("invalid storage group")
        paths = [endpoint(url) for p in self.nodes for url in p.paths]
        if type(self.probe) is not bool or len(set(paths))!=len(paths) or (not self.probe and len(paths)>n):
            raise ValueError("use distinct game origins and enable probing for alternate paths")
        self.samples = {}
        self.sample_lock = threading.Lock()
        self.pool = ThreadPoolExecutor(max_workers=16)
        self.locks = {i:threading.Lock() for i in range(1,9)}
        self.cache = {}
        # Keep maintenance polls and optional route comparisons independent
        # of signed game tickets. Leave capacity in the 32-worker HTTP server.
        self.budgets = {SESSION:RequestBudget(256, 24), PROBE:RequestBudget(256, 4),
                        CHOICES:RequestBudget(16, 4)}
        self.pick_lock = threading.Lock()
        self.next_node = 0
        self.next_slot = {node.id:0 for node in self.nodes}

    def enrollment(self, node, address, challenge):
        if not self.starter or not self.group or node==str(self.starter) or not re.fullmatch("[a-f0-9]{64}",challenge):
            return None
        for p in self.nodes:
            if str(p.id)==node and str(ipaddress.ip_address(p.host))==address:
                proof=hmac.new(p.secret,b"IE-ENROLL-1"+bytes.fromhex(challenge),hashlib.sha256)
                return (self.group+"/"+proof.hexdigest()).encode("ascii")
        return None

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

    def report(self, token, data):
        player = identity(self.secret, token)
        if not player or not self.probe:
            return 401, {}, {}
        account, slot = player
        if not isinstance(data,dict) or set(data)!={"node","ms","jitter","miss"} or not all(
                type(data[k]) is int and 0 <= data[k] <= upper for k,upper in
                (("node",2**32-1),("ms",1500),("jitter",1500),("miss",3))):
            return 400, {}, {}
        now = time.monotonic()
        until, route = self.cache.get(slot,(0,None))
        if not route or route[0].id!=data["node"] or now>until+10:
            return 409, {}, {}
        with self.sample_lock:
            if account in self.samples and now-self.samples[account][0]<30:
                return 429, {}, {}
            if len(self.samples)>=4096:
                del self.samples[next(iter(self.samples))]
            self.samples.pop(account,None)
            self.samples[account] = now,data
        return 200, {}, {}

    def summary(self):
        # Hints for the owner only. Never feed player reports into global placement.
        with self.sample_lock:
            now = time.monotonic()
            self.samples = {k:v for k,v in self.samples.items() if now-v[0]<120}
            rows = list(self.samples.values())
        out = {}
        for p in self.nodes:
            samples = [s for _,s in rows if s["node"]==p.id]
            good = [s for s in samples if s["miss"]<3]
            if samples:
                out[str(p.id)] = dict(count=len(samples),
                    ms=sorted(s["ms"] for s in good)[len(good)//2] if good else None,
                    jitter=sorted(s["jitter"] for s in good)[len(good)//2] if good else None,
                    miss=round(sum(s["miss"] for s in samples)*100/(3*len(samples))))
        return {"group":self.group,"quality":out,"sources":self.sources.snapshot(),
                "limited":{path:budget.rejected for path,budget in self.budgets.items()}}

    def compare(self, token):
        slots = choices(self.secret,token)
        if not slots:
            return 401, {}, {}
        return self.budgets[CHOICES].run(None, self._compare, slots)

    def _compare(self, slots):
        # The discovery pool is separate so its callers cannot deadlock the probe tasks.
        with ThreadPoolExecutor(max_workers=len(slots)) as workers:
            rows = []
            for slot, route in zip(slots,workers.map(self.route,slots)):
                if not route:
                    continue
                node, state = route
                if state["maintenance"] or state.get("closed"):
                    continue
                rows.append(dict(slot=slot, node=node.id, paths=node.paths if self.probe else [],
                                 compute=state.get("compute"), used=state.get("used"),
                                 pressure=state.get("pressure",False), slow=state.get("slow",False)))
        if rows:
            # Break ties by machine first. Hosting three eligible lines must
            # not attract three times the load of a peer with one line.
            def rank(row):
                load = max(v if v is not None else 50 for v in (row["compute"],row["used"]))
                return row["slow"], row["pressure"], load//5
            best = min(map(rank,rows))
            peers = sorted({r["node"] for r in rows if rank(r)==best})
            with self.pick_lock:
                host = peers[self.next_node % len(peers)]
                self.next_node = (self.next_node+1) % len(peers)
                lanes = [r for r in rows if r["node"]==host and rank(r)==best]
                first = lanes[self.next_slot[host] % len(lanes)]
                self.next_slot[host] = (self.next_slot[host]+1) % len(lanes)
            rows.sort(key=lambda r:(rank(r),r is not first))
        return 200, {}, {"choices":rows}

    def select_slot(self, slots):
        """Trusted account service only, before binding a new role.
        This is a hint, never a reservation or a login capability.
        """
        # Trusted in-process placement must not compete for the public quota.
        allowed = choices(self.secret, issue_choices(self.secret, slots))
        if not allowed:
            return None
        _, _, result = self._compare(allowed)
        rows = result.get("choices", [])
        return rows[0]["slot"] if rows else None

    def handle(self, token, path):
        if path == CHOICES:
            return self.compare(token)
        if path not in (SESSION, PROBE):
            return 404, {}, {}
        player = identity(self.secret, token)
        if not player:
            return 401, {}, {}
        account, slot = player
        return self.budgets[path].run(account, self._handle, account, slot, path)

    def _handle(self, account, slot, path):
        route = self.route(slot)
        if not route:
            return FAIL
        node, state = route
        if path == PROBE:
            return 200, {}, {k:state[k] for k in ("maintenance","epoch")}
        if state["maintenance"]:
            return 503, {"X-World-Maintenance":"1","Retry-After":"15"}, {}
        code, headers, grant = node.request(slot, account, SESSION)
        if code == 200 and grant["mapEpoch"] != state["epoch"]:
            return FAIL
        if code == 200 and self.probe:
            grant["entryPaths"] = node.paths
        return code, headers, grant


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def credential(self):
        auth = self.headers.get_all("Authorization", [])
        cookies = [v.strip()[len(COOKIE)+1:] for line in self.headers.get_all("Cookie", [])
                   for v in line.split(";") if v.strip().startswith(COOKIE+"=")]
        if len(auth) == 1 and auth[0].startswith("Bearer "):
            token = auth[0][7:]
        elif not auth and len(cookies) == 1:
            token = cookies[0]
        else:
            token = ""
        return token

    def do_GET(self):
        if self.path.startswith("/internal/enroll/"):
            fields=self.path.split("/")
            proof=self.server.broker.enrollment(*fields[3:]) if len(fields)==6 else None
            if not proof:
                self.reply(403,{}, {})
                return
            self.send_response(200)
            self.send_header("Content-Type","text/plain")
            self.send_header("Content-Length",str(len(proof)))
            self.send_header("Cache-Control","no-store")
            self.end_headers()
            self.wfile.write(proof)
            return
        if self.path == "/internal/quality":
            self.reply(200, {}, self.server.broker.summary())
            return
        broker=self.server.broker
        self.reply(*broker.sources.request(self.headers,broker.secret,self.credential(),
                                           broker.handle,self.path.split("?", 1)[0]))

    def do_POST(self):
        size = self.headers.get_all("Content-Length", [])
        if (self.path!=QUALITY or self.headers.get("Content-Type")!="application/json"
                or len(size)!=1 or not re.fullmatch("[0-9]{1,3}",size[0]) or int(size[0])>120
                or "Transfer-Encoding" in self.headers):
            self.reply(400, {}, {})
            return
        try:
            sample = json.loads(self.rfile.read(int(size[0])))
        except ValueError:
            self.reply(400, {}, {})
            return
        broker=self.server.broker
        self.reply(*broker.sources.request(self.headers,broker.secret,self.credential(),
                                           broker.report,sample))

    def reply(self, code, headers, data):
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


def reload_starter(server,path):
    # Additive updates only. Do not invalidate in-flight requests or accept a
    # switched group, key, host, public origin or an accidental removal.
    while True:
        time.sleep(3)
        old=server.broker
        try:
            cfg=json.loads(path.read_text())
            if len(cfg["nodes"])<=len(old.nodes):
                continue
            new=Broker(cfg)
            previous={p.id:vars(p) for p in old.nodes}
            if not (new.starter==old.starter and old.secret==new.secret and old.group==new.group and
                    new.sources.enabled==old.sources.enabled and
                    all(p.id not in previous or vars(p)==previous[p.id] for p in new.nodes)
                    and set(previous)<={p.id for p in new.nodes}):
                new.pool.shutdown()
                continue
            # Existing and newly started requests must share one admission
            # window even while a previous node request is still in flight.
            new.budgets=old.budgets
            new.sources=old.sources
            server.broker=new
            # Existing handler references keep the old executor alive until completion.
        except ERRORS:
            continue


if __name__ == "__main__":
    path=Path(sys.argv[1])
    with Server(Broker(json.loads(path.read_text()))) as server:
        if server.broker.starter:
            threading.Thread(target=reload_starter,args=(server,path),daemon=True).start()
        server.serve_forever()
