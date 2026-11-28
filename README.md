<p align="center">
  <img src="assets/zet.png" width="88" height="88" alt="Zet app icon">
</p>
<h1 align="center">Zet</h1>
<p align="center">Play on your desktop PC from your laptop.</p>
<p align="center"><a href="https://github.com/prysmourne/ZET/releases/tag/v0.8.6"><strong>0.8.6 · Beta</strong></a></p>

Zet streams video and stereo audio over a direct connection. Use your mouse and keyboard to play on a remote PC, or open several computers side by side in their own windows.

## Download

| Platform | Download | Launch |
| --- | --- | --- |
| Windows 11 · x64 | [Windows ZIP](https://github.com/prysmourne/ZET/releases/download/v0.8.6/zet-0.8.6-windows-x64.zip) | Extract the whole archive and open `Zet.exe`. |
| macOS 13+ · Apple Silicon | [macOS installer](https://github.com/prysmourne/ZET/releases/download/v0.8.6/zet-0.8.6-macos-arm64.pkg) | Run the installer and open Zet from Applications. |
| Linux · x86_64, glibc 2.36+ | [Linux ZIP](https://github.com/prysmourne/ZET/releases/download/v0.8.6/zet-0.8.6-linux-x64.zip) | Extract the archive and run `./Zet/zet` in a graphical session. |

Windows and macOS hosts support remote keyboard and mouse input. Linux hosts support screen and audio sharing. On Apple Silicon, the viewer uses VideoToolbox and Metal for H.264 and H.265 playback.

## Connect two computers

1. On the gaming PC, open **Host**, choose **Remote Access**, turn hosting on, select a display and click **Start hosting**.
2. On the laptop, open **Client → +** and enter the address, port and key shown by the host.
3. Click **Accept** on the host, then open the saved computer on the client. Select **Trust this device** when approving a computer you want to reconnect from.

## Build from source

The beta uses Rust 1.100.0, a C/C++ toolchain and CMake. Build from the release tag with the locked dependencies.

```sh
git clone --branch v0.8.6 https://github.com/prysmourne/ZET.git
cd ZET
cargo build --release --locked
```

<details>
<summary>Package a desktop build</summary>

The packager writes to `target/packages`. On Apple Silicon, run `python3 tools/package.py macos-arm64` with Xcode installed. On x86_64 Linux, run `python3 tools/package.py linux-x64`. The Linux app uses GStreamer at runtime.

On Windows, install the GStreamer 1.26.11 MSVC x86_64 runtime and development kit, Python 3.11.4+, and Visual Studio C++ tools with Windows SDK 10.0.26100 or newer. Place `gst-plugins-bad-1.26.11.tar.xz` in the repository root and run these commands in an x64 Native Tools Command Prompt. [Download build dependencies](packaging/licenses/SOURCES.md)

```cmd
python tools\build-windows-wgc.py --source-archive gst-plugins-bad-1.26.11.tar.xz --gst-devel "%GSTREAMER_1_0_ROOT_MSVC_X86_64%"
python tools\package.py windows-x64 --gstreamer-prefix "%GSTREAMER_1_0_ROOT_MSVC_X86_64%"
```

The Windows ZIP uses the GNU Rust target and MinGW-w64. To package that target, build with `cargo build --release --locked --target x86_64-pc-windows-gnu`. Pass the resulting executable to the packager with `--binary` and your MinGW directory with `--mingw-runtime`.

</details>

## License

Zet is licensed under the [MIT License](LICENSE). Bundled components retain their own licenses. [Third-party notices](packaging/licenses/SOURCES.md) · [Inter font license](assets/fonts/OFL.txt)
