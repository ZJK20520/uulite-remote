"""Windows integration check for direct-only EasyTier routing, entirely on loopback.

Run with python tools/test-direct-only.py [path-to-EasyTier-directory].
Requires the bundled v2.6.4 Windows executables. Does not contact a public node.
"""
import json
from pathlib import Path
import re
import socket
import subprocess
import sys
import time
import uuid

ROOT = Path(__file__).resolve().parent.parent
BIN = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else ROOT / "dist-v3"
CLIENT = (ROOT / "crates/app/src/et.rs").read_text(encoding="utf-8")
FLAGS = re.findall(r'"([^"]+)"', CLIENT.split("const DIRECT_ONLY_ARGS:", 1)[1].split("];", 1)[0])
COORD = ["--relay-network-whitelist", "--relay-all-peer-rpc", "true"]


def free_port(kind=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, kind) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def check(proto):
    secret = uuid.uuid4().hex
    room = "uu-test-" + secret[:10]
    ports = [free_port() for _ in range(3)]
    rpc = [free_port() for _ in range(3)]
    forward = free_port(socket.SOCK_DGRAM)
    procs = []
    local = "127.0.0.1"

    def start(i, extra):
        args = [
            str(BIN / "easytier-core.exe"),
            "--network-name", ("coord-" if not i else "") + room,
            "--network-secret", secret, "--hostname", f"local{i}",
            "--no-tun", "--use-smoltcp", "--stun-servers", "--stun-servers-v6",
            "--disable-upnp", "true", "--disable-ipv6", "true",
            "-l", f"tcp://{local}:{ports[i]}", "-l", f"udp://{local}:{ports[i]}",
            "--rpc-portal", f"{local}:{rpc[i]}",
        ]
        procs.append(subprocess.Popen(
            args + extra, creationflags=subprocess.CREATE_NO_WINDOW,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ))

    def peer():
        reply = subprocess.run(
            [str(BIN / "easytier-cli.exe"), "-p", f"{local}:{rpc[1]}", "-v", "peer"],
            capture_output=True, timeout=3,
        )
        if reply.returncode:
            return None
        for entry in json.loads(reply.stdout):
            if (entry.get("route") or {}).get("hostname") == "local2":
                return entry
        return None

    def delivered():
        nonce = uuid.uuid4().bytes
        src.sendto(nonce, (local, forward))
        try:
            return dst.recv(128) == nonce
        except socket.timeout:
            return False

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as src, \
            socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as dst:
        dst.bind((local, 0))
        dst.settimeout(0.25)
        try:
            start(0, COORD)
            time.sleep(0.4)
            for i in (1, 2):
                flags = [*FLAGS, "--ipv4", f"10.200.91.{i}", "--peers", f"tcp://{local}:{ports[0]}"]
                if i == 1:
                    flags.extend(["--port-forward", f"udp://{local}:{forward}/10.200.91.2:{dst.getsockname()[1]}"])
                elif proto:
                    # Make a known one-hop route, independent of local NAT characteristics.
                    flags.extend(["--peers", f"{proto}://{local}:{ports[1]}"])
                start(i, flags)
            for _ in range(30):
                time.sleep(0.3)
                if any(p.poll() is not None for p in procs):
                    raise RuntimeError("local EasyTier process exited")
                entry = peer()
                if not entry:
                    continue
                conns = (entry.get("peer") or {}).get("conns", [])
                transports = {c["tunnel"]["tunnel_type"] for c in conns if not c.get("is_closed")}
                cost = entry["route"]["cost"]
                if proto is None and cost > 1 and not transports:
                    if any(delivered() for _ in range(8)):
                        raise AssertionError("payload forwarded without a direct route")
                    print("PASS: visible through coordinator, payload blocked")
                    return
                if proto in transports and cost == 1 and delivered():
                    procs[0].terminate()
                    procs[0].wait(timeout=5)
                    time.sleep(0.5)
                    if not delivered():
                        raise AssertionError("lost direct route when coordinator stopped")
                    print(f"PASS: {proto} direct traffic continues without coordinator")
                    return
            raise AssertionError(f"expected route did not appear: {proto}")
        finally:
            for p in procs:
                if p.poll() is None:
                    p.kill()
                p.wait(timeout=5)


if __name__ == "__main__":
    for mode in (None, "udp", "tcp"):
        check(mode)
