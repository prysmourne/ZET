"""Build a native distribution with Cargo and Python 3.11 or newer."""
import argparse
import os
import platform
import plistlib
import shutil
import subprocess
import tempfile
import tomllib
import zipfile
from pathlib import Path
import windows_virtual_driver

ROOT = Path(__file__).resolve().parents[1]
PACKAGING = ROOT / "packaging"
MAC = ROOT / "mac-client"
VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
TARGETS = {
    "macos-arm64": "aarch64-apple-darwin",
    "windows-x64": "x86_64-pc-windows-msvc",
    "linux-x64": "x86_64-unknown-linux-gnu",
}


def run(*args, env=None):
    subprocess.run(args, cwd=ROOT, env=env, check=True)


def build(target):
    env = os.environ.copy()
    if target.endswith("-apple-darwin"):
        env["MACOSX_DEPLOYMENT_TARGET"] = "13.0"
    run("cargo", "build", "--release", "--locked", "--target", target, env=env)
    return ROOT / env.get("CARGO_TARGET_DIR", "target") / target / "release" / (
        "zet.exe" if "windows" in target else "zet"
    )


def macos(binary, staging, output):
    if platform.system() != "Darwin":
        raise SystemExit("The macOS installer requires Apple's signing and packaging tools.")
    contents = staging / "payload/Zet.app/Contents"
    (contents / "MacOS").mkdir(parents=True)
    (contents / "Resources/Fonts").mkdir(parents=True)
    shutil.copy2(binary, contents / "MacOS/zet")
    for name in ("zet.icns", "Assets.car"):
        shutil.copy2(ROOT / "assets" / name, contents / "Resources")
    shutil.copy2(ROOT / "assets/fonts/LiniyaMono-Regular.ttf", contents / "Resources/Fonts")
    shutil.copy2(ROOT / "assets/fonts/OFL.txt", contents / "Resources/Inter-OFL.txt")
    shutil.copy2(PACKAGING / "licenses/Opus.txt", contents / "Resources/Opus.txt")
    shutil.copy2(ROOT / "LICENSE", contents / "Resources/Zet-LICENSE.txt")
    with (MAC / "Info.plist").open("rb") as src:
        info = plistlib.load(src)
    info.update(CFBundleIdentifier="io.nuvion.play", CFBundleName="Zet",
                CFBundleDisplayName="Zet", CFBundleExecutable="zet",
                CFBundlePackageType="APPL", CFBundleIconFile="zet.icns", CFBundleIconName="zet",
                CFBundleShortVersionString=VERSION, CFBundleVersion=VERSION,
                LSMinimumSystemVersion="13.0", NSHighResolutionCapable=True,
                LSApplicationCategoryType="public.app-category.utilities")
    with (contents / "Info.plist").open("wb") as dest:
        plistlib.dump(info, dest)
    run("codesign", "--force", "--sign", "-", contents.parent)
    run("codesign", "--verify", "--deep", "--strict", contents.parent)
    run("pkgbuild", "--root", staging / "payload", "--component-plist", MAC / "Components.plist",
        "--scripts", MAC / "scripts", "--identifier", "io.nuvion.play.pkg", "--version", VERSION,
        "--install-location", "/Applications", staging / "play.pkg")
    run("productbuild", "--distribution", MAC / "Distribution.xml", "--package-path", staging,
        staging / output.name)
    (staging / output.name).replace(output)


