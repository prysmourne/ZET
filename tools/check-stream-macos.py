"""Exercise a release QA build on macOS using the hardware encoder and decoder."""
import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
import uuid
from contextlib import ExitStack
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
group = parser.add_mutually_exclusive_group()
parser.add_argument("--udp-video", action="store_true", help="negotiate the native Z1 media path with synthetic footage")
group.add_argument("--profile", choices=("steady","fast","edge","pair","recovery","congested","limited","repair","transition","tail","audio","blocked","cut","video-cut"), help="shape the loopback UDP media path")
group.add_argument("--client-042", type=Path, help="also usable with the archived 0.4.2 QA client binary")
group.add_argument("--two-streams", action="store_true", help="pair two local synthetic hosts, record both streams, then disconnect them independently")
parser.add_argument("--output", type=Path, required=True)
parser.add_argument("--binary", type=Path, help="use an existing release QA executable for a paired comparison")
source = parser.add_mutually_exclusive_group()
source.add_argument("--synthetic", action="store_true", help="feed generated NV12 to VideoToolbox; also works with a locked display")
source.add_argument("--synthetic-motion", metavar="WIDTHxHEIGHT",
                    help="set synthetic source dimensions and generate detailed NV12 motion at the negotiated size (24 s on a clean link)")
source.add_argument("--motion", action="store_true", help="capture a detailed moving test pattern to exercise the encoder bitrate")
parser.add_argument("--resolution", metavar="host|WIDTHxHEIGHT", default="1920x1080",
                    help="request a stream size in the client's ordinary signaling answer")
parser.add_argument("--bitrate", metavar="auto|MBPS", default="8",
                    help="select Auto or a fixed host bitrate preset in Mbit/s (default: 8)")
parser.add_argument("--fps", type=int, default=60, help="frame rate requested on both ends (default: 60)")
parser.add_argument("--codec", choices=("h264", "h265"), default="h264", help="video codec explicitly requested by this viewer")
parser.add_argument("--viewport", metavar="WIDTHxHEIGHT", help="set the QA player content size in backing pixels")
parser.add_argument("--no-vsync", action="store_true", help="disable display synchronization on the QA viewer")
parser.add_argument("--frame-generation", action="store_true", help="enable low-latency frame interpolation in the macOS viewer")
parser.add_argument("--metalfx", action="store_true", help="enable MetalFX Spatial when the playback viewport exceeds the incoming frame")
parser.add_argument("--audio", action="store_true", help="send a synthetic stereo Opus tone to an isolated test output")
parser.add_argument("--no-video-repair", action="store_true", help="run the same link with video repair feedback disabled")
parser.add_argument("--quality", action="store_true", help="compare decoded NV12 with the panning reference, separately from latency tests")
args = parser.parse_args()
if args.quality and (not args.synthetic_motion or args.client_042 or args.two_streams):
    parser.error("--quality requires one synthetic motion stream")
if args.udp_video and (not (args.synthetic_motion or args.synthetic or args.two_streams) or args.client_042):
    parser.error("--udp-video requires a current synthetic fixture")
if args.profile in ("blocked", "cut", "video-cut") and not args.udp_video:
    parser.error("The fallback profiles require --udp-video")
if args.profile == "pair" and not args.udp_video:
    parser.error("The pair profile requires --udp-video")
if args.profile == "audio" and not args.audio:
    parser.error("The audio loss profile requires --audio")
if not 30 <= args.fps <= 240:
    parser.error("--fps expects a frame rate from 30 to 240")
try:
    bitrate = None if args.bitrate.lower() == "auto" else int(args.bitrate)
    if bitrate is not None and not 1 <= bitrate <= 255:
        raise ValueError
except ValueError:
    parser.error("--bitrate expects auto or a positive host bitrate preset in Mbit/s")
def dimensions(value):
    try:
        width, height = map(int, value.lower().split("x"))
        if min(width, height) < 2 or max(width, height) > 2**32 - 1:
            raise ValueError
    except ValueError:
        parser.error(f"invalid pixel size {value!r}; expected WIDTHxHEIGHT such as 1280x800")
    return {"width": width, "height": height}

viewport = dimensions(args.viewport) if args.viewport else None
requested = "host" if args.resolution == "host" else {"fit": dimensions(args.resolution)}
motion_size = dimensions(args.synthetic_motion) if args.synthetic_motion else None
if (args.client_042 or args.two_streams) and (args.codec != "h264" or args.metalfx or args.frame_generation or viewport):
    parser.error("--codec, --metalfx, --frame-generation and --viewport select a mode for the current single-stream client")
