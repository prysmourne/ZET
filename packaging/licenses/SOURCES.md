# Native media and compiler runtimes

The Windows package uses the
[GStreamer 1.26.11 MSVC x86_64 runtime](https://gstreamer.freedesktop.org/data/pkg/windows/1.26.11/msvc/gstreamer-1.0-msvc-x86_64-1.26.11.msi).
The SHA-256 of the MSI is
`31cbc21fa0950b5c1e79c80959b2799805cb05a7a35953a13a9f790776137605`.
The [Cerbero 1.26.11 recipes and patches](https://github.com/GStreamer/cerbero/tree/1.26.11/recipes)
identify the sources and build settings for this distribution.

The Windows package includes the GStreamer QSV and AMF plugins for Intel and AMD hardware encoders. They use the vendor's installed graphics driver. [QSV source](https://github.com/GStreamer/gstreamer/tree/1.26.11/subprojects/gst-plugins-bad/sys/qsv) · [AMF source](https://github.com/GStreamer/gstreamer/tree/1.26.11/subprojects/gst-plugins-bad/sys/amfcodec)

The Windows **Make Virtual** helper embeds the original `MttVDD.inf`, `MttVDD.dll` and signed `mttvdd.cat` from Virtual Display Driver release 25.7.23. The AMD64 package is published as `VirtualDisplayDriver-x86.Driver.Only.zip`, SHA-256 `e24210692b442b39af763536330ce78b423f19342b7a7792c26de3944e418b3a`. The packager verifies the archive before embedding it. Windows stages the driver for the locally created software device. Upstream's optional machine-wide configuration is not installed. The build script is `tools/windows_virtual_driver.py` and the helper source is in `packaging/windows-virtual-display`. [Upstream release](https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/tag/25.7.23) · [Driver source](https://github.com/VirtualDrivers/Virtual-Display-Driver/tree/25.7.23) · [Upstream MIT license](Virtual-Display-Driver.txt) · [Microsoft sample license](Microsoft-Driver-Samples.txt)

Zet modifies `gstd3d11.dll` so its screen source can require the selected capture API. The DXGI source pins the selected output, waits for an initial desktop image, and exposes desktop updates, cursor-only updates, repeats, accumulated frames and protected-content masking through `dxgi-capture-stats`. Before the first frame, the same property reports the capture stage, attempts and last acquisition HRESULT. The source releases each acquired frame on exit and bounds waits for shared textures. For a pinned DXGI monitor at 30–60 FPS, the source seeds the desktop by polling, then waits for desktop or pointer updates. The host can request an idle refresh for a keyframe. The source returns to periodic polling on duplication loss, keeping the selected output. The snapshot includes the current policy in `event-active`. The WGC source waits for frame-arrival events, takes the newest frame from a two-buffer pool, and requests a 1 ms update interval at 60 FPS or higher. Its `wgc-capture-stats` property reports frame notifications, delivered frames, waits, CPU copy submission time and the age of frames at dequeue. The source patch and its build script accompany the Windows distribution in `licenses`. The script recompiles the screen source and both capture implementations, then links the other original objects from GStreamer's development archive. [Source patch](gstreamer-d3d11-wgc.patch)

To rebuild in an x64 Visual Studio Developer Command Prompt with Windows SDK 10.0.26100 or newer, install the matching development kit and download the source tarball. The build uses Python 3.11.4 or newer and Git. The script verifies the SHA-256 digests of the source tarball and the original plugin archive. [GStreamer development kit](https://gstreamer.freedesktop.org/data/pkg/windows/1.26.11/msvc/gstreamer-1.0-devel-msvc-x86_64-1.26.11.msi) · [GStreamer source](https://gstreamer.freedesktop.org/src/gst-plugins-bad/gst-plugins-bad-1.26.11.tar.xz)

```cmd
python licenses\build-windows-wgc.py --source-archive gst-plugins-bad-1.26.11.tar.xz --gst-devel "%GSTREAMER_1_0_ROOT_MSVC_X86_64%"
```

The repository keeps the same script at `tools/build-windows-wgc.py`. Cross-compilation accepts `--xwin-root`, `--compiler` and `--linker` for an x64 SDK and CRT, clang-cl and lld-link. The result is `target/windows-wgc/gstd3d11.dll`. The Windows packager places it alongside GStreamer's other plugins.

| Component | Source for this build | License in this directory |
| --- | --- | --- |
| GStreamer core, base, good and bad plugins 1.26.11 | [GStreamer](https://github.com/GStreamer/gstreamer/tree/1.26.11/subprojects) | LGPL-2.1.txt |
| GLib 2.80.5, including GObject and GModule | [GLib](https://gitlab.gnome.org/GNOME/glib/-/tree/2.80.5) | LGPL-2.1.txt |
| proxy-libintl 0.4, intl-8.dll, copyright 2008 Tor Lillqvist | [proxy-libintl](https://github.com/frida/proxy-libintl/tree/0.4) | LGPL-2.0.txt |
| Orc 0.4.41 | [Orc](https://gstreamer.freedesktop.org/src/orc/orc-0.4.41.tar.xz) | ORC.txt |
| libffi, Meson port 3.2.9999.3 | [libffi Meson port](https://gitlab.freedesktop.org/gstreamer/meson-ports/libffi/-/tree/meson-3.2.9999.3) | libffi.txt |
| PCRE2 10.42 | [PCRE2](https://github.com/PCRE2Project/pcre2/tree/pcre2-10.42) | PCRE2.txt |
| zlib 1.3.1 | [zlib](https://zlib.net/fossils/zlib-1.3.1.tar.gz) | zlib.txt |
| libjpeg-turbo 3.1.0, jpeg8.dll | [libjpeg-turbo](https://github.com/libjpeg-turbo/libjpeg-turbo/tree/3.1.0) | libjpeg-turbo.md and README.ijg |
| libopus 1.6.1, statically linked on all platforms | [Xiph.Org](https://github.com/xiph/opus/tree/v1.6.1) | Opus.txt |
| OpenH264 2.6.0, built by Cerbero | [OpenH264](https://github.com/cisco/openh264/tree/v2.6.0) | OpenH264.txt |

This software is based in part on the work of the Independent JPEG Group.

The native Windows and Linux viewers also use Cisco's OpenH264 sources through
the [openh264-sys2 crate](https://crates.io/crates/openh264-sys2/0.9.10);
its upstream notice is included in OpenH264.txt.

GNU-target Windows builds can ship libstdc++-6.dll and libgcc_s_seh-1.dll
from [GCC](https://gcc.gnu.org/releases/) under GPL-3.0.txt with the
GCC-runtime-exception.txt. The accompanying libwinpthread-1.dll is from
[mingw-w64](https://www.mingw-w64.org/), see winpthreads.txt and MinGW-w64.txt.
The local x86_64 cross-build uses GCC 16.1.0 and mingw-w64 14.0.0.
