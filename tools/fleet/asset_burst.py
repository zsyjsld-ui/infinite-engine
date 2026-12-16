"""Run a synthetic crowd against a private, short-lived Rust asset origin."""
import argparse
import asyncio
import hashlib
import hmac
import json
import math
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
from contextlib import asynccontextmanager
import tempfile
import time


@asynccontextmanager
async def proxy(folder, origin, mode, nginx):
    if mode == "direct":
        yield origin, None
        return
    # No system configuration, public listener or global trust-store changes.
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    crt, key = folder/"localhost.crt", folder/"localhost.key"
    subprocess.run(["openssl","req","-x509","-newkey","rsa:2048","-nodes","-days","1",
                    "-subj","/CN=localhost","-addext","subjectAltName=IP:127.0.0.1",
                    "-keyout",str(key),"-out",str(crt)],check=True,stderr=subprocess.PIPE)
    context = ssl.create_default_context(cafile=str(crt))
    buffering = {"buffered":"proxy_buffering on; proxy_ignore_headers X-Accel-Buffering;",
                 "stream":"proxy_buffering off;", "auto":"proxy_buffering on;"}[mode]
    (folder/"local.conf").write_text(f"""
daemon off;
master_process off;
pid local.pid;
error_log stderr crit;
events {{ worker_connections 1024; }}
http {{
    access_log off;
    client_body_temp_path body;
    proxy_temp_path proxy;
    fastcgi_temp_path fast;
    uwsgi_temp_path uwsgi;
    scgi_temp_path scgi;
    server {{
        listen 127.0.0.1:{port} ssl backlog=512 sndbuf=16k;
        ssl_certificate localhost.crt;
        ssl_certificate_key localhost.key;
        ssl_protocols TLSv1.2 TLSv1.3;
        location /assets/ {{
            proxy_pass http://127.0.0.1:{origin};
            proxy_http_version 1.1;
            proxy_set_header Connection "";
            proxy_set_header X-Infinite-Source $remote_addr;
            {buffering}
        }}
        location / {{ return 404; }}
    }}
}}
""")
    server = await asyncio.create_subprocess_exec(str(nginx), "-p", str(folder)+"/", "-c", "local.conf",
                                                   stderr=asyncio.subprocess.PIPE)
    try:
        for _ in range(100):
            if server.returncode is not None:
                raise RuntimeError((await server.stderr.read()).decode())
            try:
                reader, writer = await asyncio.open_connection("127.0.0.1",port,ssl=context)
            except ConnectionRefusedError:
                await asyncio.sleep(.02)
                continue
            writer.write(b"GET /internal/delivery HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            await writer.drain()
            status = await asyncio.wait_for(reader.readline(), 3)
            writer.close()
            if not status.startswith(b"HTTP/1.1 404 "):
                raise RuntimeError("private route exposed")
            break
        else:
            raise RuntimeError("local proxy did not start")
        yield port, context
    finally:
        if server.returncode is None:
            server.terminate()
        await server.wait()


class Feedback:
    """Replay verified player reads into the real broker and owner controller."""
    def __init__(self, folder):
        import delivery
        import exchange
        import login
        config = dict(group="012345abcdef", secret=secrets.token_hex(32))
        self.control = delivery.Control(folder, config)
        self.exchange = exchange.Exchange(config, self.control.path)
        self.login = login
        self.key = bytes.fromhex(config["secret"])
        self.rates = {}
        self.sessions = {}
        self.warning = False

    def record(self, player, seconds):
        now = time.monotonic()
        rate = max(1,min(100000,int(262144*.008/max(.000001,seconds))))
        previous, at = self.rates.get(player, (rate, -100))
        self.rates[player] = ((rate+previous)//2, at)
        if now-at < .4:
            return
        token = self.login.issue(self.key,player+1,1)
        data = dict(version="0"*64,session=self.sessions.get(player,""),join=True,
                    share=False,report=[0,262144,0])
        code,_,reply = self.exchange.handle(token,data,origin_kbps=self.rates[player][0])
        if code!=200:
            raise RuntimeError("synthetic feedback refused")
        self.sessions[player] = reply["session"]
        self.rates[player] = (self.rates[player][0],now)

    def observe(self, stats):
        state = self.control.measure(time.monotonic(),stats,self.exchange.summary())
        self.warning |= state.get("slowReceipts",False)
        return state


async def benchmark(binary, players, profile, mode="direct", nginx="nginx", feedback=False):
    # One account per player. Never use an external URL or an existing server.
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        root = folder / "public"
        root.mkdir()
        key = secrets.token_bytes(32)
        policy = folder / "delivery.json"
        policy.write_text(json.dumps("IEAS1 012345abcdef 1111222233334444 0 "+key.hex()))
        monitor = Feedback(folder) if feedback else None
        paths = []
        for i in range(2):
            data = bytes([i+1]) * 262144
            sha = hashlib.sha256(data).hexdigest()
            url = f"/assets/blocks/{sha[:2]}/{sha}.bin"
            file = root / url[len("/assets/"):]
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_bytes(data)
            paths.append((url, sha))
        process = await asyncio.create_subprocess_exec(
            str(binary.resolve()), str(root), "200", "0", str(policy),
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
        try:
            line = (await asyncio.wait_for(process.stdout.readline(), 5)).decode().strip()
            if not line.startswith("http://127.0.0.1:"):
                raise RuntimeError("local origin did not start")
            port = int(line.split(":")[2].split("/")[0])
            async with proxy(folder, port, mode, nginx) as (endpoint, context):
                result = await asyncio.wait_for(run(port, players, profile, paths, key,
                                                    endpoint, context, monitor), 75)
                return dict(proxy=mode, **result)
        finally:
            if process.returncode is None:
                process.terminate()
            await process.wait()


async def run(port, players, profile, paths, key, endpoint, context, feedback):
    now = time.monotonic
    gates = asyncio.Event()
    results, first, samples = [], [], []
    sockets = []
    free = 0.0
    received = peak_queue = 0

    async def request(path, ticket="", slow=False):
        nonlocal free, received
        sock = socket.socket()
        sock.setblocking(False)
        if slow:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8192)
        try:
            await asyncio.get_running_loop().sock_connect(sock, ("127.0.0.1", endpoint if ticket else port))
            tls = dict(ssl=context,server_hostname="127.0.0.1") if ticket and context else {}
            reader, writer = await asyncio.open_connection(sock=sock, limit=8192, **tls)
        except BaseException:
            sock.close()
            raise
        try:
            header = f"X-Infinite-Delivery: {ticket}\r\n" if ticket else "Connection: close\r\n"
            writer.write(f"GET {path} HTTP/1.1\r\nHost: localhost\r\n{header}\r\n".encode())
            await writer.drain()
            head = (await reader.readuntil(b"\r\n\r\n")).decode().lower()
            if not head.startswith("http/1.1 200 "):
                raise RuntimeError("invalid HTTP response")
            size = int(head.split("content-length:")[1].split("\r")[0])
            if not ticket:
                return json.loads(await reader.readexactly(size))
            first.append(now()-start)
            body = bytearray()
            while len(body) < size:
                packet = await reader.readexactly(min(4096, size-len(body)))
                body.extend(packet)
                # One aggregate queue even when some players are still waiting
                # for a connection. Limit the temporary stall to six seconds.
                if slow and (profile != "drop" or .45 <= now()-start < 6.45):
                    free = max(free, now()) + len(packet)*8/(250_000 if profile == 'isolated' else 20_000_000)
                    until = min(free, start+6.45) if profile == "drop" else free
                    await asyncio.sleep(max(0, until-now()))
                received += len(packet)
            if profile == "idle":
                sockets.append(writer)
            return hashlib.sha256(body).hexdigest()
        finally:
            if not ticket or profile != "idle":
                writer.close()

    async def player(i):
        alias = f"{i:032x}."+str(int(time.time())+120)
        ticket = alias+"."+hmac.new(key, alias.encode(), hashlib.sha256).hexdigest()
        await gates.wait()
        slow = profile in ("drop","limited") or (profile == "isolated" and i == 0)
        async def read(path, expected):
            at = now()
            if await request(path, ticket, slow) != expected:
                raise RuntimeError("block mismatch")
            if feedback:
                feedback.record(i,now()-at)

        if profile == "parallel":
            await asyncio.gather(*(read(*item) for item in paths))
        else:
            for item in paths:
                await read(*item)
        results.append(now()-start)

    async def monitor():
        nonlocal peak_queue
        while len(results)<players:
            try:
                data = await asyncio.wait_for(request("/internal/delivery"), .6)
                if feedback:
                    feedback.observe(data)
                peak_queue = max(peak_queue, data["bytes"]-received)
                samples.append([round(now()-start, 2),data["target"],data["active"],data["bytes"],received])
            except asyncio.TimeoutError:
                samples.append([round(now()-start, 2),None,None,None,received])
            await asyncio.sleep(.25)

    start = now()
    jobs = [asyncio.create_task(player(i)) for i in range(players)]
    probe = asyncio.create_task(monitor())
    gates.set()
    try:
        await asyncio.gather(*jobs)
        await probe
    finally:
        for task in [probe, *jobs]:
            task.cancel()
        for writer in sockets:
            writer.close()

    def percentile(values, fraction):
        return round(1000*sorted(values)[math.ceil(fraction*len(values))-1])
    receipts = {}
    if feedback:
        state = feedback.observe(await asyncio.wait_for(request("/internal/delivery"), 2))
        receipts = dict(warning=feedback.warning,players=state.get("originPlayers",0),
                        medianKbps=state.get("originMedian",0))
    return dict(players=len(results), profile=profile, blocks=len(first), receipts=receipts,
                headerP95Ms=percentile(first,.95), p50Ms=percentile(results,.5),
                p95Ms=percentile(results,.95), maxMs=percentile(results,1),
                peakPendingBytes=peak_queue, receivedBytes=received, counters=samples)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--players", type=int, default=100, choices=range(1,129), metavar="1..128")
    parser.add_argument("--profile", choices=("normal","idle","drop","limited","isolated","parallel"), default="normal")
    parser.add_argument("--proxy", choices=("direct","buffered","stream","auto"), default="direct")
    parser.add_argument("--feedback",action="store_true",help="Linux only: validate owner receipt warnings")
    parser.add_argument("--nginx",default="nginx",help="nginx executable with SSL support")
    args = parser.parse_args()
    print(json.dumps(asyncio.run(benchmark(args.binary,args.players,args.profile,args.proxy,args.nginx,args.feedback))))
