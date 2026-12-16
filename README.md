<h1 id="zet" align="center">
  <img src="assets/zet-banner.webp" width="100%" alt="Zet — Remote play and desktop streaming for Windows, macOS and Linux">
</h1>
<p align="center"><a href="https://github.com/prysmourne/ZET/releases/tag/v1.0.0"><strong>Zet 1.0.0</strong></a></p>

Zet streams video and stereo audio over a direct connection. Use your mouse and keyboard to play on a remote PC, or open several computers side by side in their own windows.

**Z1 is the default transport.** Update both computers to stream video, stereo audio and input over Z1. Zet automatically switches to WebRTC when the other computer runs an older version or the network blocks Z1.

## Download

| Platform | Download | Launch |
| --- | --- | --- |
| Windows 11 · x64 | [Windows ZIP](https://github.com/prysmourne/ZET/releases/download/v1.0.0/zet-1.0.0-windows-x64.zip) | Extract the whole archive and open `Zet.exe`. |
| macOS 13+ · Apple Silicon | [macOS installer](https://github.com/prysmourne/ZET/releases/download/v1.0.0/zet-1.0.0-macos-arm64.pkg) | Run the installer and open Zet from Applications. |
| Linux · x86_64, glibc 2.36+ | [Linux ZIP](https://github.com/prysmourne/ZET/releases/download/v1.0.0/zet-1.0.0-linux-x64.zip) | Extract the archive and run `./Zet/zet` in a graphical session. |

Windows and macOS hosts support remote keyboard and mouse input. Linux hosts support screen and audio sharing. On Apple Silicon, the viewer uses VideoToolbox and Metal for H.264 and H.265 playback.

In **Settings → Streaming** on Mac, **MetalFX Spatial** upscales the picture. **Frame Generation** can smooth a 30 FPS stream to 60 FPS on supported Macs running macOS 26 or later. It adds latency and can introduce motion artifacts. Leave it off for the quickest response.

## Connect two computers

1. On the gaming PC, open **Host**, choose **Remote Access**, turn hosting on, select a display and click **Start hosting**.
2. On the laptop, open **Client → +** and enter the address, port and key shown by the host.
3. Click **Accept** on the host, then open the saved computer on the client. Select **Trust this device** when approving a computer you want to reconnect from.

To see the active transport, enable **Settings → Client → Show debug info** on the viewer. To use WebRTC for your next connection, select it under **Settings → Streaming → Transport**.

## Build from source

Use Rust 1.100.0, a C/C++ toolchain and CMake. Run the following command at the repository root.

```sh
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
<summary>How Z1 works and how to compare transports on macOS</summary>

Z1 uses the existing host UDP port. The approved session exchanges ephemeral X25519 public keys. Each direction has its own ChaCha20-Poly1305 key. A return-path check precedes media. WebRTC carries permissions and reliable control throughout the session. Older peers and paths where Z1 fails use WebRTC for media too.

- On a clear path, two recent delivery measurements and a low round-trip time let Z1 send a picture faster, even while the first keyframe is in flight. The encoder, audio and repair budgets stay separate. Loss or growing delay cancels the extra speed.
- At high frame rates, Z1 measures delivery across several short pictures to catch a growing queue. When the path clears, fresh evidence of spare capacity lets a busy encoder return to its previous bitrate faster. If the pictures are too small to measure spare capacity, it probes in smaller steps.
- Complete pictures go straight to the decoder. Short gaps can use a selective retry or parity repair. When several pictures recover together and the decoder queue fills, Z1 gives the decoder up to 1 ms to take a picture. On macOS, VideoToolbox can prepare as soon as the first packet supplies complete codec parameters.
- Stereo Opus packets carry the preceding 10 ms block across isolated losses.
- Pointer updates carry cumulative motion. A click or key event also travels over the ordered channel. The host checks the control grant and applies each event once.

To compare the transports on a single Mac, run each command separately.

```sh
cargo build --locked --release --features qa
python3 tools/check-stream-macos.py --binary target/release/zet --output target/rtc --synthetic-motion 1920x1080 --resolution host --viewport 1920x1080 --fps 60 --bitrate 8 --codec h265 --no-vsync --audio
python3 tools/check-stream-macos.py --binary target/release/zet --output target/z1 --synthetic-motion 1920x1080 --resolution host --viewport 1920x1080 --fps 60 --bitrate 8 --codec h265 --no-vsync --audio --udp-video
cargo test --locked --release --features qa measure_approved_input_path -- --ignored --nocapture --test-threads=1
```

Compare `delivery.encodedToAssembledMs` in each `result.json` after the four-second warmup. These same-clock percentiles cover completed frames from encoder output to decoder submission. Check unmatched timestamps and displayed frame counts alongside latency. On a visible Metal surface, `delivery.captureToPresentMs` matches each presented original back to the same synthetic frame just before encoding. It excludes game rendering, input and physical display response. With `--audio`, `delivery.audioCaptureToPlayoutMs` runs from the uncompressed stereo block to decoded PCM at the scheduled playout time. It excludes hardware buffering. The input test stops at a mock host input handler.

For startup, `delivery.firstEncodeToFirstPictureMs` and `delivery.firstEncodeToPresentMs` start at the first encoded picture. They include recovery if it is lost. The second value requires a Metal presentation. Use separate runs with `--quality` for luma and chroma PSNR.

Add `--profile steady` or `--profile fast` for 40 or 100 Mbit/s with 4 ms propagation each way. Use `--profile edge` for a 200 → 12 Mbit/s drop or `--profile transition` for 40 → 5 → 40 Mbit/s. Other profiles cover tail loss (`tail`), burst loss (`repair`), isolated sound losses (`audio`) and Z1 fallback (`blocked`, `cut`, `video-cut`).

To exercise two-packet losses, use `--profile pair --udp-video --no-video-repair` with 640×360 motion at 240 FPS and 4 Mbit/s. This isolates retries from parity. Check `link.wholePicturesDropped`, `client.filledAfterNack` and `client.keyframeRequestsSent` together.

</details>

## License

Zet is licensed under the [MIT License](LICENSE). Bundled components retain their own licenses. [Third-party notices](packaging/licenses/SOURCES.md) · [Inter font license](assets/fonts/OFL.txt)
