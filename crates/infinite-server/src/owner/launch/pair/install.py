#!/usr/bin/python3
"""cloud-init user data for a new Linux host. Keep private until expiry."""
import base64
import hashlib
import ipaddress
import os
import platform
import shutil
import socket
import subprocess
import time
import urllib.parse
import urllib.request
from pathlib import Path

PARCEL = "__PARCEL__"
LIMIT = 512 * 1024 * 1024


class Direct(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        raise ValueError("redirect not allowed")


def download(url, digest, path):
    parts = urllib.parse.urlsplit(url)
    if parts.scheme != 'https' or not parts.hostname or parts.username or parts.query or parts.fragment:
        raise ValueError("expected a public HTTPS release URL")
    client = urllib.request.build_opener(Direct, urllib.request.ProxyHandler({}))
    with path.open("xb") as out:
        for attempt in range(5):
            start = out.tell()
            try:
                req = urllib.request.Request(url, headers={"Range": "bytes=%d-" % start} if start else {})
                with client.open(req, timeout=20) as response:
                    if response.status == 200:
                        out.seek(0)
                        out.truncate()
                    elif response.status != 206 or not response.headers.get("Content-Range", "").startswith("bytes %d-" % start):
                        raise ValueError("invalid range")
                    length = int(response.headers["Content-Length"])
                    if length <= 0 or out.tell() + length > LIMIT:
                        raise ValueError("release size out of bounds")
                    while length:
                        chunk = response.read(min(length, 256 * 1024))
                        if not chunk:
                            raise OSError("incomplete download")
                        out.write(chunk)
                        length -= len(chunk)
                    out.flush()
                    os.fsync(out.fileno())
                    break
            except OSError:
                if attempt == 4:
                    raise
                time.sleep(2 ** attempt)
    h = hashlib.sha256()
    with path.open("rb") as binary:
        if binary.read(4) != b"\x7fELF":
            raise ValueError("expected Linux executable")
        binary.seek(0)
        for chunk in iter(lambda: binary.read(262144), b""):
            h.update(chunk)
    if h.hexdigest() != digest:
        raise ValueError("release SHA-256 mismatch")


def install(root, unit, spec):
    url, digest, node, hub, split, mbps, token = spec.splitlines()
    ip = ipaddress.ip_address(hub)
    with socket.socket(socket.AF_INET6 if ip.version == 6 else socket.AF_INET, socket.SOCK_DGRAM) as route:
        route.connect((str(ip), 8911))
        local = ipaddress.ip_address(route.getsockname()[0])
    if not local.is_private or local.is_loopback != ip.is_loopback:
        raise ValueError("private route to group required")
    endpoint = ("[%s]" if local.version == 6 else "%s") % local
    if unit.exists() or root.exists() or not 0 < int(mbps) <= 100000 or not 0 < int(node) <= 12:
        raise ValueError("expected fresh server and valid quotas")
    if shutil.disk_usage(root.parent).free < 2 * LIMIT:
        raise ValueError("insufficient installation space")
    root.mkdir(mode=0o755)
    root.chmod(0o755)
    binary = root / "server"
    download(url, digest, root / "partial")
    (root / "partial").chmod(0o755)
    (root / "partial").rename(binary)
    ticket = root / "join"
    with os.fdopen(os.open(ticket, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as out:
        out.write(token)
    opts = " --partitioned" if split == "1" else ""
    with unit.open("x") as out:
        out.write(f"""[Unit]
Description=Infinite game host
After=network-online.target
Wants=network-online.target
StartLimitIntervalSec=300
StartLimitBurst=4

[Service]
DynamicUser=yes
StateDirectory=infinite-worker
StateDirectoryMode=0700
WorkingDirectory=/var/lib/infinite-worker
LoadCredential=join:{ticket}
ExecStart={binary} --data . --node {int(node)} --voter {endpoint}:9100 --pair-port 8911 --port 8910 --game-mbps {int(mbps)} --join-file %d/join{opts}
# On a crash the main process is already gone. A stale marker would block restart.
ExecStop=:/bin/sh -c 'if [ -n "$MAINPID" ] && kill -0 "$MAINPID" 2>/dev/null; then /usr/bin/touch STOP; fi'
KillSignal=SIGCONT
SendSIGKILL=no
TimeoutStopSec=150
Restart=on-failure
RestartSec=10
StandardOutput=null
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
UMask=0077

[Install]
WantedBy=multi-user.target
""")


if __name__ == "__main__":
    if os.geteuid() or platform.system() != "Linux" or platform.machine() != "x86_64":
        raise SystemExit("requires a fresh x86-64 Linux cloud-init VM")
    os.umask(0o077)
    spec = base64.urlsafe_b64decode(PARCEL + "==").decode()
    install(Path("/opt/infinite-worker"), Path("/etc/systemd/system/infinite-worker.service"), spec)
    subprocess.run(["systemctl", "daemon-reload"], check=True)
    subprocess.run(["systemctl", "enable", "--now", "infinite-worker.service"], check=True)
