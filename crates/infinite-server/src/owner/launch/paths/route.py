"""Read-only local path hints. Never print addresses, hostnames or identifiers."""
import json
import subprocess
import sys


def routes(status, addresses):
    by_ip = {}
    for peer in (status.get("Peer") or {}).values():
        if peer.get("Active") is not True or peer.get("Online") is False:
            continue
        kind = "D" if peer.get("CurAddr") else "P" if peer.get("PeerRelay") else "R" if peer.get("Relay") else "?"
        for ip in peer.get("TailscaleIPs") or []:
            by_ip[ip] = kind
    return "".join(by_ip.get(ip, "?") for ip in addresses)


if __name__ == "__main__":
    data = subprocess.check_output(["/usr/bin/tailscale", "status", "--json"], timeout=3)
    sys.stdout.write(routes(json.loads(data), sys.argv[1:]))
