"""Concurrent cold native reads over real loopback WebRTC and a shared paced HTTP fixture."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from http.server import ThreadingHTTPServer
import json
import math
from pathlib import Path
import secrets
import tempfile
from threading import Event, Lock, Thread
from time import monotonic, sleep

from interop import digest, exchange, login, native, pack


BLOCK = 512 * 1024


class Broker(exchange.Exchange):
    def handle(self, credential, payload, **options):
        if self.legacy:
            options["stripes"] = False
        status, headers, reply = super().handle(credential, payload, **options)
        for message in reply.get("signals", []):
            lines = message["sdp"].splitlines()
            message["sdp"] = "\r\n".join(line for line in lines if not line.startswith("a=candidate:")
                                            or " 127.0.0.1 " in line)+"\r\n"
        return status, headers, reply


class Local(ThreadingHTTPServer):
    request_queue_size = 128
    daemon_threads = True


class Handler(exchange.Handler):
    def do_POST(self):
        try:
            super().do_POST()
        except (ConnectionAbortedError, ConnectionResetError, BrokenPipeError):
            # Closing the library cancels outstanding signaling polls.
            if not self.server.closing:
                raise

    def do_GET(self):
        s = self.server
        if self.path == s.pin:
            body = s.manifest
        elif self.path in s.blocks:
            body = s.blocks[self.path]
        else:
            return self.reply(404, {}, {})
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.path == s.pin:
            return self.wfile.write(body)
        with s.lock:
            s.order.append(body[0])
        for i in range(0,len(body),2048):
            part = body[i:i+2048]
            with s.lock:
                due = s.free = max(monotonic(),s.free)+len(part)*8/(s.mbps*1_000_000)
            sleep(max(0,due-monotonic()))
            self.wfile.write(part)


def run(args, s, config, key):
    start = Event()
    finished = Event()
    clients = []
    public = b"".join(s.blocks.values())
    roles = ["shared"] * args.players
    interrupted = {}
    if args.mixed:
        if args.players % 10:
            raise ValueError("mixed cohorts need a multiple of ten")
        roles = ["warm","receive","combat","shared","receive",
                 "shared","warm","combat","direct","new"] * (args.players//10)
        s.pack.write_bytes(pack(*s.blocks.values()))
        roles.sort(key=lambda role: role=="new")
    elif args.interrupt:
        raise ValueError("--interrupt requires --mixed")

    def load(c):
        start.wait()
        at = monotonic()
        status = c("read")
        return round((monotonic()-at)*1000), status

    def frames():
        while not finished.wait(.10):
            for i,(c,role) in enumerate(zip(clients,roles)):
                if args.interrupt and role=="warm" and i%2==0 and start.is_set():
                    if i in interrupted or c("status")["sent_bytes"]>=16384:
                        state = c("fight")
                        interrupted.setdefault(i,state["sent_bytes"])
                        continue
                c("fight" if role=="combat" else "tick")

    def open_client(i):
        opts = dict(config,token=login.issue(bytes.fromhex(key),i+1,1))
        role = roles[i]
        if role == "warm":
            opts["pack_path"] = str(s.pack)
        client = native(args.library.resolve(),opts,role!="direct",role not in ("direct","receive"),public)
        for _ in range(3):
            client("fight" if role=="combat" else "tick")
        return client

    game = Thread(target=frames,daemon=True)
    game.start()
    try:
        initial = len(roles)-roles.count("new")
        with ThreadPoolExecutor(max_workers=8) as workers:
            clients.extend(workers.map(open_client,range(initial)))
        until = monotonic()+12
        while True:
            ready = sum(c("status")["connected"]>0 for c in clients)
            if ready == args.players or monotonic()>=until:
                break
            sleep(.25)
        # Newly joined accounts start without a pre-established channel.
        if args.mixed:
            with ThreadPoolExecutor(max_workers=8) as workers:
                clients.extend(workers.map(open_client,range(initial,args.players)))
        # Isolated clients still have to complete and count toward the tail.
        with ThreadPoolExecutor(max_workers=args.players) as workers:
            futures = [workers.submit(load,c) for c in clients]
            start.set()
            results = [job.result() for job in futures]
        if args.mixed:
            sleep(2.2)  # One normal reporting interval, excluded from read times.
        summary = s.exchange.summary()["recent"]
        # A warm client can finish reading before it serves its first peer.
        results = [(ms,c("status")) for c,(ms,_) in zip(clients,results)]
        times = sorted(ms for ms,_ in results)
        origin = sum(row["origin_bytes"] for _,row in results)
        peer = sum(row["peer_bytes"] for _,row in results)
        local = sum(row["local_bytes"] for _,row in results)
        if origin+peer+local != len(public)*len(clients) or origin!=len(s.order)*BLOCK:
            raise RuntimeError("origin accounting mismatch")
        if args.interrupt and not interrupted:
            raise RuntimeError("no upload was interrupted")
        for i,at in interrupted.items():
            row = results[i][1]
            if row["upload_kbps"] or row["sent_bytes"]-at > 2048:
                raise RuntimeError("upload continued in combat")
        cohorts = {}
        for role in sorted(set(roles)):
            group = [result for r,result in zip(roles,results) if r==role]
            stats = dict(players=len(group),connected=sum(row["connected"]>0 for _,row in group),p95Ms=sorted(ms for ms,_ in group)[math.ceil(.95*len(group))-1],
                         recipients=sum(row["peer_bytes"]>0 for _,row in group),
                         peer=sum(row["peer_bytes"] for _,row in group),
                         sent=sum(row["sent_bytes"] for _,row in group))
            if role in ("direct","combat","receive") and stats["sent"]:
                raise RuntimeError("protected player uploaded")
            if role=="direct" and stats["peer"]:
                raise RuntimeError("consent violation")
            cohorts[role] = stats
        first = s.order[:args.players-roles.count("warm")]
        return dict(cohorts=cohorts,localBytes=local,players=len(results),connected=ready,
                    interrupted=len(interrupted),reportedPlayers=summary.get("originPlayers",0),
                    reportedKbps=summary.get("originMedian",0),
                    mbps=args.mbps,legacy=args.legacy,blocks=args.blocks,
                    firstWave=[first.count(i+1) for i in range(args.blocks)],
                    p50Ms=times[(len(times)-1)//2],p95Ms=times[math.ceil(.95*len(times))-1],
                    maxMs=max(times),originBytes=origin,peerBytes=peer,
                    recipients=sum(row["peer_bytes"]>0 for _,row in results),
                    exits=sum(row["early_exits"] for _,row in results))
    finally:
        s.closing = True
        finished.set()
        game.join()
        for c in clients:
            c("stop")


def main(args):
    data = [bytes([i+1])*BLOCK for i in range(args.blocks)]
    files = {"/right.bin":dict(size=sum(map(len,data)),blocks=list(map(digest,data)))}
    for name in ("/map.bin","/client.wasm","/scene.json"):
        files[name] = dict(size=2,blocks=[digest(b"{}")])
    with tempfile.TemporaryDirectory() as tmp, Local(("127.0.0.1",0),Handler) as s:
        path = Path(tmp)/"delivery.json"
        key,group = secrets.token_hex(32),secrets.token_hex(6)
        path.write_text(json.dumps(f"IEAS1 {group} {secrets.token_hex(8)} 0 {secrets.token_hex(32)}"))
        s.pack = Path(tmp)/"warm.iepack"
        s.closing = False
        s.exchange = Broker(dict(secret=key,group=group),path)
        s.exchange.legacy = args.legacy
        s.lock,s.order,s.free,s.mbps = Lock(),[],0,args.mbps
        s.manifest = json.dumps(dict(format=1,files=files)).encode()
        s.pin = "/assets/releases/"+digest(s.manifest)+".json"
        s.blocks = {f"/assets/blocks/{digest(b)[:2]}/{digest(b)}.bin":b for b in data}
        url = f"http://127.0.0.1:{s.server_port}"
        config = dict(manifest_url=url+s.pin,exchange_url=url+"/session/assets")
        Thread(target=s.serve_forever,daemon=True).start()
        try:
            print(json.dumps(run(args,s,config,key)))
        finally:
            s.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library",type=Path)
    parser.add_argument("--players",type=int,default=10,choices=range(2,101,2),metavar="EVEN_2..100")
    parser.add_argument("--blocks",type=int,default=4,choices=(2,4,8,16))
    parser.add_argument("--mbps",type=int,default=20,choices=(20,50,100,200))
    parser.add_argument("--interrupt",action="store_true",help="interrupt active uploads with combat samples")
    parser.add_argument("--mixed",action="store_true",help="mix warm, cold, combat, download-only, opted-out and new players")
    parser.add_argument("--legacy",action="store_true",help="control run without coordinated scheduling")
    main(parser.parse_args())
