"""Package Zet's Windows software display helper with the pinned x64 UMDF driver."""
import hashlib
import os
import shutil
import subprocess
import tempfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SOURCES = ROOT / "packaging/windows-virtual-display"
RELEASE = "25.7.23"
ARCHIVE = "VirtualDisplayDriver-x86.Driver.Only.zip"  # Upstream name; the INF and DLL are AMD64.
URL = f"https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/{RELEASE}/{ARCHIVE}"
SHA256 = "e24210692b442b39af763536330ce78b423f19342b7a7792c26de3944e418b3a"
PAYLOAD = ("MttVDD.inf", "MttVDD.dll", "mttvdd.cat")


def verify(archive):
    with archive.open("rb") as f:
        if hashlib.file_digest(f, "sha256").hexdigest() != SHA256:
            raise SystemExit(f"Unexpected virtual display driver archive at {archive}; expected SHA-256 {SHA256}.")


def driver_archive(supplied):
    if supplied is not None:
        verify(supplied)
        return supplied
    cache = ROOT / "target/native-tools/virtual-display" / RELEASE
    cache.mkdir(parents=True, exist_ok=True)
    path = cache / ARCHIVE
    if path.is_file():
        verify(path)
        return path
    # A failed or competing download must never publish an unchecked package.
    with tempfile.TemporaryDirectory(dir=cache) as temp:
        part = Path(temp) / ARCHIVE
        subprocess.run(["curl", "--fail", "--location", "--show-error", "--silent", "--retry", "2",
                        "--proto", "=https", "--proto-redir", "=https", "--output", str(part), URL], check=True)
        verify(part)
        part.replace(path)
    return path


def build(output, version, archive=None):
    source = driver_archive(archive)
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        work = Path(temp).resolve()
        with zipfile.ZipFile(source) as z:
            for name in PAYLOAD:
                (work / name).write_bytes(z.read("VirtualDisplayDriver/" + name))
        for name in ("resources.rc", "display.c", "display.manifest"):
            shutil.copyfile(SOURCES / name, work / name)
        # The tuple is used by the numeric Windows version resource.
        numbers = [int(n) for n in version.split(".")]
        if len(numbers) != 3 or any(n < 0 or n > 65535 for n in numbers):
            raise ValueError(f"Invalid Windows release version: {version}")
        version_tuple = ",".join(str(n) for n in [*numbers, 0])
        (work / "version.h").write_text("#define ZET_FILE_VERSION " + version_tuple + "\n", encoding="ascii")
        if os.name == "nt" and shutil.which("cl"):
            subprocess.run(["rc", "/nologo", "/fo", "resources.res", "resources.rc"], cwd=work, check=True)
            subprocess.run(["cl", "/nologo", "/std:c11", "/W4", "/WX", "/MT", "/O2", "/utf-8", "display.c",
                            "resources.res", "Advapi32.lib", "Rpcrt4.lib", "/Fe:ZetDisplay.exe", "/link",
                            "/SUBSYSTEM:WINDOWS", "/ENTRY:wmainCRTStartup", "/MANIFEST:NO", "/Brepro",
                            "/DYNAMICBASE", "/NXCOMPAT"], cwd=work, check=True)
        else:
            prefix = "x86_64-w64-mingw32-"
            subprocess.run([prefix + "windres", "resources.rc", "-O", "coff", "-o", "resources.o"],
                           cwd=work, check=True)
            subprocess.run([prefix + "gcc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-Os", "-s", "-static",
                            "-municode", "-mwindows", "display.c", "resources.o", "-o", "ZetDisplay.exe", "-ladvapi32",
                            "-lrpcrt4", "-Wl,--fatal-warnings,--no-insert-timestamp",
                            "-Wl,--dynamicbase,--nxcompat"], cwd=work, check=True)
        (work / "ZetDisplay.exe").replace(output)