def desktop(args, binary, staging, output):
    windows = args.platform == "windows-x64"
    app = staging / "Zet"
    app.mkdir()
    shutil.copy2(binary, app / ("Zet.exe" if windows else "zet"))
    shutil.copy2(ROOT / "README.md", app)
    (app / "assets").mkdir()
    shutil.copy2(ROOT / "assets/zet-banner.webp", app / "assets")
    shutil.copy2(ROOT / "LICENSE", app)
    licenses = PACKAGING / "licenses"
    if windows:
        prefix = args.gstreamer_prefix or os.environ.get("GSTREAMER_1_0_ROOT_MSVC_X86_64")
        if not prefix:
            raise SystemExit("Specify --gstreamer-prefix for GStreamer 1.26.11 MSVC x86_64.")
        wgc_path = "lib/gstreamer-1.0/gstd3d11.dll"
        wgc = args.wgc_plugin or ROOT / "target/windows-wgc/gstd3d11.dll"
        if args.wgc_plugin is None and not wgc.is_file():
            wgc = Path(prefix) / wgc_path
        plugin = wgc.read_bytes() if wgc.is_file() else b""
        markers = (b"Windows accepted a shorter graphics capture update interval at 60 FPS or higher\0",
                   b"Could not subscribe to WGC FrameArrived\0", b"wgc-capture-stats\0",
                   b"copy-submit-us\0", b"frame-age-us\0", b"strict-capture-api\0",
                   b"dxgi-capture-stats\0", b"desktop-frames\0", b"repeated-frames\0",
                   b"coalesced-frames\0", b"protected-masked-frames\0", b"capture-stage\0",
                   b"last-acquire-hr\0", b"dxgi-refresh\0", b"event-active\0")
        if any(marker not in plugin for marker in markers) or b"qa-dxgi-event\0" in plugin:
            raise SystemExit("Build the current Windows capture plugin first (python3 tools/build-windows-wgc.py --help), "
                             "or supply the resulting gstd3d11.dll with --wgc-plugin.")
        for line in (PACKAGING / "windows-runtime.txt").read_text().splitlines():
            if line and not line.startswith("#"):
                dest = app / "gstreamer" / line
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(wgc if line == wgc_path else Path(prefix) / line, dest)
        # GNU target only. MSVC-built executables use the system VC redistributable.
        if args.mingw_runtime:
            for dll in ("libstdc++-6.dll", "libgcc_s_seh-1.dll", "libwinpthread-1.dll"):
                root = args.mingw_runtime
                path = next((p / dll for p in (root, root / "bin", root / "lib")
                             if (p / dll).is_file()), None)
                if path is None:
                    raise SystemExit(f"Missing MinGW runtime {dll} in {root}")
                shutil.copy2(path, app)
        shutil.copytree(licenses, app / "licenses")
        shutil.copy2(ROOT / "tools/build-windows-wgc.py", app / "licenses")
        windows_virtual_driver.build(app / "virtual-display/ZetDisplay.exe", VERSION, args.virtual_driver_archive)
    else:
        (app / "zet").chmod(0o755)
        applications = app / "share/applications"
        icons = app / "share/icons/hicolor/256x256/apps"
        applications.mkdir(parents=True)
        icons.mkdir(parents=True)
        shutil.copy2(PACKAGING / "io.nuvion.play.desktop", applications)
        shutil.copy2(ROOT / "assets/zet.png", icons / "io.nuvion.play.png")
        (app / "licenses").mkdir()
        shutil.copy2(licenses / "OpenH264.txt", app / "licenses")
        shutil.copy2(licenses / "Opus.txt", app / "licenses")
    shutil.copy2(ROOT / "assets/fonts/OFL.txt", app / "licenses/Inter-OFL.txt")
    archive = staging / output.name
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED, compresslevel=6) as z:
        for item in sorted(app.rglob("*")):
            if item.is_file():
                z.write(item, item.relative_to(staging))
    with zipfile.ZipFile(archive) as z:
        damaged = z.testzip()
        if damaged is not None:
            raise RuntimeError(f"Invalid ZIP member: {damaged}")
    archive.replace(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=TARGETS)
    parser.add_argument("--binary", type=Path, help="prebuilt release executable for this target")
    parser.add_argument("--gstreamer-prefix", type=Path, help="extracted or installed Windows runtime")
    parser.add_argument("--wgc-plugin", type=Path, help="rebuilt Windows capture plugin (gstd3d11.dll)")
    parser.add_argument("--virtual-driver-archive", type=Path, help="offline copy of the pinned VirtualDrivers x64 archive")
    parser.add_argument("--mingw-runtime", type=Path, help="DLL directory for a cross-built GNU executable")
    args = parser.parse_args()
    binary = args.binary or build(TARGETS[args.platform])
    packages = ROOT / "target/packages"
    packages.mkdir(parents=True, exist_ok=True)
    mac = args.platform == "macos-arm64"
    name = f"zet-{VERSION}-{args.platform}.{'pkg' if mac else 'zip'}"
    output = packages / name
    with tempfile.TemporaryDirectory(prefix=".native-", dir=packages) as tmp:
        if mac:
            macos(binary, Path(tmp), output)
        else:
            desktop(args, binary, Path(tmp), output)
    print(output)


if __name__ == "__main__":
    main()
