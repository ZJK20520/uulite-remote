"""UDP NAT3 x NAT3 loopback experiment with the bundled Windows EasyTier.

python tools/test-nat3.py [--rounds 3] [--rtt-ms 60] [--loss 2]
The clients are given a coordinator and local UDP STUN servers. A pair
of in-process UDP translators implements independent mappings and address-
and-port-dependent filtering. The coordinator never forwards test payloads.
"""
import argparse
from collections import Counter
from contextlib import ExitStack
from dataclasses import dataclass, field
import heapq
import itertools
import json
from pathlib import Path
import random
import re
import secrets
import selectors
import socket
import struct
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
LO = "127.0.0.1"
PUBLIC = ("127.80.1.1", "127.80.2.1")
COOKIE = b"\x21\x12\xa4\x42"
PORT_RESTRICTED = 5  # EasyTier 2.6.4 common.proto NatType
NOW = time.monotonic


@dataclass
class Mapping:
    side: int
    inside: tuple
    external: socket.socket
    allowed: set = field(default_factory=set)

    @property
    def public(self):
        return self.external.getsockname()


class PunchTimeout(RuntimeError):
    pass


class Lab:
    def __init__(self, args, stack, seed):
        self.args, self.stack = args, stack
        self.selector = stack.enter_context(selectors.DefaultSelector())
        self.entries = {}
        self.pending = []
        self.seq = itertools.count()
        self.stats = Counter()
        self.both_nat3 = False
        self.first_punch_s = None
        self.direct_s = None
        self.rng = random.Random(seed)
        self.children = []
        self.net = secrets.token_hex(8)
        self.secret = secrets.token_hex(16)
        self.replied = {}
        self.stun = [[], []]
        for side in (0, 1):
            for i in (1, 2, 3):
                s = self.udp(f"127.81.{side+1}.{i}")
                self.stun[side].append("%s:%d" % s.getsockname())
                self.selector.register(s, selectors.EVENT_READ, ("stun", side))

    def udp(self, ip=LO):
        s = self.stack.enter_context(socket.socket(socket.AF_INET, socket.SOCK_DGRAM))
        s.bind((ip, 0))
        s.setblocking(False)
        return s

    def mapping(self, side, inside):
        key = (side, inside)
        if key not in self.entries:
            if len(self.entries) >= 128:
                raise RuntimeError("模拟 UDP 映射数量超限")
            m = self.entries[key] = Mapping(side, inside, self.udp(PUBLIC[side]))
            self.selector.register(m.external, selectors.EVENT_READ, ("nat", m))
        return self.entries[key]

    def on_stun(self, side, s, source, data):
        if len(data) < 20 or data[:2] != b"\0\1" or data[4:8] != COOKIE:
            return
        m = self.mapping(side, source)
        m.allowed.add(s.getsockname())
        # A STUN CHANGE-REQUEST would return from an uncontacted IP/port.
        if len(data) >= 28 and data[20:24] == b"\x00\x03\x00\x04" and data[27] & 6:
            self.stats["stun_filtered"] += 1
            return
        # EasyTier 2.6.4 sends two binding requests in a burst. Model both
        # a rate-limited service and one answering every transaction.
        key = (source, s.getsockname())
        if self.args.stun == "limited" and NOW() - self.replied.get(key, -1) < 0.1:
            self.stats["limited"] += 1
            return
        self.replied[key] = NOW()
        ip, port = m.public
        mapped = struct.pack("!HHHH4s", 1, 8, 1, port, socket.inet_aton(ip))
        s.sendto(struct.pack("!HH", 0x101, len(mapped)) + data[4:20] + mapped, source)
        self.stats[f"stun_{side}"] += 1

    def on_udp(self, dest, source, data):
        if self.first_punch_s is None:
            self.first_punch_s = NOW() - self.started
        # The other peer's public endpoint is the only test destination.
        # This remains true for an outbound packet preceding the STUN exchange.
        origin = self.mapping(1 - dest.side, source)
        origin.allowed.add(dest.public)
        self.stats[f"out_{origin.side}"] += 1
        if self.args.block:
            self.stats["blocked"] += 1
            return
        if self.rng.random() < self.args.loss / 100:
            self.stats["lost"] += 1
            return
        due = NOW() + self.args.rtt_ms / 2000
        heapq.heappush(self.pending, (due, next(self.seq), origin, dest, data))

    def pump(self, seconds):
        until = NOW() + seconds
        while NOW() < until:
            if any(p.poll() is not None for p in self.children):
                raise RuntimeError("EasyTier 测试进程提前退出")
            while self.pending and self.pending[0][0] <= NOW():
                _, _, origin, dest, data = heapq.heappop(self.pending)
                if self.args.block or origin.public not in dest.allowed:
                    self.stats["filtered"] += 1
                    continue
                origin.external.sendto(data, dest.inside)
                self.stats[f"sent_{origin.side}"] += 1
            wake = min(until, self.pending[0][0]) if self.pending else until
            for key, _ in self.selector.select(max(0, wake - NOW())):
                s, (kind, obj) = key.fileobj, key.data
                try:
                    data, source = s.recvfrom(65535)
                except (BlockingIOError, ConnectionResetError):
                    continue
                if source[0] != LO:
                    raise RuntimeError(f"收到非预期来源的 UDP 包 {source}")
                if kind == "stun":
                    self.on_stun(obj, s, source, data)
                else:
                    self.on_udp(obj, source, data)

    @staticmethod
    def stop(p):
        if p.poll() is None:
            p.kill()
        p.wait(timeout=5)

    def start(self, node, flags):
        network = ("coord-" if node == 0 else "") + self.net
        folder = self.args.bin if node else (self.args.coord_bin or self.args.bin)
        cmd = [str(folder / "easytier-core.exe"),
               "--network-name", network, "--network-secret", self.secret,
               "--hostname", f"lab{node}", "--no-tun", "--use-smoltcp",
               "--rpc-portal", f"{LO}:{self.rpc[node]}", "--disable-ipv6", "true",
               "--disable-upnp", "true", "--stun-servers-v6", "--stun-servers"]
        if node:
            cmd.extend(self.stun[node-1])
            cmd.extend(["--multi-thread", "true", "--multi-thread-count", "4",
                        "--compression", "none"])
        cmd += flags
        p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW)
        self.children.append(p)
        self.stack.callback(self.stop, p)

    def peers(self, node):
        p = subprocess.run([str(self.args.bin / "easytier-cli.exe"),
                            "-p", f"{LO}:{self.rpc[node]}", "-v", "peer"],
                           creationflags=subprocess.CREATE_NO_WINDOW,
                           capture_output=True, timeout=3)
        for row in json.loads(p.stdout) if p.returncode == 0 else []:
            rt = row.get("route") or {}
            if rt.get("hostname") == f"lab{3-node}":
                stun = rt.get("stun_info") or {}
                conns = (row.get("peer") or {}).get("conns") or []
                paths = [(c["tunnel"]["tunnel_type"], c["tunnel"]["remote_addr"]["url"])
                         for c in conns if not c.get("is_closed")]
                return stun.get("udp_nat_type"), rt.get("cost"), paths
        return None, None, []

    def ports(self, kind, count):
        with ExitStack() as stack:
            ports = []
            for _ in range(count):
                s = stack.enter_context(socket.socket(socket.AF_INET, kind))
                s.bind((LO, 0))
                ports.append(s.getsockname()[1])
            return ports

    def check_routes(self, pair):
        for i, (_, cost, paths) in enumerate(pair):
            expected = {f"udp://{m.public[0]}:{m.public[1]}"
                        for m in self.entries.values() if m.side == 1-i}
            if cost != 1 or not paths or any(t != "udp" or addr not in expected
                                             for t, addr in paths):
                raise RuntimeError(f"节点 {'AB'[i]} 未走模拟 NAT 的 UDP 直连 {paths}")
        if not all(self.stats[f"sent_{i}"] for i in (0, 1)):
            raise RuntimeError("模拟 NAT 未观察到双向流量")

    def run(self):
        coord, *self.rpc = self.ports(socket.SOCK_STREAM, 4)
        app = [self.udp(), self.udp()]
        forward = self.ports(socket.SOCK_DGRAM, 2)
        self.start(0, ["-l", f"tcp://{LO}:{coord}", "--relay-network-whitelist",
                       "--relay-all-peer-rpc", "true"])
        self.pump(0.35)
        flags = self.args.flags
        start = self.started = NOW()
        for i in (0, 1):
            dst_port = app[1-i].getsockname()[1]
            self.start(i+1, [*flags, "--no-listener", "--ipv4", f"10.200.91.{i+1}",
                             "--peers", f"tcp://{LO}:{coord}", "--port-forward",
                             f"udp://{LO}:{forward[i]}/10.200.91.{2-i}:{dst_port}"])
        previous = None
        last_poll = 0
        elapsed = None
        ok = [False, False]
        token = [secrets.token_bytes(16), secrets.token_bytes(16)]
        deadline = start + self.args.timeout
        while NOW() < deadline:
            for i in (0, 1):
                try:
                    app[i].sendto(token[i], (LO, forward[i]))
                except ConnectionResetError:
                    # A Windows UDP socket can report ICMP from the previous
                    # probe while the local EasyTier port is still starting.
                    pass
            self.pump(0.15)
            for i in (0, 1):
                while True:
                    try:
                        if app[1-i].recv(64) == token[i]:
                            ok[i] = True
                    except (BlockingIOError, ConnectionResetError):
                        break
            if self.args.block and any(ok):
                raise RuntimeError("直连被封锁后仍有业务包送达")
            if elapsed is not None:
                if all(ok):
                    self.check_routes((self.peers(1), self.peers(2)))
                    return elapsed
                continue
            if NOW() - last_poll < 1 and not all(ok):
                continue
            last_poll = NOW()
            pair = self.peers(1), self.peers(2)
            nat3 = all(nat == PORT_RESTRICTED for nat, _, _ in pair)
            self.both_nat3 = nat3
            if pair != previous:
                for i, (nat, cost, paths) in enumerate(pair):
                    if previous and previous[i] == pair[i]:
                        continue
                    kind = "端口受限型 NAT3" if nat == PORT_RESTRICTED else f"类型 {nat or '待定'}"
                    route = ", ".join(addr for _, addr in paths) or "等待打洞"
                    info = f"{kind}  跳数 {cost}  {route}" if cost else "等待发现"
                    print(f"  {NOW()-start:5.2f}s  {'AB'[i]} 看到对端  {info}", flush=True)
                previous = pair
            if self.args.block:
                if any(cost == 1 or paths for _, cost, paths in pair):
                    raise RuntimeError("封锁期间出现了额外的直连路径")
            elif all(ok) and all(cost == 1 and paths for _, cost, paths in pair):
                self.check_routes(pair)
                # Traffic can be usable before the full STUN change-request
                # window ends. Keep the original acceptance test and its clock.
                if self.direct_s is None:
                    self.direct_s = NOW() - start
                    print(f"  {self.direct_s:.3f}s  双向数据和一跳 UDP 直连均已验证", flush=True)
                if not nat3:
                    continue
                elapsed = NOW() - start
                print("  双向数据已送达，关闭本轮协调节点并换新测试数据重试", flush=True)
                self.stop(self.children.pop(0))
                self.pump(0.5)
                ok = [False, False]
                token = [secrets.token_bytes(16), secrets.token_bytes(16)]
                deadline = NOW() + 5 + self.args.rtt_ms / 1000
        if elapsed is not None:
            raise RuntimeError("协调节点关闭后双向测试失败")
        if (self.args.block and previous
                and all(nat == PORT_RESTRICTED and cost and cost > 1 for nat, cost, _ in previous)
                and self.stats["blocked"] and self.stats["out_0"] and self.stats["out_1"]):
            return None
        raise PunchTimeout(f"{self.args.timeout:g} 秒内未验证预期路径，双向送达 {ok}")


