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
import tempfile
import time


async def benchmark(binary, players, profile):
    # One account per player. Never use an external URL or an existing server.
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        root = folder / "public"
        root.mkdir()
        key = secrets.token_bytes(32)
        policy = folder / "delivery.json"
        policy.write_text(json.dumps("IEAS1 012345abcdef 1111222233334444 0 "+key.hex()))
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
            return await asyncio.wait_for(run(port, players, profile, paths, key), 60)
        finally:
            if process.returncode is None:
                process.terminate()
            await process.wait()


async def run(port, players, profile, paths, key):
    now = time.monotonic
    gates = asyncio.Event()
    results, first, samples = [], [], []
    sockets = []
    free = 0.0

    async def request(path, ticket="", slow=False):
        nonlocal free
        sock = socket.socket()
        sock.setblocking(False)
        if slow:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8192)
        try:
            await asyncio.get_running_loop().sock_connect(sock, ("127.0.0.1", port))
            reader, writer = await asyncio.open_connection(sock=sock, limit=8192)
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
            if await request(path, ticket, slow) != expected:
                raise RuntimeError("block mismatch")

        if profile == "parallel":
            await asyncio.gather(*(read(*item) for item in paths))
        else:
            for item in paths:
                await read(*item)
        results.append(now()-start)

    async def monitor():
        while len(results)<players:
            try:
                data = await asyncio.wait_for(request("/internal/delivery"), .6)
                samples.append([round(now()-start, 2),data["target"],data["active"],data["bytes"]])
            except asyncio.TimeoutError:
                samples.append([round(now()-start, 2),None,None,None])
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
    return dict(players=len(results), profile=profile, blocks=len(first),
                headerP95Ms=percentile(first,.95), p50Ms=percentile(results,.5),
                p95Ms=percentile(results,.95), maxMs=percentile(results,1),
                counters=samples)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--players", type=int, default=100, choices=range(1,129), metavar="1..128")
    parser.add_argument("--profile", choices=("normal","idle","drop","limited","isolated","parallel"), default="normal")
    args = parser.parse_args()
    print(json.dumps(asyncio.run(benchmark(args.binary,args.players,args.profile))))