if args.client_042 and args.resolution != "1920x1080":
    parser.error("the archived client has no resolution preference")
binary = args.binary.resolve() if args.binary else ROOT / "target/native-qa/release/zet"
if not args.binary:
    subprocess.run(["cargo", "build", "--locked", "--release", "--features", "qa",
                    "--target-dir", "target/native-qa"], cwd=ROOT, check=True)
args.output.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory(prefix="nuvion-scene-") as tmp, ExitStack() as children:
    work = Path(tmp)
    scene = str(uuid.uuid4())

    def child(cmd, **kw):
        p = subprocess.Popen(cmd, **kw)

        def stop():
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()
        children.callback(stop)
        return p

    env = dict(os.environ, NUVION_QA_DIR=tmp, ZET_DATA_DIR=str(work / "settings"),
               ZET_QA_RESOLUTION=json.dumps(requested), ZET_QA_BITRATE=json.dumps(bitrate),
               ZET_QA_FPS=str(args.fps))
    env["ZET_QA_CODEC"] = args.codec
    if viewport:
        env.update(ZET_QA_VIEW_WIDTH=str(viewport["width"]), ZET_QA_VIEW_HEIGHT=str(viewport["height"]))
    if args.udp_video:
        env["ZET_QA_UDP_VIDEO"] = "1"
    else:
        env.pop("ZET_QA_UDP_VIDEO", None)
    if args.quality:
        env["ZET_QA_MEASURE_PSNR"] = "1"
    else:
        env.pop("ZET_QA_MEASURE_PSNR", None)
    if args.no_vsync:
        env["ZET_QA_NO_VSYNC"] = "1"
    if args.frame_generation:
        env["ZET_QA_FRAME_GENERATION"] = "1"
    if args.metalfx:
        env["ZET_QA_METALFX"] = "1"
    if args.audio:
        env["ZET_QA_AUDIO_TONE"] = "1"
    if args.no_video_repair:
        env["ZET_QA_NO_VIDEO_REPAIR"] = "1"
    if args.two_streams:
        env["ZET_QA_TWO_CLIENTS"] = "1"
    elif motion_size:
        env["ZET_QA_MOTION_SIZE"] = json.dumps(motion_size)
    elif args.synthetic:
        env["NUVION_QA_PIXELS"] = "1"
    else:
        subprocess.run(["xcrun", "swiftc", "-O", ROOT / "tools/test-scene.swift", "-o", work / "scene"], check=True)
        command = [work / "scene", f"Nuvion-test-{scene}"]
        if args.motion:
            command.append("--motion")
        picture = child(command)
        time.sleep(1)
        env.update(NUVION_QA_SCENE=scene, NUVION_QA_PID=str(picture.pid))
    if args.client_042:
        env["NUVION_QA_EXTERNAL_PLAY"] = "1"
    if args.profile:
        env["NUVION_QA_LINK"] = args.profile
    app = child([binary], env=env)
    link = None
    if args.profile:
        until = time.monotonic() + 30
        while not (work / "host.port").exists() and app.poll() is None and time.monotonic() < until:
            time.sleep(0.05)
        if (work / "host.port").is_file():
            port = int((work / "host.port").read_text())
            link = child([sys.executable, ROOT / "tools/wan-link.py", "--host-port", str(port),
                          "--profile", args.profile], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
            port = json.loads(link.stdout.readline())["port"]
            (work / "proxy.tmp").write_text(str(port))
            (work / "proxy.tmp").replace(work / "proxy.port")
            while not (work / "measure").exists() and app.poll() is None and time.monotonic() < until:
                time.sleep(0.05)
            if (work / "measure").exists():
                link.stdin.write("begin\n")
                link.stdin.flush()
                json.loads(link.stdout.readline())
    if args.client_042:
        until = time.monotonic() + 35
        while not (work / "request.json").exists() and app.poll() is None and time.monotonic() < until:
            time.sleep(0.1)
        if (work / "request.json").exists():
            child([args.client_042], env=env)
    app.wait(timeout=75)
    result = json.loads((work / "result.json").read_text())
    if link:
        link.stdin.write("stats\n")
        link.stdin.flush()
        result["link"] = json.loads(link.stdout.readline())
    for log in (*work.glob("zet-*.json"), *work.glob("nuvion-*.json")):
        (args.output / log.name).write_bytes(log.read_bytes())
    if "error" in result:
        (args.output / "result.json").write_text(json.dumps(result, ensure_ascii=False, indent=2))
        raise SystemExit(result["error"])
    (args.output / "result.json").write_text(json.dumps(result, ensure_ascii=False, indent=2))
    if args.quality and not result.get("quality", {}).get("samples"):
        raise SystemExit("Missing decoded quality samples")
    if args.two_streams and result.get("transport") != ("Z1" if args.udp_video else "WebRTC"):
        raise SystemExit("Unexpected transport for concurrent viewers")
    if args.udp_video and not args.two_streams:
        fallback = args.profile in ("blocked", "cut", "video-cut")
        expected = "WebRTC" if fallback else "Z1"
        if result.get("delivery", {}).get("path") != expected or result["client"].get("transport") != expected:
            raise SystemExit(f"The receiver did not use {expected} as expected")
        if result["host"].get("transport") != expected:
            raise SystemExit(f"The sender did not use {expected} as expected")
        if args.profile in ("cut", "video-cut") and not result["link"]["z1Media"]:
            raise SystemExit("No Z1 media before fallback")
        if args.profile in ("cut", "video-cut") and "fallbackVideoMs" not in result["link"]:
            raise SystemExit("No WebRTC video after Z1 was cut")
        if args.profile == "audio" and result["client"].get("z1AudioRecovered", 0) < 32:
            raise SystemExit("Not all isolated audio losses were repaired")
    if args.profile == "audio" and result["link"]["injectedDrops"] != 32:
        raise SystemExit("Audio loss profile did not reach all 32 drops")
    if link:
        if args.profile == "recovery" and result["link"]["injectedDrops"] != 5:
            raise SystemExit("Recovery profile did not reach all five drops")
        if args.profile == "tail" and result["link"]["injectedDrops"] != 10:
            raise SystemExit("Tail profile did not reach all ten marker drops")
        if args.profile == "pair" and result["link"]["injectedDrops"] != 30:
            raise SystemExit("Pair profile requires at least 15 pictures with two or more packets")
        if args.profile == "repair" and result["link"]["injectedDrops"] != 13:
            raise SystemExit("Repair profile did not reach all thirteen drops")
        if args.profile == "repair" and not args.no_video_repair:
            if not result["client"].get("fecConfirmedPackets") or result["host"].get("repairPercent") != 0:
                raise SystemExit("Video repair did not meet a deadline or did not retire after the quiet tail")
    if args.profile == "transition":
        def recording(role):
            entry = json.loads(next(work.glob(f"zet-{role}-*.json")).read_text())
            return datetime.fromisoformat(entry["startedAt"].replace("Z", "+00:00")), entry["samples"]

        host_start, host = recording("host")
        client_start, client = recording("client")
        # The shaping clock starts when the client records its first decoded picture.
        host_offset_ms = (host_start - client_start).total_seconds() * 1000
        phases = {}
        # Use interior samples so the 1 s counters do not straddle a change.
        for name, start, end in (("open", 0, 3700), ("narrow", 6000, 17700), ("reopened", 20000, 28000)):
            h = [s for s in host if start <= s["elapsedMs"] + host_offset_ms <= end]
            c = [s for s in client if start <= s["elapsedMs"] <= end]
            if len(c) < 2 or len(h) < 2:
                raise SystemExit(f"Insufficient samples in {name} phase")
            phases[name] = {
                "decoded": c[-1]["decodedFrames"] - c[0]["decodedFrames"],
                "minBudgetKbps": min(s["mediaBudgetKbps"] for s in h),
                "maxBudgetKbps": max(s["mediaBudgetKbps"] for s in h),
                "meanPayloadKbps": sum(s["bitrateKbps"] for s in h) / len(h),
            }
        result["link"]["phases"] = phases
    (args.output / "result.json").write_text(json.dumps(result, ensure_ascii=False, indent=2))
    if args.profile == "transition":
        if not all(p["decoded"] > 0 for p in phases.values()):
            raise SystemExit(f"Video did not continue through each link phase: {phases}")
        if phases["open"]["meanPayloadKbps"] > 5000 and phases["narrow"]["minBudgetKbps"] >= phases["open"]["maxBudgetKbps"]:
            raise SystemExit(f"Video budget did not back off after the link narrowed to 5 Mbit/s: {phases}")
    print(args.output.resolve())