def direct_flags():
    src = (ROOT / "crates/app/src/et.rs").read_text(encoding="utf-8")
    body = src.partition("const DIRECT_ONLY_ARGS:")[2].partition("];")[0]
    flags = re.findall(r'"([^"]+)"', body)
    if flags[flags.index("--p2p-only")+1] != "true":
        raise ValueError("客户端未启用纯直连")
    flags[flags.index("--disable-tcp-hole-punching")+1] = "true"
    return flags


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "dist-v3")
    parser.add_argument("--coord-bin", type=Path, help="单独指定协调节点版本，默认跟随客户端")
    parser.add_argument("--rounds", type=int, default=1, help="独立冷启动轮数")
    parser.add_argument("--timeout", type=float, default=30.0, help="每轮连接超时秒数")
    parser.add_argument("--rtt-ms", type=float, default=0, help="直连路径额外往返延迟，毫秒")
    parser.add_argument("--loss", type=float, default=0, help="直连路径每个 UDP 包的丢失概率，百分比")
    parser.add_argument("--block", action="store_true", help="封锁直连，检查业务包是否仍送达")
    parser.add_argument("--stun", choices=["limited", "all"], default="limited",
                        help="本机 UDP STUN 对突发绑定请求限频回复或逐个回复")
    args = parser.parse_args()
    if sys.platform != "win32":
        parser.error("需要 Windows 和项目附带的 EasyTier")
    if args.rounds < 1 or not 0 < args.timeout <= 600:
        parser.error("请指定正整数轮数和 0 到 600 秒之间的超时时间")
    if not 0 <= args.rtt_ms <= 5000 or not 0 <= args.loss <= 100:
        parser.error("额外 RTT 需在 0 到 5000 ms 之间，丢包率在 0 到 100 之间")
    for name in ["easytier-core.exe", "easytier-cli.exe"]:
        if not (args.bin / name).is_file():
            parser.error(f"缺少 {args.bin / name}，可使用 --bin 指定 EasyTier 所在文件夹")
    try:
        args.flags = direct_flags()
    except (OSError, ValueError, IndexError) as e:
        parser.error(f"无法读取客户端直连参数 {e}")
    passed = 0
    scenario = "封锁直连" if args.block else f"附加 RTT {args.rtt_ms:g} ms，丢包率 {args.loss:g}%"
    for n in range(args.rounds):
        print(f"第 {n+1}/{args.rounds} 轮  {scenario}，STUN {args.stun}", flush=True)
        with ExitStack() as stack:
            lab = Lab(args, stack, n)
            try:
                elapsed = lab.run()
                print("PASS", "封锁时仅能发现对端，业务包未送达" if elapsed is None
                      else f"双向直连 {lab.direct_s:.2f} 秒，含 NAT3 确认 {elapsed:.2f} 秒，关闭协调节点后仍可互通")
                passed += 1
            except (RuntimeError, OSError, ValueError, subprocess.SubprocessError) as e:
                print(f"FAIL {e}")
            finally:
                stats = lab.stats
                print(f"  直连 UDP 发出 A/B {stats['out_0']}/{stats['out_1']}，"
                      f"转交 {stats['sent_0']}/{stats['sent_1']}，"
                      f"入站过滤 {stats['filtered']}，模拟丢包 {stats['lost']}，封锁 {stats['blocked']}",
                      flush=True)
    print(f"通过 {passed}/{args.rounds} 轮")
    return int(passed != args.rounds)


if __name__ == "__main__":
    sys.exit(main())
