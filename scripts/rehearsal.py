#!/usr/bin/env python3
"""A dress rehearsal of the network on one computer.

Runs many real nodes, each in a home of its own: a separate network whose line
to the others has the delay and the speed of a home connection. Some homes mine,
and some pay without end, so that blocks are full. A last program watches when
each node has each block.

This needs Linux and root, and changes nothing outside of its own networks:

    cargo build --release -p zero1-miner -p zero1-node --bins --examples
    sudo python3 scripts/rehearsal.py --minutes 120 --folder /tmp/rehearsal

The internet between the homes is this program. Each home sends its packets here.
They wait for their turn on the line of the sender, travel, and wait for their
turn on the line of the receiver. A line that has too much to do drops packets,
as real ones do.
"""

import argparse
import contextlib
import fcntl
import heapq
import json
import os
import random
import selectors
import shutil
import signal
import socket
import statistics
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

PROGRAMS = Path(__file__).resolve().parent.parent / "target/release"
PORT = 10101
MTU = 1500
# How long packets wait at most for their turn on a line, in seconds.
MAX_QUEUE = 0.25
# Where homes are, and the delay in one direction between two places in seconds.
# Two homes in the same place have a delay too.
PLACES = ["America", "Europe", "Asia"]
DELAYS = {
    ("America", "America"): 0.025,
    ("Europe", "Europe"): 0.015,
    ("Asia", "Asia"): 0.035,
    ("America", "Europe"): 0.050,
    ("America", "Asia"): 0.085,
    ("Europe", "Asia"): 0.110,
}
# So many blocks are mined before the measurement, because rewards can only be
# spent after 1,000.
BLOCKS_BEFORE = 1_100
# The network started this long ago. Mining gets easier the longer it lags behind
# its schedule, and here the few slow miners find about one block per second.
START_SECONDS_AGO = 1_600


def delay(a, b):
    return DELAYS.get((a, b)) or DELAYS[(b, a)]


class Home:
    """A network with one way out, which is a file that packets are read from."""

    def __init__(self, number, place, up, down):
        self.number, self.place = number, place
        self.name = f"home{number}"
        # Each in another part of the internet, as nodes see it.
        self.address = f"20.{number + 1}.0.1"
        # In bytes per second. The lines are free from this time on.
        self.up, self.down = up * 125_000, down * 125_000
        self.up_free = self.down_free = 0.0
        self.sent = self.received = self.dropped = 0
        self.programs = {}
        self.is_watched = True
        run("ip", "netns", "add", self.name)
        self.space = os.open(f"/run/netns/{self.name}", os.O_RDONLY)
        with self:
            self.line = os.open("/dev/net/tun", os.O_RDWR | os.O_NONBLOCK)
            # A plain line for IP packets, without extra headers.
            fcntl.ioctl(self.line, 0x400454CA, struct.pack("16sH", b"line", 0x1001))
        for command in (
            f"addr add {self.address}/32 dev line",
            f"link set line mtu {MTU} up",
            "link set lo up",
            "route add default dev line",
        ):
            run("ip", "-n", self.name, *command.split())

    def __enter__(self):
        """Lets this thread do things inside the home."""
        os.setns(self.space, os.CLONE_NEWNET)

    def __exit__(self, *_):
        os.setns(OUTSIDE, os.CLONE_NEWNET)

    def start(self, name, *command, log):
        command = ["ip", "netns", "exec", self.name, *map(str, command)]
        with open(log, "ab") as log:
            self.programs[name] = subprocess.Popen(command, stdout=log, stderr=log)


OUTSIDE = os.open("/proc/self/ns/net", os.O_RDONLY) if sys.platform == "linux" else None


def run(*command):
    subprocess.run(command, check=True)


# How late the internet below was with what it had to do, in seconds.
LATE = []


