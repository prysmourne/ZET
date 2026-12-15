<h1 id="zet" align="center">
  <img src="assets/zet-banner.webp" width="100%" alt="Zet — Remote play and desktop streaming for Windows, macOS and Linux">
</h1>
<p align="center"><a href="https://github.com/prysmourne/ZET/releases/tag/v0.8.7"><strong>0.8.7 · Beta</strong></a></p>

Zet streams video and stereo audio over a direct connection. Use your mouse and keyboard to play on a remote PC, or open several computers side by side in their own windows.

## Download

| Platform | Download | Launch |
| --- | --- | --- |
| Windows 11 · x64 | [Windows ZIP](https://github.com/prysmourne/ZET/releases/download/v0.8.7/zet-0.8.7-windows-x64.zip) | Extract the whole archive and open `Zet.exe`. |
| macOS 13+ · Apple Silicon | [macOS installer](https://github.com/prysmourne/ZET/releases/download/v0.8.7/zet-0.8.7-macos-arm64.pkg) | Run the installer and open Zet from Applications. |
| Linux · x86_64, glibc 2.36+ | [Linux ZIP](https://github.com/prysmourne/ZET/releases/download/v0.8.7/zet-0.8.7-linux-x64.zip) | Extract the archive and run `./Zet/zet` in a graphical session. |

Windows and macOS hosts support remote keyboard and mouse input. Linux hosts support screen and audio sharing. On Apple Silicon, the viewer uses VideoToolbox and Metal for H.264 and H.265 playback.

In **Settings → Streaming** on Mac, **MetalFX Spatial** upscales the picture. **Frame Generation** can smooth a 30 FPS stream to 60 FPS on supported Macs running macOS 26 or later. It adds latency and can introduce motion artifacts. Leave it off for the quickest response.

## Connect two computers

1. On the gaming PC, open **Host**, choose **Remote Access**, turn hosting on, select a display and click **Start hosting**.
2. On the laptop, open **Client → +** and enter the address, port and key shown by the host.
3. Click **Accept** on the host, then open the saved computer on the client. Select **Trust this device** when approving a computer you want to reconnect from.

## Build from source

The beta uses Rust 1.100.0, a C/C++ toolchain and CMake. Build from the release tag with the locked dependencies.

```sh
git clone --branch v0.8.7 https://github.com/prysmourne/ZET.git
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

<details>
<summary>Compare experimental Z1 video on macOS</summary>

On the `codex/zet-udp` branch, the QA app can send synthetic H.264 or HEVC video through a pair of connected loopback UDP sockets. Z1 authenticates the frame number, part index, timestamp and total size with AES-GCM under a fresh in-process key. The regular approval, audio and input paths stay in place.

```sh
cargo build --locked --release --features qa
python3 tools/check-stream-macos.py --binary target/release/zet --output target/rtc --synthetic-motion 1920x1080 --resolution host --viewport 1920x1080 --fps 60 --bitrate 8 --codec h265
python3 tools/check-stream-macos.py --binary target/release/zet --output target/z1 --synthetic-motion 1920x1080 --resolution host --viewport 1920x1080 --fps 60 --bitrate 8 --codec h265 --udp-video
```

Compare `delivery.encodedToAssembledMs` in each `result.json` after the built-in four-second warmup. These same-clock percentiles cover completed frames from encoder output to decoder submission. Check unmatched timestamps and displayed frame counts alongside latency. The Z1 path bypasses the WebRTC media bridge and pacing on loopback. It has no Internet congestion control, retransmission or external key negotiation. Production builds exclude the experiment.

</details>

## License

Zet is licensed under the [MIT License](LICENSE). Bundled components retain their own licenses. [Third-party notices](packaging/licenses/SOURCES.md) · [Inter font license](assets/fonts/OFL.txt)
