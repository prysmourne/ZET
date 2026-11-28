"""Create the standalone Windows display benchmark using Zet's packaged GStreamer runtime."""

import argparse
from pathlib import Path
import subprocess
import tempfile
import zipfile


ROOT = Path(__file__).resolve().parents[1]
PREFIX = "Zet-Display-Bench/"
D3D11 = "gstreamer/lib/gstreamer-1.0/gstd3d11.dll"


def package(windows_zip, bench_dir, output, viewer_dir=None):
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as stage:
        temp = Path(stage) / output.name
        with zipfile.ZipFile(windows_zip) as release, zipfile.ZipFile(
            temp, "w", zipfile.ZIP_DEFLATED, compresslevel=6
        ) as archive:
            for name in release.namelist():
                if not name.startswith(("Zet/gstreamer/", "Zet/licenses/")) or name.endswith("/"):
                    continue
                local = name.removeprefix("Zet/")
                if local == D3D11:
                    continue
                archive.writestr(PREFIX + local, release.read(name))
            archive.write(bench_dir / "gstd3d11.dll", PREFIX + D3D11)
            archive.write(bench_dir / "ZetDisplayBench.exe", PREFIX + "gstreamer/bin/ZetDisplayBench.exe")
            launcher = (ROOT / "packaging/tests/Run-display-bench.cmd").read_text().replace("\n", "\r\n")
            archive.writestr(PREFIX + "Run-display-bench.cmd", launcher)
            for name in ("dxgi-event-qa.patch", "windows-display-bench.cpp"):
                archive.write(ROOT / "packaging/tests" / name, PREFIX + "sources/packaging/tests/" + name)
            if viewer_dir:
                archive.write(viewer_dir / "ZetViewerBench.exe", PREFIX + "gstreamer/bin/ZetViewerBench.exe")
                clip = viewer_dir / "viewer-3420x2148.hevc"
                if not clip.is_file():
                    clip = Path(stage) / clip.name
                    subprocess.run([
                        "ffmpeg", "-nostdin", "-loglevel", "error", "-f", "lavfi", "-i",
                        "testsrc2=size=3420x2148:rate=60", "-frames:v", "24", "-pix_fmt", "yuv420p",
                        "-c:v", "libx265", "-preset", "ultrafast", "-x265-params",
                        "log-level=error:pools=1:frame-threads=1:keyint=24:min-keyint=24:scenecut=0:bframes=0:aud=1:repeat-headers=1",
                        "-f", "hevc", str(clip),
                    ], check=True)
                archive.write(clip, PREFIX + clip.name)
                viewer_launcher = (ROOT / "packaging/tests/Run-viewer-bench.cmd").read_text().replace("\n", "\r\n")
                archive.writestr(PREFIX + "Run-viewer-bench.cmd", viewer_launcher)
                source = "packaging/tests/windows-viewer-bench.cpp"
                archive.write(ROOT / source, PREFIX + "sources/" + source)
            base_patch = "packaging/licenses/gstreamer-d3d11-wgc.patch"
            archive.write(ROOT / base_patch, PREFIX + "sources/" + base_patch)
            archive.write(ROOT / "tools/build-windows-wgc.py", PREFIX + "sources/tools/build-windows-wgc.py")
        with zipfile.ZipFile(temp) as archive:
            damaged = archive.testzip()
            if damaged:
                raise RuntimeError(f"Corrupt benchmark archive member: {damaged}")
            plugin = archive.read(PREFIX + D3D11)
            if any(marker not in plugin for marker in (b"qa-dxgi-event\0", b"dxgi-refresh\0", b"event-active\0")):
                raise RuntimeError("Rebuild the current display benchmark plugin with --display-bench")
        temp.replace(output)
    print(output.resolve())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--windows-zip", type=Path, required=True)
    parser.add_argument("--bench-dir", type=Path, default=ROOT / "target/windows-display-bench")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--viewer-dir", type=Path, help="include ZetViewerBench.exe and its HEVC fixture (generated with ffmpeg if missing)")
    args = parser.parse_args()
    package(args.windows_zip, args.bench_dir, args.output, args.viewer_dir)