def carry_packets(homes, stop):
    """The internet between the homes."""
    by_address = {socket.inet_aton(home.address): home for home in homes}
    # What happens next: when, a number that keeps the order, what, and to which
    # packet for which home.
    events, count = [], 0
    selector = selectors.DefaultSelector()
    for home in homes:
        selector.register(home.line, selectors.EVENT_READ, home)
    while not stop.is_set():
        now = time.monotonic()
        # Once this is long, the results say more about this computer than about
        # the network.
        if events:
            LATE.append(max(0.0, now - events[0][0]))
        while events and events[0][0] <= now:
            moment, _, has_arrived, home, packet = heapq.heappop(events)
            if has_arrived:
                try:
                    os.write(home.line, packet)
                except OSError:
                    home.dropped += 1
                continue
            # The line of the receiver can only be planned now. Packets from
            # nearby may have overtaken this one.
            begin = max(moment, home.down_free)
            if begin - moment > MAX_QUEUE:
                home.dropped += 1
                continue
            home.down_free = begin + len(packet) / home.down
            home.received += len(packet)
            count += 1
            heapq.heappush(events, (home.down_free, count, True, home, packet))
        left = events[0][0] - now if events else 0.1
        for key, _ in selector.select(max(0.0, min(left, 0.1))):
            sender = key.data
            for _ in range(32):
                try:
                    packet = os.read(sender.line, 65_536)
                except BlockingIOError:
                    break
                now = time.monotonic()
                home = by_address.get(packet[16:20])
                if home is None or packet[0] >> 4 != 4:
                    continue
                begin = max(now, sender.up_free)
                if begin - now > MAX_QUEUE:
                    sender.dropped += 1
                    continue
                sender.up_free = begin + len(packet) / sender.up
                sender.sent += len(packet)
                arrival = sender.up_free + delay(sender.place, home.place)
                count += 1
                heapq.heappush(events, (arrival, count, False, home, packet))


def ask_status(home, folder):
    """What the node in this home says about itself, or nothing."""
    try:
        control = json.loads((folder / "control.json").read_text())
        with home:
            line = socket.create_connection(("127.0.0.1", control["port"]), timeout=10)
        with line:
            request = {"secret": control["secret"], "method": "status"}
            line.sendall(json.dumps(request).encode() + b"\n")
            return json.loads(line.makefile().readline())["ok"]
    except (OSError, ValueError, KeyError):
        return None


def use_of(process):
    """Seconds of processor time, and megabytes of memory."""
    try:
        fields = Path(f"/proc/{process.pid}/stat").read_text().rsplit(")", 1)[1].split()
        ticks = int(fields[11]) + int(fields[12])
        memory = int(fields[21]) * os.sysconf("SC_PAGE_SIZE")
        return ticks / os.sysconf("SC_CLK_TCK"), memory / 1e6
    except (OSError, IndexError):
        return 0.0, 0.0


