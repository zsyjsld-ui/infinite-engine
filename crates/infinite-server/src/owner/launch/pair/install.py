#!/usr/bin/python3
"""cloud-init user data for a new Linux host. Keep private until expiry."""
import base64
import hashlib
import ipaddress
import json
import re
import tempfile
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


# Only a new Ubuntu host with explicit, local first-boot authorization
# installs the overlay package. Never fetch scripts or secrets from assets.
TAILNET = ipaddress.ip_network("fd7a:115c:a1e0::/48")
MESH_KEY = ""
APT_KEY_SHA256 = "3e03dacf222698c60b8e2f990b809ca1b3e104de127767864284e6c228f1fb39"


def install_mesh():
    release = Path("/etc/os-release").read_text().splitlines()
    if "ID=ubuntu" not in release:
        raise ValueError("preinstall Tailscale on this distribution")
    suite = next((s for s in ("jammy", "noble") if "VERSION_CODENAME=" + s in release), None)
    if not suite:
        raise ValueError("expected Ubuntu 22.04 or 24.04")
    repo = "https://pkgs.tailscale.com/stable/ubuntu"
    client = urllib.request.build_opener(Direct, urllib.request.ProxyHandler({}))
    with client.open(f"{repo}/{suite}.noarmor.gpg", timeout=30) as response:
        raw = response.read(16384)
    if hashlib.sha256(raw).hexdigest() != APT_KEY_SHA256:
        raise ValueError("unexpected package signing key, verify the release or preinstall Tailscale")
    # Scope the signing key and package source to this download only.
    with tempfile.TemporaryDirectory(dir="/run") as work:
        folder = Path(work)
        folder.chmod(0o755)
        key = folder / "release.gpg"
        key.write_bytes(raw)
        key.chmod(0o644)
        src = folder / "source.list"
        src.write_text(f"deb [arch=amd64 signed-by={key}] {repo} {suite} main\n")
        src.chmod(0o644)
        apt = ["apt-get", "-o", "Acquire::Retries=2", "-o", "DPkg::Lock::Timeout=90"]
        only = apt + ["-o", f"Dir::Etc::sourcelist={src}", "-o", "Dir::Etc::sourceparts=-",
                      "-o", "APT::Get::List-Cleanup=0"]
        for args in [only + ["update"], only + ["download", "tailscale"]]:
            subprocess.run(args, cwd=work, timeout=240, check=True)
        package, = folder.glob("tailscale_*_amd64.deb")
        package.chmod(0o644)
        subprocess.run(apt + ["update"], check=True, timeout=240)
        subprocess.run(apt + ["install", "-y", "--no-install-recommends", str(package)],
                       env=dict(os.environ, DEBIAN_FRONTEND="noninteractive"), check=True, timeout=300)


