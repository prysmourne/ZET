#!/usr/bin/env python3
"""Loopback WAN fixture for Zet's TCP pairing and fixed UDP media port."""

import argparse
import asyncio
from dataclasses import dataclass
import errno
import json
import sys
import threading


LOOPBACK = "127.0.0.1"


@dataclass(frozen=True)
class Profile:
    propagation_ms: int
    normal_kbps: int
    max_queue_ms: int
    congested_kbps: int = 0
    cycle_ms: int = 0
    start_ms: int = 0
    end_ms: int = 0
    # Each tuple is (start in ms, RTP packet count, extra delay in ms).
    # A zero extra delay drops the selected packets.
    disturbances: tuple = ()
    measure_after_warmup: bool = False
    markers_only: bool = False
    audio_only: bool = False
    stop_z1_ms: int | None = None
    video_only: bool = False


PROFILES = {
    "steady": Profile(4, 40000, 110),
    "fast": Profile(4, 100000, 55),
    "edge": Profile(4, 200000, 75, 12000, 40000, 4000, 17000, measure_after_warmup=True),
    "pair": Profile(4, 40000, 50, measure_after_warmup=True,
                    disturbances=tuple((1300 + n * 850, 2, 0) for n in range(15))),
    "blocked": Profile(3, 40000, 110, stop_z1_ms=-1),
    "cut": Profile(3, 40000, 110, stop_z1_ms=3000),
    "video-cut": Profile(3, 40000, 110, stop_z1_ms=3000, video_only=True),
    "audio": Profile(3, 40000, 110, measure_after_warmup=True, audio_only=True,
                     disturbances=tuple((1000 + n * 350, 1, 0) for n in range(32))),
    "congested": Profile(5, 6000, 150, 1250, 12000, 4000, 8000),
    "limited": Profile(3, 8000, 110, 5000, 32000, 3000, 24000),
    # Start after the first decoded frame; narrow the path, then reopen it.
    "transition": Profile(5, 40000, 110, 5000, 40000, 4000, 18000, measure_after_warmup=True),
    "recovery": Profile(
        3, 40000, 110,
        disturbances=((3000, 1, 30), (6000, 2, 0), (7000, 3, 0), (10000, 1, 30)),
    ),
    # Drop only the final RTP packet of ten pictures. Measure when a repeat
    # reaches this same point on the path, without syncing the peer clocks.
    "tail": Profile(3, 40000, 110, measure_after_warmup=True, markers_only=True,
                    disturbances=tuple((1500 + n * 1200, 1, 0) for n in range(10))),
    # Repeated isolated losses and short bursts on a 36 ms minimum RTT.
    # The RTP retransmission cannot make the native receiver's 16 ms deadline.
    "repair": Profile(18, 40000, 40, measure_after_warmup=True, disturbances=tuple(
        (ms, count, 0) for ms, count in
        ((1300, 1), (2500, 2), (4100, 1), (5200, 1), (6700, 2), (8100, 1),
         (9400, 1), (10700, 2), (11800, 1), (13100, 1))
    )),
}


class MediaLink(asyncio.DatagramProtocol):
    def __init__(self, host_port, profile):
        self.loop = asyncio.get_running_loop()
        self.host_port = host_port
        self.profile = profile
        self.client = None
        self.z1_client = None
        self.last_departure = 0.0
        self.timers = set()
        self.epoch = None
        self.clear_counters()

    def clear_counters(self):
        self.stats = {"outbound": 0, "dropped": 0, "injectedDrops": 0, "delayed": 0}
        self.markers = {}
        self.stats["z1Media"] = 0
        if self.profile is PROFILES["pair"]:
            self.after_last = False
            self.stats["wholePicturesDropped"] = 0
        if self.profile.markers_only:
            self.stats["markerRetryMs"] = []
        self.disturbance = 0
        self.affected = 0

    def begin(self):
        self.epoch = self.loop.time()
        self.clear_counters()

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, packet, source):
        if source[0] != LOOPBACK:
            return
        now = self.loop.time()
        departure = now
        # The authenticated Z1 header identifies packet classes only. Frame
        # numbers and payloads stay encrypted even in the fixture.
        kind = packet[3] if len(packet) >= 24 and packet.startswith(b"Z1\x01") else None
        elapsed = (now - self.epoch) * 1000 if self.epoch is not None else -1
        p = self.profile
        if (kind is not None and p.stop_z1_ms is not None and elapsed >= p.stop_z1_ms
                and (not p.video_only or kind in (6, 7, 8, 10, 14))):
            return
        if source[1] == self.host_port:
            destination = self.z1_client if kind is not None else self.client
            if destination is None:
                return
            if (p.stop_z1_ms is not None and 0 <= p.stop_z1_ms <= elapsed
                    and len(packet) >= 12 and packet[0] >> 6 == 2 and packet[1] & 127 in (96, 102)):
                self.stats.setdefault("fallbackVideoMs", elapsed - p.stop_z1_ms)
            self.stats["outbound"] += 1
            if kind in (6, 7):
                self.stats["z1Media"] += 1
            phase = elapsed % p.cycle_ms if elapsed >= 0 and p.cycle_ms else -1
            rate = p.congested_kbps if p.start_ms <= phase < p.end_ms else p.normal_kbps
            # Start the controlled loss comparison from a clean stream. An
            # initial IDR burst can otherwise enable protection during setup,
            # with the corresponding drops hidden by begin()'s counter reset.
            if not p.measure_after_warmup or self.epoch is not None:
                departure = max(now, self.last_departure) + len(packet) * 8 / (rate * 1000)
                if (departure - now) * 1000 > p.max_queue_ms:
                    self.stats["dropped"] += 1
                    return
                self.last_departure = departure
            if p.markers_only and self.markers:
                # This profile drops only one marker at a time. Z1 retries
                # carry a fresh nonce and an explicit resend tag.
                dropped = self.markers.pop("z1" if kind == 8 else packet[2:12], None)
                if dropped is not None:
                    self.stats["markerRetryMs"].append((now - dropped) * 1000)
            if self.disturbance < len(p.disturbances):
                start, count, delay = p.disturbances[self.disturbance]
                # The host offers AVC on 96 and HEVC on 102 (rtc/codecs.rs).
                # SRTP leaves the RTP version and payload type in the clear.
                rtp = len(packet) >= 12 and packet[0] >> 6 == 2
                video = kind in (6, 7) or (rtp and (packet[1] & 0x7f) in (96, 102))
                marker = kind == 7 or (rtp and packet[1] & 0x80)
                audio = kind == 11 or (rtp and (packet[1] & 0x7f) == 111)
                selected = audio if p.audio_only else video and (not p.markers_only or marker)
                if p is PROFILES["pair"]:
                    # Restrict drops to the first two originals. LAST as the
                    # second means an entire picture was lost, even though
                    # the fixture cannot inspect the encrypted frame number.
                    selected = bool(self.affected and kind in (6, 7)) or (self.after_last and kind == 6)
                    if kind in (6, 7):
                        self.after_last = kind == 7
                    if selected and self.affected and kind == 7:
                        self.stats["wholePicturesDropped"] += 1
                if elapsed >= start and selected:
                    self.affected += 1
                    if self.affected == count:
                        self.disturbance += 1
                        self.affected = 0
                    if not delay:
                        if p.markers_only:
                            self.markers["z1" if kind == 7 else packet[2:12]] = now
                        self.stats["injectedDrops"] += 1
                        self.stats["dropped"] += 1
                        return
                    departure += delay / 1000
                    self.stats["delayed"] += 1
        else:
            if kind is not None:
                if self.z1_client is None:
                    self.z1_client = source
                if source != self.z1_client:
                    return
            else:
                if self.client is None:
                    self.client = source
                if source != self.client:
                    return
            destination = (LOOPBACK, self.host_port)

        def forward():
            self.timers.remove(timer)
            self.transport.sendto(packet, destination)

        timer = self.loop.call_at(departure + self.profile.propagation_ms / 1000, forward)
        self.timers.add(timer)

    def close(self):
        for timer in self.timers:
            timer.cancel()
        self.timers.clear()
        self.transport.close()