def percentile(values, percent):
    values = sorted(values)
    return values[min(len(values) - 1, len(values) * percent // 100)] if values else None


def summarize(folder, homes, since_ms, until_ms, away):
    """Says what the watcher and the nodes saw between two moments. `away` says
    which node was gone, from when to when."""
    first, delays, payments, wide, counts = {}, [], 0, 0, []
    seen = {}
    for line in (folder / "watch.log").read_text().splitlines():
        words = line.split()
        if len(words) != 5 or not since_ms <= int(words[0]) < until_ms:
            continue
        moment, node, block = int(words[0]), int(words[1]), words[2]
        if block not in first:
            first[block] = moment
            payments += int(words[3])
            counts.append(int(words[3]))
            wide += int(words[4]) > 1
        seen.setdefault(block, {}).setdefault(node, moment - first[block])
    # The last ones may still have been on their way.
    done = {b: s for b, s in seen.items() if first[b] < until_ms - 30_000}
    # Nodes do not announce blocks that they fetch while catching up.
    slowest, fetched = [], 0
    for block, nodes in done.items():
        # The watcher does not see the others.
        expected = {home.number for home in homes if home.is_watched}
        if away and away[1] - 60_000 <= first[block] < away[2]:
            expected.discard(away[0])
        fetched += len(expected - nodes.keys())
        found = [nodes[number] for number in expected & nodes.keys()]
        delays += found
        slowest.append(max(found, default=0))
    settled = []
    for path in folder.glob("fill*.log"):
        for line in path.read_text().splitlines():
            words = line.split()
            if len(words) == 3 and words[1] == "settled" and since_ms <= int(words[0]) < until_ms:
                settled.append(int(words[2]))
    seconds = (until_ms - since_ms) / 1_000
    samples = [json.loads(line) for line in (folder / "samples.jsonl").read_text().splitlines()]
    samples = [sample for sample in samples if since_ms <= sample["time_ms"] <= until_ms]
    result = {
        "minutes": round(seconds / 60, 1),
        "blocks": len(first),
        "blocks_per_second": round(len(first) / seconds, 3),
        "payments_per_second": round(payments / seconds, 1),
        "payments_per_block_median": statistics.median(counts) if counts else None,
        "blocks_with_several_parents_percent": round(100 * wide / max(1, len(first)), 1),
        "fetched_later_percent": round(100 * fetched / max(1, len(delays) + fetched), 2),
        "ms_until_a_node_has_a_block": {p: percentile(delays, p) for p in (50, 90, 99)},
        "ms_until_all_nodes_have_a_block": {p: percentile(slowest, p) for p in (50, 90, 99, 100)},
        "ms_until_a_payment_takes_effect": {p: percentile(settled, p) for p in (50, 90, 99)},
    }
    if len(samples) > 1:
        a, b = samples[0], samples[-1]
        time_ms = b["time_ms"] - a["time_ms"]
        result["homes"] = [
            {
                "place": home.place,
                "connections": y["connections"],
                "direct": y["direct"],
                "up_mbit": round((y["sent"] - x["sent"]) * 8 / time_ms / 1_000, 2),
                "of_up_mbit": home.up / 125_000,
                "down_mbit": round((y["received"] - x["received"]) * 8 / time_ms / 1_000, 2),
                "dropped_packets": y["dropped"] - x["dropped"],
                "processor_percent": round((y["seconds"] - x["seconds"]) * 100_000 / time_ms, 1),
                "memory_mb": round(max(s["homes"][home.number]["memory"] for s in samples)),
                "disk_mb": round(y["disk"]),
            }
            for home, x, y in zip(homes, a["homes"], b["homes"])
        ]
    return result


def sample(folder, homes):
    """Writes down how all nodes are."""
    rows = []
    for home in homes:
        place = folder / home.name
        status = ask_status(home, place) or {}
        seconds, memory = use_of(home.programs["node"])
        file = place / "chain.redb"
        rows.append(
            {
                "blocks": status.get("blocks"),
                "tip": status.get("tip"),
                "caught_up": status.get("caught_up"),
                "connections": len(status.get("peers", [])),
                "direct": sum(peer["is_direct"] for peer in status.get("peers", [])),
                "waiting": status.get("waiting_payments"),
                "sent": home.sent,
                "received": home.received,
                "dropped": home.dropped,
                "seconds": seconds,
                "memory": memory,
                "disk": file.stat().st_blocks * 512 / 1e6 if file.exists() else 0,
            }
        )
    late = sorted(LATE) or [0.0]
    LATE.clear()
    row = {"time_ms": int(time.time() * 1_000), "homes": rows}
    row["late_ms"] = [round(1_000 * late[len(late) * part // 100], 1) for part in (50, 99)]
    row["pressure"] = {}
    for kind in ("cpu", "io", "memory"):
        # The part of the time in which something had to wait.
        with contextlib.suppress(OSError, ValueError, IndexError):
            words = Path(f"/proc/pressure/{kind}").read_text().split()
            row["pressure"][kind] = float(words[1].partition("=")[2])
    with open(folder / "samples.jsonl", "a") as file:
        file.write(json.dumps(row) + "\n")
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--folder", type=Path, required=True, help="where to keep all files")
    parser.add_argument("--minutes", type=float, default=60, help="how long to measure")
    parser.add_argument("--homes", type=int, default=10)
    parser.add_argument("--miners", type=int, help="how many homes mine and pay, by default all")
    parser.add_argument("--volunteers", type=int, help="how many homes take calls, by default all")
    parser.add_argument("--direct", choices=["yes", "no"], default="yes", help="whether the others connect to each other")
    parser.add_argument("--rate", type=float, default=150, help="payments per second")
    parser.add_argument("--up", type=float, default=25, help="upload of a home in Mbit/s")
    parser.add_argument("--down", type=float, default=50, help="download of a home in Mbit/s")
    parser.add_argument("--slow", type=int, default=1, help="how many homes upload at 10 Mbit/s")
    parser.add_argument("--restart", type=float, default=0.5, help="when to stop one node for two minutes, as a part of the time")
    options = parser.parse_args()
    folder, count = options.folder, options.homes
    miners = options.miners or count
    if folder.exists():
        shutil.rmtree(folder)
    folder.mkdir(parents=True)
    random.seed(1)

    # So that everything is cleaned up when someone stops this.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))
    homes, stop, helpers = [], threading.Event(), []
    try:
        for number in range(count):
            up = 10 if number >= count - options.slow else options.up
            homes.append(Home(number, PLACES[number % len(PLACES)], up, options.down))
        # The watcher is close to everyone and has all the bandwidth.
        watcher = Home(200, "America", 10_000, 10_000)
        everyone = [*homes, watcher]
        net = threading.Thread(target=carry_packets, args=(everyone, stop))
        net.start()
        helpers.append(net)

        start_ms = int(time.time() * 1_000) - START_SECONDS_AGO * 1_000
        part = PROGRAMS / "examples/rehearsal"

        def start_node(home):
            others = [other for other in volunteers if other is not home]
            others = random.sample(others, min(2, len(others)))
            others = [f"{other.address}:{PORT}" for other in others]
            place = folder / home.name
            listen = f"0.0.0.0:{PORT}" if home in volunteers else "none"
            log = folder / f"node{home.number}.log"
            command = [part, "node", place, start_ms, listen, options.direct, *others]
            home.start("node", *command, log=log)

        volunteers = homes[: options.volunteers or count]
        for home in homes:
            if home not in volunteers:
                home.is_watched = False
                # Like a router at home, it lets in only answers.
                rule = "INPUT -i line -m conntrack --ctstate NEW -j DROP"
                run("ip", "netns", "exec", home.name, "iptables", "-A", *rule.split())
            start_node(home)
        # It can call only these.
        nodes = [f"{home.address}:{PORT}" for home in volunteers]
        watcher.start("watch", part, "watch", start_ms, *nodes, log=folder / "watch.log")
        time.sleep(5)
        for home in homes[: miners]:
            seed = home.number + 1
            address = subprocess.check_output([part, "address", str(seed)], text=True).strip()
            place = folder / home.name
            miner = ["nice", "-n", "19", PROGRAMS / "zero1-miner", "--light", "--threads", 1]
            miner += ["--alone", "--node", place, "--address", address]
            home.start("miner", *miner, log=folder / f"miner{home.number}.log")
            rate, coins = options.rate / miners, 2_000 // miners
            fill = [part, "fill", place, seed, rate, coins]
            home.start("fill", *fill, log=folder / f"fill{home.number}.log")

        def alive():
            for home in homes:
                for name, program in home.programs.items():
                    assert program.poll() is None, f"{name} of {home.name} has ended"

        def show(rows):
            blocks = [row["blocks"] for row in rows]
            waiting = [row["waiting"] for row in rows]
            print(time.strftime("%H:%M:%S"), "blocks", blocks, "waiting", waiting, flush=True)

        # Until all rewards needed are there and blocks are full.
        full = 0
        while full < 3:
            time.sleep(10)
            alive()
            rows = sample(folder, homes)
            show(rows)
            enough = all((row["blocks"] or 0) >= BLOCKS_BEFORE for row in rows)
            full = full + 1 if enough and all((r["waiting"] or 0) >= 130 for r in rows) else 0
        print("Blocks are full. The measurement begins.", flush=True)
        begin = time.time()
        end = begin + options.minutes * 60
        guest = homes[count // 2] if options.restart > 0 else None
        # When it was away, for which nobody can expect it to be fast.
        away = None
        while time.time() < end:
            time.sleep(30)
            alive()
            show(sample(folder, homes))
            if guest and time.time() > begin + options.restart * options.minutes * 60:
                away = [guest.number, int(time.time() * 1_000), None]
                print(f"Stopping the node of {guest.name} by force for two minutes", flush=True)
                guest.programs["node"].kill()
                guest.programs["node"].wait()
                time.sleep(120)
                start_node(guest)
                since = time.time()
                while not (ask_status(guest, folder / guest.name) or {}).get("caught_up"):
                    assert time.time() < since + 300, "it does not catch up"
                    time.sleep(0.5)
                print(f"It caught up in {time.time() - since:.0f} seconds", flush=True)
                away[2] = int(time.time() * 1_000)
                guest = None

        # Without new payments and blocks, all have to agree.
        summary = summarize(folder, homes, int(begin * 1_000), int(time.time() * 1_000), away)
        for home in homes[: miners]:
            for name in ("miner", "fill"):
                program = home.programs.pop(name)
                program.kill()
                program.wait()
        # Some may still have to catch up first.
        since = time.time()
        while True:
            time.sleep(5)
            tips = {row["tip"] for row in sample(folder, homes)}
            summary["all_agree"] = len(tips) == 1 and None not in tips
            if summary["all_agree"] or time.time() > since + 300:
                break
        summary["seconds_until_all_agree"] = round(time.time() - since)
        (folder / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        print(json.dumps(summary, indent=2))
        assert summary["all_agree"], "the nodes do not agree"
    finally:
        for home in [*homes, *([watcher] if "watcher" in locals() else [])]:
            for program in home.programs.values():
                program.kill()
                program.wait()
        stop.set()
        for helper in helpers:
            helper.join()
        for home in [*homes, *([watcher] if "watcher" in locals() else [])]:
            os.close(home.line)
            os.close(home.space)
            run("ip", "netns", "del", home.name)


if __name__ == "__main__":
    main()