def mesh_address(auth):
    cli = "/usr/bin/tailscale"
    if auth:
        if not re.fullmatch(r"tskey-auth-[a-zA-Z0-9_-]{12,180}", auth):
            raise ValueError("use a single-use device authorization")
        if not Path(cli).is_file():
            install_mesh()
        subprocess.run(["systemctl", "enable", "--now", "tailscaled"], check=True, timeout=90)
        for attempt in range(20):
            status = subprocess.run([cli, "status", "--json"], stdout=subprocess.PIPE,
                                    stderr=subprocess.DEVNULL, timeout=5)
            state = json.loads(status.stdout or b"{}").get("BackendState")
            if state == "NeedsLogin":
                break
            if state not in (None, "NoState", "Starting") or attempt == 19:
                raise ValueError("expected a fresh overlay client ready for login")
            time.sleep(1)
        with tempfile.NamedTemporaryFile(mode="w", dir="/run") as key:
            key.write(auth)
            key.flush()
            # Never put the key in argv, the unit or the journal.
            subprocess.run([cli, "up", "--auth-key=file:" + key.name, "--accept-dns=false",
                            "--accept-routes=false", "--timeout=120s"], check=True, timeout=135,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if not Path(cli).is_file():
        raise ValueError("join the group tailnet first or provide a one-off key for a fresh host")
    value = subprocess.check_output([cli, "ip", "-6"], timeout=15).decode().strip()
    addr = ipaddress.ip_address(value)
    if addr not in TAILNET or "%" in value:
        raise ValueError("expected a Tailscale IPv6 address")
    return addr


def group_address(hub, token, auth):
    if hub == "seed" and token == "-":
        return mesh_address(auth)
    ip = ipaddress.ip_address(hub)
    if not (ip.is_loopback or ip in TAILNET or
            any(ip in ipaddress.ip_network(cidr) for cidr in ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "fc00::/7"))):
        raise ValueError("only trusted private or overlay group addresses are allowed")
    if auth and ip not in TAILNET:
        raise ValueError("this group was not enrolled on the overlay")
    host = ("[%s]" if ip.version == 6 else "%s") % ip
    match = re.fullmatch(r"IEA1-\d+@" + re.escape(host) + r":(\d{1,5})/[A-Za-z0-9_-]{43}", token)
    if not match or not 1 <= int(match[1]) <= 65535:
        raise ValueError("invalid group address")
    expected = mesh_address(auth) if ip in TAILNET else None
    # Wait for the actual pair service, without sending or consuming a ticket.
    for attempt in range(20):
        try:
            with socket.create_connection((str(ip), int(match[1])), timeout=3) as conn:
                local = ipaddress.ip_address(conn.getsockname()[0])
                if expected is not None and expected != local:
                    raise ValueError("route does not use this machine's overlay address")
                if not local.is_private or local.is_loopback != ip.is_loopback:
                    raise ValueError("private route to group required")
                with conn.makefile("rb") as hello:
                    if hello.read(8) != b"IE-PAIR1":
                        raise ValueError("unexpected pairing endpoint")
                return local
        except OSError:
            if attempt == 19:
                raise RuntimeError("group unreachable, check overlay access to the pairing port") from None
            time.sleep(2)


# Called at service startup without root, including after a reboot.
WAIT = """import socket, sys, time
for attempt in range(60):
    try:
        with socket.socket(socket.AF_INET6) as s:
            s.bind((sys.argv[1], 0))
        break
    except OSError:
        if attempt == 59:
            raise SystemExit('overlay address not ready, verify device identity')
        time.sleep(1)
"""

def install(root, unit, spec):
    url, digest, node, hub, split, mbps, token = spec.splitlines()
    seed = hub == "seed"
    if split not in ("0", "1") or (seed and (node not in ("1", "2", "3") or token != "-")):
        raise ValueError("invalid deployment type")
    if unit.exists() or root.exists() or not 0 < int(mbps) <= 100000 or not 0 < int(node) <= 12:
        raise ValueError("expected fresh server and valid quotas")
    if shutil.disk_usage(root.parent).free < 2 * LIMIT:
        raise ValueError("insufficient installation space")
    root.mkdir(mode=0o755)
    root.chmod(0o755)
    binary = root / "server"
    download(url, digest, root / "partial")
    local = group_address(hub, token, MESH_KEY)
    endpoint = ("[%s]" if local.version == 6 else "%s") % local
    (root / "partial").chmod(0o755)
    (root / "partial").rename(binary)
    opts = " --partitioned" if split == "1" else ""
    credential = wait = daemon = ""
    if not seed:
        ticket = root / "join"
        with os.fdopen(os.open(ticket, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as out:
            out.write(token)
        credential = f"LoadCredential=join:{ticket}"
        opts += " --join-file %d/join"
    if local in TAILNET:
        ready = root / "wait.py"
        ready.write_text(WAIT)
        ready.chmod(0o644)
        daemon = " tailscaled.service"
        wait = f"ExecStartPre=/usr/bin/python3 {ready} {local}"
    with unit.open("x") as out:
        out.write(f"""[Unit]
Description=Infinite game host
After=network-online.target{daemon}
Wants=network-online.target{daemon}
StartLimitIntervalSec=300
StartLimitBurst=4

[Service]
DynamicUser=yes
StateDirectory=infinite-worker
StateDirectoryMode=0700
WorkingDirectory=/var/lib/infinite-worker
{credential}
{wait}
ExecStart={binary} --data . --node {int(node)} --voter {endpoint}:9100 --pair-port 8911 --port 8910 --game-mbps {int(mbps)}{opts}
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