async def copy_stream(reader, writer):
    while data := await reader.read(65536):
        writer.write(data)
        await writer.drain()
    writer.write_eof()


async def pair(client, client_socket, host_port):
    host_socket = None
    try:
        if client_socket.get_extra_info("peername")[0] != LOOPBACK:
            return
        host, host_socket = await asyncio.open_connection(LOOPBACK, host_port)
        await asyncio.gather(copy_stream(client, host_socket), copy_stream(host, client_socket))
    except OSError:
        # Either end can close between the read and the write.
        pass
    finally:
        if host_socket is not None:
            host_socket.close()
        client_socket.close()


def reply(value):
    print(json.dumps(value, separators=(",", ":")), flush=True)


def read_commands(loop, commands):
    # A console on Windows cannot join a socket selector. A daemon blocked on
    # raw stdin can also exit immediately on Ctrl+C while the queue is empty.
    with open(sys.stdin.fileno(), "rb", buffering=0, closefd=False) as source:
        for line in source:
            command = line.strip()
            loop.call_soon_threadsafe(commands.put_nowait, command)
            if command == b"stop":
                return
        loop.call_soon_threadsafe(commands.put_nowait, None)


async def run(args):
    async def connect(client, sock):
        await pair(client, sock, args.host_port)

    loop = asyncio.get_running_loop()
    # TCP and UDP have independent ephemeral port spaces. A TCP port chosen
    # by the OS can already belong to a UDP socket on this machine.
    for attempt in range(8):
        server = await asyncio.start_server(connect, LOOPBACK, args.port)
        port = server.sockets[0].getsockname()[1]
        try:
            if port == args.host_port:
                raise OSError(errno.EADDRINUSE, "The link and host must use different ports.")
            _, link = await loop.create_datagram_endpoint(
                lambda: MediaLink(args.host_port, PROFILES[args.profile]),
                local_addr=(LOOPBACK, port),
            )
            break
        except OSError as error:
            server.close()
            await server.wait_closed()
            if args.port or error.errno != errno.EADDRINUSE or attempt == 7:
                raise
    async with server:
        try:
            commands = asyncio.Queue()
            threading.Thread(target=read_commands, args=(loop, commands), daemon=True).start()
            reply({"port": port})
            while (command := await commands.get()) is not None:
                if command == b"begin":
                    link.begin()
                elif command not in (b"stats", b"stop"):
                    reply({"error": "Use begin, stats or stop."})
                    continue
                reply(link.stats)
                if command == b"stop":
                    break
        finally:
            link.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description=__doc__,
        epilog="Reads begin, stats or stop on stdin. Replies with one JSON object per line.",
    )
    parser.add_argument("--host-port", type=int, required=True, help="Zet TCP/UDP port")
    parser.add_argument("--port", type=int, default=0, help="local proxy port (0 allocates one)")
    parser.add_argument("--profile", choices=PROFILES, default="congested")
    args = parser.parse_args()
    if not 1 <= args.host_port <= 65535 or not 0 <= args.port <= 65535:
        parser.error("Choose valid TCP/UDP port numbers.")
    try:
        asyncio.run(run(args))
    except (OSError, ValueError) as error:
        parser.exit(1, f"{error}\n")
    except KeyboardInterrupt:
        pass
