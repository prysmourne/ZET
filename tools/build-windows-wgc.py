"""Build Zet's Windows capture plugin from GStreamer 1.26.11 and the MSVC x64 development kit."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import zipfile


SOURCE = "gst-plugins-bad-1.26.11"
SOURCE_SHA256 = "110fb82795f0e569b1e27b12ab9699d35c7762e1ff4db95335d6ac8d1442af3d"
ARCHIVE_SHA256 = "31074cf24d2a99455c1158bcdc30b2a3ae4cbeed9015dca3bcf903b62eab4b93"
GSTREAMER_LIBS = ("gstd3d11-1.0", "gstd3dshader-1.0", "gstdxva-1.0", "gstcodecs-1.0",
                  "gstbase-1.0", "gstreamer-1.0", "gobject-2.0", "glib-2.0", "gstvideo-1.0", "gmodule-2.0")
WINDOWS_LIBS = ("dxgi", "d2d1", "runtimeobject", "winmm", "dwmapi", "kernel32", "user32", "gdi32", "ole32")


def verify(path, expected):
    with path.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise SystemExit(f"Expected the official GStreamer 1.26.11 x64 file at {path}")


def build_nvenc(args, cc, link, output):
    """Keep the optional test plugin and SDK files outside the production runtime."""
    root = Path(__file__).resolve().parents[1]
    tests = root / "packaging/tests"
    prefix = "Zet-NVENC-Bench/"
    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        staging = Path(temp)
        with tarfile.open(args.source_archive) as tar:
            with tar.extractfile(f"{SOURCE}/sys/nvcodec/nvEncodeAPI.h") as header:
                (staging / "nvEncodeAPI.h").write_bytes(header.read())
        common = ["gstreamer-1.0.lib", "gobject-2.0.lib", "glib-2.0.lib", "kernel32.lib"]
        for stem in ("windows-nvenc", "windows-nvenc-bench"):
            shutil.copyfile(tests / f"{stem}.cpp", staging / f"{stem}.cpp")
            subprocess.run([*cc, "/I.", f"/Fo{stem}.obj", f"{stem}.cpp"], cwd=staging, check=True)
        subprocess.run([*link, "/dll", "/out:gstzetnvenc.dll", "windows-nvenc.obj", *common,
                        "gstvideo-1.0.lib", "gstd3d11-1.0.lib"], cwd=staging, check=True)
        subprocess.run([*link, "/subsystem:console", "/out:ZetNvencBench.exe", "windows-nvenc-bench.obj",
                        *common, "gstapp-1.0.lib", "gstvideo-1.0.lib"], cwd=staging, check=True)
        archive = staging / output.name
        with zipfile.ZipFile(args.nvenc_bench) as release, zipfile.ZipFile(
                archive, "w", zipfile.ZIP_DEFLATED, compresslevel=6) as result:
            for name in release.namelist():
                if name.startswith(("Zet/gstreamer/", "Zet/licenses/")) and not name.endswith("/"):
                    result.writestr(prefix + name.removeprefix("Zet/"), release.read(name))
            result.write(staging / "gstzetnvenc.dll", prefix + "gstreamer/lib/gstreamer-1.0/gstzetnvenc.dll")
            result.write(staging / "ZetNvencBench.exe", prefix + "gstreamer/bin/ZetNvencBench.exe")
            cmd = (tests / "Run-nvenc-bench.cmd").read_text().replace("\n", "\r\n")
            result.writestr(prefix + "Run-nvenc-bench.cmd", cmd)
            for name in ("windows-nvenc.cpp", "windows-nvenc-bench.cpp", "Run-nvenc-bench.cmd"):
                result.write(tests / name, prefix + "sources/packaging/tests/" + name)
            result.write(__file__, prefix + "sources/tools/build-windows-wgc.py")
            result.write(staging / "nvEncodeAPI.h", prefix + "sources/nvEncodeAPI.h")
        with zipfile.ZipFile(archive) as check:
            if check.testzip() or prefix + "gstreamer/lib/gstreamer-1.0/gstnvcodec.dll" not in check.namelist():
                raise RuntimeError("Missing or damaged Windows NVENC benchmark runtime")
        archive.replace(output)
    print(output)


def build(args):
    gst = args.gst_devel.resolve()
    archive = gst / "lib/gstreamer-1.0/libgstd3d11.a"
    verify(args.source_archive, SOURCE_SHA256)
    verify(archive, ARCHIVE_SHA256)
    here = Path(__file__).resolve().parent
    patch = here / "gstreamer-d3d11-wgc.patch"
    if not patch.is_file():
        patch = here.parent / "packaging/licenses" / patch.name

    inc = [gst / "include/gstreamer-1.0", gst / "lib/gstreamer-1.0/include",
           gst / "include/glib-2.0", gst / "lib/glib-2.0/include"]
    libs = [gst / "lib"]
    cc = [args.compiler, "/nologo", "/MD", "/EHsc", "/O2", "/Gy", "/Gw", "/bigobj", "/std:c++17", "/c",
          "/DNOMINMAX", "/D_WIN32_WINNT=0x0a00", "/DWINVER=0x0a00", "/DGST_USE_UNSTABLE_API",
          "/DHAVE_WINRT_CAPTURE=1", "/DHAVE_WINMM=1"]
    if args.xwin_root:
        sdk = args.xwin_root.resolve()
        cc += ["--target=x86_64-pc-windows-msvc", f"/imsvc{sdk}/crt/include"]
        cc += [f"/imsvc{sdk}/sdk/include/{part}" for part in ("ucrt", "shared", "um", "winrt")]
        libs += [sdk / "crt/lib/x86_64", sdk / "sdk/lib/um/x86_64", sdk / "sdk/lib/ucrt/x86_64"]
    cc += [f"/I{path}" for path in inc]
    link = [args.linker, "/nologo", "/machine:x64", "/opt:ref", "/opt:icf", "/brepro",
            *(f"/libpath:{path}" for path in libs)]
    # These are the upstream MSVC objects used to build the DLL. Linking our
    # capture translation units first replaces only those archive members.
    link_libs = [str(archive), *(name + ".lib" for name in GSTREAMER_LIBS + WINDOWS_LIBS)]
    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    if args.nvenc_bench:
        return build_nvenc(args, cc, link, output)
    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        staging = Path(temp)
        with tarfile.open(args.source_archive) as tar:
            dirs = (f"{SOURCE}/sys/d3d11/", f"{SOURCE}/gst-libs/gst/d3d11/", f"{SOURCE}/gst-libs/gst/d3dshader/")
            for entry in tar:
                if entry.isfile() and entry.name.startswith(dirs):
                    path = staging / entry.name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    with tar.extractfile(entry) as source, path.open("wb") as dest:
                        shutil.copyfileobj(source, dest)
        src = staging / SOURCE
        env = dict(os.environ, GIT_CEILING_DIRECTORIES=str(staging))
        subprocess.run(["git", "apply", "--no-index", str(patch)], cwd=src, env=env, check=True)
        if args.display_bench:
            qa_dir = here.parent / "packaging/tests"
            subprocess.run(["git", "apply", "--no-index", str(qa_dir / "dxgi-event-qa.patch")],
                           cwd=src, env=env, check=True)
        cc += ["/Igst-libs", "/Isys/d3d11"]
        objects = []
        for name in ("gstd3d11winrtcapture", "gstd3d11screencapturesrc", "gstd3d11dxgicapture"):
            subprocess.run([*cc, f"/Fo{name}.obj", f"sys/d3d11/{name}.cpp"], cwd=src, check=True)
            objects.append(name + ".obj")
        subprocess.run([*link, "/dll", "/export:gst_plugin_d3d11_get_desc", "/export:gst_plugin_d3d11_register",
                        "/out:gstd3d11.dll", *objects, *link_libs], cwd=src, check=True)
        plugin = (src / "gstd3d11.dll").read_bytes()
        markers = (b"Windows accepted a shorter graphics capture update interval at 60 FPS or higher\0",
                   b"Could not subscribe to WGC FrameArrived\0", b"wgc-capture-stats\0", b"frame-age-us\0",
                   b"strict-capture-api\0", b"dxgi-capture-stats\0", b"protected-masked-frames\0",
                   b"capture-stage\0", b"last-acquire-hr\0", b"dxgi-refresh\0", b"event-active\0")
        if any(marker not in plugin for marker in markers):
            raise RuntimeError("Linked a capture source without Zet's WGC and DXGI capture patches")
        if args.display_bench:
            if b"qa-dxgi-event\0" not in plugin:
                raise RuntimeError("Missing experimental DXGI capture mode")
            shutil.copyfile(qa_dir / "windows-display-bench.cpp", src / "display-bench.cpp")
            subprocess.run([*cc, "/Fodisplay-bench.obj", "display-bench.cpp"], cwd=src, check=True)
            subprocess.run([*link, "/subsystem:console", "/out:ZetDisplayBench.exe", "display-bench.obj",
                            "gstreamer-1.0.lib", "gobject-2.0.lib", "glib-2.0.lib", "gstvideo-1.0.lib",
                            "gstapp-1.0.lib", "user32.lib", "gdi32.lib", "dwmapi.lib", "kernel32.lib",
                            "d3d11.lib", "dxgi.lib"],
                           cwd=src, check=True)
            (src / "ZetDisplayBench.exe").replace(output.with_name("ZetDisplayBench.exe"))
            shutil.copyfile(qa_dir / "windows-viewer-bench.cpp", src / "viewer-bench.cpp")
            subprocess.run([*cc, "/Foviewer-bench.obj", "viewer-bench.cpp"], cwd=src, check=True)
            subprocess.run([*link, "/subsystem:console", "/out:ZetViewerBench.exe", "viewer-bench.obj",
                            "gstreamer-1.0.lib", "gobject-2.0.lib", "glib-2.0.lib", "gstvideo-1.0.lib",
                            "gstapp-1.0.lib", "gstd3d11-1.0.lib", "kernel32.lib"], cwd=src, check=True)
            (src / "ZetViewerBench.exe").replace(output.with_name("ZetViewerBench.exe"))
        if args.test_source:
            shutil.copyfile(args.test_source, src / "test-rate.cpp")
            subprocess.run([*cc, "/Fotest-rate.obj", "test-rate.cpp"], cwd=src, check=True)
            subprocess.run([*link, "/out:test-rate.exe", "test-rate.obj", *objects[1:], *link_libs], cwd=src, check=True)
            (src / "test-rate.exe").replace(output.with_name("test-rate.exe"))
        (src / "gstd3d11.dll").replace(output)
    print(output)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source-archive", type=Path, required=True, help=SOURCE + ".tar.xz from GStreamer")
    parser.add_argument("--gst-devel", type=Path, required=True, help="installed/extracted MSVC x86_64 development prefix")
    parser.add_argument("--compiler", default="cl" if os.name == "nt" else "clang-cl")
    parser.add_argument("--linker", default="link" if os.name == "nt" else "lld-link")
    parser.add_argument("--xwin-root", type=Path, help="cross-build from a splatted x64 CRT and Windows SDK 26100+")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--display-bench", action="store_true", help="build an isolated experimental display benchmark")
    parser.add_argument("--nvenc-bench", type=Path, metavar="WINDOWS_ZIP",
                        help="build the optional slice plugin and benchmark with a packaged Windows runtime")
    parser.add_argument("--test-source", type=Path, help="also compile the Windows capture regression executable")
    args = parser.parse_args()
    release = Path("target/windows-wgc/gstd3d11.dll")
    if args.nvenc_bench:
        args.output = args.output or Path("target/packages/zet-windows-nvenc-bench.zip")
        if (args.display_bench or args.test_source or args.output.suffix.lower() != ".zip"
                or args.output.resolve() == args.nvenc_bench.resolve()):
            parser.error("Use --nvenc-bench with its own destination ZIP")
    args.output = args.output or (Path("target/windows-display-bench/gstd3d11.dll") if args.display_bench else release)
    if args.display_bench and args.output.resolve() == release.resolve():
        parser.error("The benchmark must have its own output directory")
    build(args)
