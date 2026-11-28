// Local Windows capture/encoder comparison. No networking or disk output of captured pixels.
#define WIN32_LEAN_AND_MEAN
#include <d3d11.h>
#include <dxgi1_3.h>
#include <gst/app/gstappsink.h>
#include <gst/app/gstappsrc.h>
#include <gst/gst.h>
#include <gst/video/video-event.h>
#include <gst/video/video.h>
#include <windows.h>
#include <wrl/client.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <future>
#include <map>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

using Clock = std::chrono::steady_clock;
static double seconds() {
    return std::chrono::duration<double>(Clock::now().time_since_epoch()).count();
}
static double qpc_ms() {
    LARGE_INTEGER now, hz;
    QueryPerformanceCounter(&now);
    QueryPerformanceFrequency(&hz);
    return 1000.0 * double(now.QuadPart) / hz.QuadPart;
}
static void require(bool ok, const char* error) {
    if (!ok)
        throw std::runtime_error(error);
}
struct Object {
    GstElement* ptr;
    explicit Object(GstElement* p) : ptr(p) { require(p != nullptr, "Missing GStreamer element"); }
    Object(const Object&) = delete;
    ~Object() { gst_object_unref(ptr); }
};
struct Pipeline : Object {
    explicit Pipeline(const std::string& graph) : Object(parse(graph)) {}
    ~Pipeline() { gst_element_set_state(ptr, GST_STATE_NULL); }
    static GstElement* parse(const std::string& s) {
        GError* err = nullptr;
        GstElement* p = gst_parse_launch(s.c_str(), &err);
        if (err) {
            std::string message = err->message;
            g_error_free(err);
            if (p)
                gst_object_unref(p);
            throw std::runtime_error(message);
        }
        return p;
    }
    std::string warning;
    void start() {
        if (gst_element_set_state(ptr, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE) {
            check();
            throw std::runtime_error("state-change to PLAYING failed: " + warning);
        }
    }
    void check() {
        GstBus* bus = gst_element_get_bus(ptr);
        while (auto* msg = gst_bus_pop(bus)) {
            auto type = GST_MESSAGE_TYPE(msg);
            if (type == GST_MESSAGE_ERROR || type == GST_MESSAGE_WARNING) {
                GError* err = nullptr;
                gchar* dbg = nullptr;
                if (type == GST_MESSAGE_ERROR)
                    gst_message_parse_error(msg, &err, &dbg);
                else
                    gst_message_parse_warning(msg, &err, &dbg);
                std::string message = std::string(GST_OBJECT_NAME(GST_MESSAGE_SRC(msg))) + " (" +
                                      g_quark_to_string(err->domain) + " " + std::to_string(err->code) + ") " +
                                      err->message;
                if (dbg)
                    message += std::string(" / ") + dbg;
                g_clear_error(&err);
                g_free(dbg);
                gst_message_unref(msg);
                if (type == GST_MESSAGE_ERROR) {
                    gst_object_unref(bus);
                    throw std::runtime_error(message);
                }
                warning = message;
            } else
                gst_message_unref(msg);
        }
        gst_object_unref(bus);
    }
    GstElement* named(const char* name) { return gst_bin_get_by_name(GST_BIN(ptr), name); }
};
struct Options {
    int fps = 60, width = 1920, height = 1080, mbps = 20, duration = 10;
    unsigned encoder_limit = 0, round = 1;
    bool idle_check = true;
    std::string codec = "h265";
};
static const char* family(const Options& o) {
    return o.codec == "h265" ? "main" : "constrained-baseline";
}
static std::string encoder(const Options& o, const char* preset) {
    return "nvd3d11" + o.codec + "enc name=enc preset=" + preset +
           " tune=ultra-low-latency rc-mode=cbr zerolatency=true gop-size=" + std::to_string(30 * o.fps) +
           " bitrate=" + std::to_string(o.mbps * 1000000 / 1024) + " ! video/x-" + o.codec +
           ",profile=" + family(o) + " ! " + o.codec + "parse config-interval=-1 ! video/x-" + o.codec +
           ",stream-format=byte-stream,alignment=au";
}
static int number(const char* s, int lo, int hi) {
    char* end = nullptr;
    long n = strtol(s, &end, 10);
    require(*s && !*end && n >= lo && n <= hi, "Invalid numeric option");
    return int(n);
}
static double percentile(std::vector<double> values, double q) {
    if (values.empty())
        return NAN;
    size_t i = size_t(std::ceil(q * values.size())) - 1;
    std::nth_element(values.begin(), values.begin() + i, values.end());
    return values[i];
}
static std::string value(double x) {
    return std::isfinite(x) ? std::to_string(x) : "null";
}
static std::string quoted(const std::string& s) {
    std::string v = "\"";
    for (unsigned char c : s) {
        if (c == '"' || c == '\\')
            v += '\\';
        if (c >= 32 && c < 127)
            v += char(c);
        else
            v += ' ';
    }
    return v + '"';
}
static unsigned pattern(unsigned x, unsigned y) {
    unsigned tile = ((x / 29) ^ (y / 21)) & 1, bars = ((x + 3 * y) / 5) & 3;
    return 24 + ((tile * 53 + (x % 119) + (y % 23) + bars * 8) % 205);
}
struct Monitor {
    HMONITOR id = nullptr;
    MONITORINFOEXA info{};
};
static Monitor selected_monitor(const std::string& which) {
    struct Search {
        std::string which;
        Monitor found;
    } search{which, {}};
    EnumDisplayMonitors(
        nullptr, nullptr,
        [](HMONITOR m, HDC, LPRECT, LPARAM param) -> BOOL {
            auto& s = *reinterpret_cast<Search*>(param);
            MONITORINFOEXA i{};
            i.cbSize = sizeof(i);
            if (GetMonitorInfoA(m, &i) &&
                ((s.which == "primary" && (i.dwFlags & MONITORINFOF_PRIMARY)) || s.which == i.szDevice)) {
                s.found = {m, i};
                return FALSE;
            }
            return TRUE;
        },
        reinterpret_cast<LPARAM>(&search));
    require(search.found.id != nullptr, "Selected display is not active");
    return search.found;
}
static bool same_monitor(const Monitor& a) {
    MONITORINFOEXA now{};
    now.cbSize = sizeof(now);
    return GetMonitorInfoA(a.id, &now) && !strcmp(a.info.szDevice, now.szDevice) &&
           EqualRect(&a.info.rcMonitor, &now.rcMonitor);
}
static std::string hex_hr(HRESULT hr) {
    char text[16];
    std::snprintf(text, sizeof(text), "0x%08lx", static_cast<unsigned long>(hr));
    return text;
}
static void dx(HRESULT hr, const char* op) {
    if (FAILED(hr))
        throw std::runtime_error(std::string(op) + " " + hex_hr(hr));
}
struct FixtureRenderer {
    using Color = std::uint32_t;
    static constexpr UINT w = 512, h = 256;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> ctx;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> pattern_image, back;
    Microsoft::WRL::ComPtr<IDXGISwapChain1> chain;
    HANDLE ready = nullptr;
    explicit FixtureRenderer(HWND hwnd) {
        using Microsoft::WRL::ComPtr;
        ComPtr<ID3D11Device> dev;
        dx(D3D11CreateDevice(nullptr, D3D_DRIVER_TYPE_HARDWARE, nullptr, D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr,
                             0, D3D11_SDK_VERSION, &dev, nullptr, &ctx),
           "fixture D3D11CreateDevice");
        ComPtr<IDXGIDevice> gpu;
        ComPtr<IDXGIAdapter> adapter;
        ComPtr<IDXGIFactory2> factory;
        dx(dev.As(&gpu), "fixture IDXGIDevice");
        dx(gpu->GetAdapter(&adapter), "fixture GetAdapter");
        dx(adapter->GetParent(IID_PPV_ARGS(&factory)), "fixture IDXGIFactory2");
        DXGI_SWAP_CHAIN_DESC1 swap{};
        swap.Width = w;
        swap.Height = h;
        swap.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
        swap.SampleDesc.Count = 1;
        swap.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
        swap.BufferCount = 2;
        swap.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
        swap.Scaling = DXGI_SCALING_STRETCH;
        swap.AlphaMode = DXGI_ALPHA_MODE_IGNORE;
        swap.Flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
        dx(factory->CreateSwapChainForHwnd(dev.Get(), hwnd, &swap, nullptr, nullptr, &chain),
           "fixture CreateSwapChainForHwnd");
        dx(factory->MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER), "fixture MakeWindowAssociation");
        ComPtr<IDXGISwapChain2> chain2;
        dx(chain.As(&chain2), "fixture IDXGISwapChain2");
        dx(chain2->SetMaximumFrameLatency(1), "fixture SetMaximumFrameLatency");
        dx(chain->GetBuffer(0, IID_PPV_ARGS(&back)), "fixture GetBuffer");
        std::vector<Color> texture(2 * w * h);
        for (UINT y = 0; y < h; ++y)
            for (UINT x = 0; x < 2 * w; ++x) {
                unsigned v = pattern(x % w, y);
                texture[y * 2 * w + x] = v | ((255 - v) << 8) | (pattern(x % w + 64, y) << 16) | 0xff000000u;
            }
        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = 2 * w;
        desc.Height = h;
        desc.ArraySize = desc.MipLevels = desc.SampleDesc.Count = 1;
        desc.Format = swap.Format;
        desc.Usage = D3D11_USAGE_IMMUTABLE;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        D3D11_SUBRESOURCE_DATA data{};
        data.pSysMem = texture.data();
        data.SysMemPitch = 2 * w * sizeof(Color);
        dx(dev->CreateTexture2D(&desc, &data, &pattern_image), "fixture CreateTexture2D");
        ready = chain2->GetFrameLatencyWaitableObject();
        require(ready != nullptr, "fixture lost its frame latency event");
    }
    ~FixtureRenderer() {
        if (ready)
            CloseHandle(ready);
    }
    HRESULT draw(unsigned n) {
        DWORD wait = WaitForSingleObject(ready, 40);
        if (wait == WAIT_TIMEOUT)
            return DXGI_ERROR_WAS_STILL_DRAWING;
        if (wait != WAIT_OBJECT_0)
            throw std::runtime_error("fixture compositor wait failed");
        UINT pan = (3 * n) % w;
        D3D11_BOX box{pan, 0, 0, pan + w, h, 1};
        ctx->CopySubresourceRegion(back.Get(), 0, 0, 0, 0, pattern_image.Get(), 0, &box);
        return chain->Present(1, DXGI_PRESENT_DO_NOT_WAIT);
    }
};
struct Scene {
    std::atomic<bool> stop{false}, moving{true};
    std::atomic<unsigned> draws{0}, occluded{0};
    std::thread worker;
    HWND hwnd = nullptr;
    std::mutex error_lock;
    std::string failure;
    void alive() {
        if (stop.load()) {
            std::lock_guard<std::mutex> g(error_lock);
            throw std::runtime_error(failure.empty() ? "Benchmark cancelled" : failure);
        }
    }
    explicit Scene(const Monitor& m) {
        std::promise<HWND> ready;
        auto pending = ready.get_future();
        worker = std::thread([this, m, ready = std::move(ready)]() mutable {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            const auto r = m.info.rcMonitor;
            WNDCLASSW wc{};
            wc.hInstance = GetModuleHandleW(nullptr);
            wc.lpszClassName = L"ZetDisplayBenchFixture";
            wc.lpfnWndProc = DefWindowProcW;
            wc.hCursor = LoadCursorW(nullptr, MAKEINTRESOURCEW(32512));
            RegisterClassW(&wc);
            HWND w = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, wc.lpszClassName,
                                     L"Zet capture comparison - Esc to stop", WS_POPUP | WS_VISIBLE, r.left, r.top,
                                     r.right - r.left, r.bottom - r.top, nullptr, nullptr, wc.hInstance, nullptr);
            bool announced = false;
            try {
                require(w && MonitorFromWindow(w, MONITOR_DEFAULTTONULL) == m.id,
                        "fixture did not open on the requested display");
                FixtureRenderer renderer(w);
                const double deadline = seconds() + 6;
                while (!stop.load() && IsWindow(w)) {
                    MSG msg;
                    while (PeekMessageW(&msg, nullptr, 0, 0, PM_REMOVE)) {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    if (GetAsyncKeyState(VK_ESCAPE) & 0x8000)
                        break;
                    if (!moving.load()) {
                        Sleep(5);
                        continue;
                    }
                    HRESULT hr = renderer.draw(draws.load());
                    if (hr == S_OK) {
                        ++draws;
                        if (!announced && draws.load() >= 4) {
                            ready.set_value(w);
                            announced = true;
                        }
                    } else if (hr == DXGI_STATUS_OCCLUDED) {
                        ++occluded;
                        Sleep(10);
                    } else if (hr != DXGI_ERROR_WAS_STILL_DRAWING)
                        dx(hr, "fixture Present");
                    if (!announced && seconds() >= deadline)
                        throw std::runtime_error("fixture has not presented four visible frames in six seconds");
                }
            } catch (const std::exception& ex) {
                std::lock_guard<std::mutex> g(error_lock);
                failure = ex.what();
            }
            stop.store(true);
            if (!announced)
                ready.set_value(nullptr);
            if (w && IsWindow(w))
                DestroyWindow(w);
        });
        hwnd = pending.get();
        if (!hwnd) {
            worker.join();
            alive();
        }
    }
    ~Scene() {
        stop.store(true);
        worker.join();
    }
};
struct Stamp {
    double seen = NAN;
    GstClockTime desktop = GST_CLOCK_TIME_NONE;
};
using Stamps = std::map<GstClockTime, Stamp>;
// Duplicate PTS cannot identify an individual input. Leave both unmatched.
static bool remember(Stamps& stamps, GstClockTime pts, Stamp stamp) {
    if (!GST_CLOCK_TIME_IS_VALID(pts))
        return false;
    const auto result = stamps.emplace(pts, stamp);
    if (!result.second)
        result.first->second = {};
    // The one-buffer leaky raw queue can drop any input before its next probe.
    if (stamps.size() > 512)
        stamps.erase(stamps.begin());
    return result.second;
}
static Stamp take(Stamps& stamps, GstClockTime pts) {
    const auto node = stamps.extract(pts);
    return node ? node.mapped() : Stamp{};
}
struct Metrics {
    std::mutex lock;
    double start, end;
    unsigned source = 0, encoded = 0, keys = 0;
    unsigned total[3] = {};
    unsigned accepted = 0, dropped_before_encoder = 0, encoder_peak = 0, tagged_outputs = 0;
    unsigned queue_overruns = 0;
    const unsigned encoder_limit;
    bool bad_encoder_pts = false;
    GstClockTime media_begin = 0;
    uint64_t bytes = 0;
    double last_unique = 0;
    GstClockTime desktop = GST_CLOCK_TIME_NONE, last_encoded_desktop = GST_CLOCK_TIME_NONE;
    std::vector<double> fresh, unique_interval, enc_ms, raw_to_input, present_to_output;
    Stamps captured, entered;
    bool request_pixels = false;
    std::condition_variable pixels_ready;
    std::unique_ptr<GstBuffer, decltype(&gst_buffer_unref)> snapshot{nullptr, gst_buffer_unref};
    Metrics(double begin, double finish, unsigned limit = 0) : start(begin), end(finish), encoder_limit(limit) {}
};
enum class Stage { Source, In, Out };
struct Probe {
    Metrics& data;
    Stage stage;
    GstSegment segment;
    GstCaps* ref;
};
static GstPadProbeReturn observe(GstPad*, GstPadProbeInfo* info, gpointer arg) {
    auto& p = *static_cast<Probe*>(arg);
    if (GST_PAD_PROBE_INFO_TYPE(info) & GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM) {
        auto* e = GST_PAD_PROBE_INFO_EVENT(info);
        if (GST_EVENT_TYPE(e) == GST_EVENT_SEGMENT)
            gst_event_copy_segment(e, &p.segment);
        return GST_PAD_PROBE_OK;
    }
    auto* b = GST_PAD_PROBE_INFO_BUFFER(info);
    if (!b)
        return GST_PAD_PROBE_OK;
    auto& m = p.data;
    GstClockTime pts = GST_BUFFER_PTS(b);
    if (p.segment.format == GST_FORMAT_TIME && GST_CLOCK_TIME_IS_VALID(pts))
        pts = gst_segment_to_running_time(&p.segment, GST_FORMAT_TIME, pts);
    std::lock_guard<std::mutex> guard(m.lock);
    const double now = seconds();
    const bool timed = now >= m.start && now < m.end &&
                       (!m.media_begin || (GST_CLOCK_TIME_IS_VALID(pts) && pts >= m.media_begin));
    ++m.total[static_cast<unsigned>(p.stage)];
    if (p.stage == Stage::Source) {
        if (m.request_pixels) {
            m.snapshot.reset(gst_buffer_ref(b));
            m.request_pixels = false;
            m.pixels_ready.notify_one();
        }
        m.source += timed;
        if (auto* meta = gst_buffer_get_reference_timestamp_meta(b, p.ref)) {
            m.desktop = meta->timestamp;
            if (timed) {
                double age = qpc_ms() - double(m.desktop) / GST_MSECOND;
                if (age >= 0)
                    m.fresh.push_back(age);
                if (m.last_unique)
                    m.unique_interval.push_back((now - m.last_unique) * 1000);
                m.last_unique = now;
            }
        }
        remember(m.captured, pts, {now, m.desktop});
    } else if (p.stage == Stage::In) {
        auto from = take(m.captured, pts);
        // Bound raw inputs only after the encoder has produced its first picture.
        // A timestamp mismatch invalidates this experimental run and lets it drain.
        if (m.encoder_limit && m.total[2] && !m.bad_encoder_pts && m.entered.size() >= m.encoder_limit) {
            m.dropped_before_encoder += timed;
            return GST_PAD_PROBE_DROP;
        }
        if (!remember(m.entered, pts, {now, from.desktop}))
            m.bad_encoder_pts = true;
        if (timed) {
            ++m.accepted;
            m.encoder_peak = std::max(m.encoder_peak, static_cast<unsigned>(m.entered.size()));
            if (std::isfinite(from.seen))
                m.raw_to_input.push_back(1000 * (now - from.seen));
        }
    } else {
        const auto from = take(m.entered, pts);
        if (!std::isfinite(from.seen))
            m.bad_encoder_pts = true;
        const bool tagged = GST_CLOCK_TIME_IS_VALID(from.desktop);
        const bool first_output = tagged && (!GST_CLOCK_TIME_IS_VALID(m.last_encoded_desktop) ||
                                             from.desktop > m.last_encoded_desktop);
        if (first_output)
            m.last_encoded_desktop = from.desktop;
        if (timed) {
            ++m.encoded;
            m.bytes += gst_buffer_get_size(b);
            if (!GST_BUFFER_FLAG_IS_SET(b, GST_BUFFER_FLAG_DELTA_UNIT))
                ++m.keys;
            if (std::isfinite(from.seen))
                m.enc_ms.push_back(1000 * (now - from.seen));
            m.tagged_outputs += tagged;
            if (first_output)
                m.present_to_output.push_back(qpc_ms() - double(from.desktop) / GST_MSECOND);
        }
    }
    return GST_PAD_PROBE_OK;
}
struct Tap {
    GstPad* pad;
    gulong id;
    Probe probe;
    Tap(GstElement* e, const char* name, Metrics& m, Stage s)
        : pad(gst_element_get_static_pad(e, name)),
          probe{m, s, {}, gst_caps_from_string("timestamp/x-zet-dxgi-qpc")} {
        require(pad != nullptr, "Missing measurement pad");
        gst_segment_init(&probe.segment, GST_FORMAT_TIME);
        id = gst_pad_add_probe(pad,
                               GstPadProbeType(GST_PAD_PROBE_TYPE_BUFFER | GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM),
                               observe, &probe, nullptr);
    }
    ~Tap() {
        gst_pad_remove_probe(pad, id);
        gst_object_unref(pad);
        gst_caps_unref(probe.ref);
    }
};
// Stop streaming threads before pad observers go out of scope, also on exceptions.
struct Stop {
    GstElement* p;
    ~Stop() { gst_element_set_state(p, GST_STATE_NULL); }
};
static void queue_overrun(GstElement*, gpointer data) {
    auto& m = *static_cast<Metrics*>(data);
    std::lock_guard<std::mutex> lock(m.lock);
    const double now = seconds();
    m.queue_overruns += now >= m.start && now < m.end;
}
static guint64 counter(GstElement* source, const char* property, const char* key) {
    GstStructure* s = nullptr;
    g_object_get(source, property, &s, nullptr);
    if (!s)
        throw std::runtime_error(std::string("Inactive capture backend: ") + property);
    guint64 v = 0;
    bool ok = gst_structure_get_uint64(s, key, &v);
    gst_structure_free(s);
    require(ok, "Capture counter is missing");
    return v;
}
struct Recovery {
    bool hevc;
    std::atomic<double> encoded_idr_time{0};
};
static GstPadProbeReturn find_idr(GstPad*, GstPadProbeInfo* info, gpointer arg) {
    auto& check = *static_cast<Recovery*>(arg);
    auto* buf = GST_PAD_PROBE_INFO_BUFFER(info);
    if (!buf || GST_BUFFER_FLAG_IS_SET(buf, GST_BUFFER_FLAG_DELTA_UNIT))
        return GST_PAD_PROBE_OK;
    GstMapInfo bytes{};
    if (gst_buffer_map(buf, &bytes, GST_MAP_READ)) {
        for (size_t n = 2; n + 1 < bytes.size; ++n) {
            if (bytes.data[n - 2] || bytes.data[n - 1] || bytes.data[n] != 1)
                continue;
            unsigned type = check.hevc ? (bytes.data[n + 1] >> 1) & 63 : bytes.data[n + 1] & 31;
            if (check.hevc ? (type == 19 || type == 20) : type == 5) {
                check.encoded_idr_time.store(seconds());
                break;
            }
        }
        gst_buffer_unmap(buf, &bytes);
    }
    return GST_PAD_PROBE_OK;
}
using CursorPixels = std::array<std::vector<uint32_t>, 2>;
// Read two small regions only after the latency pass, while the fixture is frozen.
// D3D11 pads can return an image with the pointer already composed into the desktop.
static bool cursor_regions(GstBuffer* buffer, const GstVideoInfo& info, const RECT& screen, POINT a, POINT b,
                           CursorPixels& regions) {
    if (info.width != screen.right - screen.left || info.height != screen.bottom - screen.top)
        return false;
    const auto fmt = GST_VIDEO_INFO_FORMAT(&info);
    if (fmt != GST_VIDEO_FORMAT_BGRA && fmt != GST_VIDEO_FORMAT_BGRx &&
        fmt != GST_VIDEO_FORMAT_RGBA && fmt != GST_VIDEO_FORMAT_RGBx)
        return false;
    constexpr LONG radius = 48;
    for (auto& region : regions)
        region.reserve(4 * radius * radius);
    GstVideoFrame v{};
    if (!gst_video_frame_map(&v, &info, buffer, GST_MAP_READ))
        return false;
    const gint stride = GST_VIDEO_FRAME_PLANE_STRIDE(&v, 0);
    const auto* base = static_cast<const guint8*>(GST_VIDEO_FRAME_PLANE_DATA(&v, 0));
    if (stride >= 4 * info.width) {
        unsigned id = 0;
        for (const auto& center : {a, b}) {
            auto& dst = regions[id++];
            const LONG bottom = std::min(screen.bottom, center.y + radius);
            const LONG right = std::min(screen.right, center.x + radius);
            for (LONG y = std::max(screen.top, center.y - radius); y < bottom; ++y) {
                const auto* row = base + size_t(y - screen.top) * stride;
                for (LONG x = std::max(screen.left, center.x - radius); x < right; ++x) {
                    const auto* px = row + (x - screen.left) * 4;
                    dst.push_back(px[0] | (uint32_t(px[1]) << 8) | (uint32_t(px[2]) << 16));
                }
            }
        }
    }
    gst_video_frame_unmap(&v);
    return !regions[0].empty() && !regions[1].empty();
}
static bool read_cursor_pixels(Metrics& metrics, GstPad* pad, const RECT& screen, POINT a, POINT b,
                               CursorPixels& regions) {
    std::unique_lock<std::mutex> lock(metrics.lock);
    metrics.request_pixels = true;
    if (!metrics.pixels_ready.wait_for(lock, std::chrono::seconds(1), [&] { return bool(metrics.snapshot); })) {
        metrics.request_pixels = false;
        return false;
    }
    auto buffer = std::move(metrics.snapshot);
    lock.unlock();
    GstCaps* caps = gst_pad_get_current_caps(pad);
    GstVideoInfo info{};
    bool known = caps && gst_video_info_from_caps(&info, caps);
    if (caps)
        gst_caps_unref(caps);
    return known && cursor_regions(buffer.get(), info, screen, a, b, regions);
}
struct PointerMove {
    HWND hwnd;
    POINT from, to;
    bool moved = false;
    bool at(POINT p) const {
        POINT actual{};
        return GetCursorPos(&actual) && actual.x == p.x && actual.y == p.y && WindowFromPoint(actual) == hwnd;
    }
    bool restore() {
        if (!moved)
            return false;
        moved = false;
        return at(to) && SetCursorPos(from.x, from.y);
    }
    ~PointerMove() { restore(); }
};
struct CursorEvidence {
    bool moved = false;
    bool missing_pixels = false;
    uint64_t cursor = 0, desktop = 0, repeated = 0;
    const char* status = "pointer-outside-fixture";
};
static CursorEvidence test_pointer(Scene& scene, const Monitor& monitor, GstElement* source, Metrics& metrics,
                                   GstPad* source_pad) {
    CursorEvidence result;
    CURSORINFO ci{sizeof(ci)};
    if (!GetCursorInfo(&ci) || WindowFromPoint(ci.ptScreenPos) != scene.hwnd)
        return result;
    if (!(ci.flags & CURSOR_SHOWING)) {
        result.status = "pointer-hidden";
        return result;
    }
    const RECT& screen = monitor.info.rcMonitor;
    PointerMove pointer{scene.hwnd, ci.ptScreenPos, ci.ptScreenPos};
    pointer.to.x += pointer.from.x - screen.left < (screen.right - screen.left) / 2 ? 128 : -128;
    if (!PtInRect(&screen, pointer.to) || WindowFromPoint(pointer.to) != scene.hwnd)
        return result;
    CursorPixels original, moved, restored;
    auto snapshot = [&](CursorPixels& regions) {
        return read_cursor_pixels(metrics, source_pad, screen, pointer.from, pointer.to, regions);
    };
    const bool got_original = snapshot(original);
    auto count = [&](const char* name) { return counter(source, "dxgi-capture-stats", name); };
    const auto cursor = count("cursor-only-frames"), desktop = count("desktop-frames");
    const auto repeat = count("repeated-frames");
    if (!pointer.at(pointer.from) || !SetCursorPos(pointer.to.x, pointer.to.y)) {
        result.status = "pointer-move-unavailable";
        return result;
    }
    result.moved = pointer.moved = true;
    Sleep(300); // Covers one idle heartbeat on a monitor that issues no pointer-only updates.
    const bool got_moved = snapshot(moved);
    result.cursor = count("cursor-only-frames") - cursor;
    result.desktop = count("desktop-frames") - desktop;
    result.repeated = count("repeated-frames") - repeat;
    if (!pointer.restore()) {
        result.status = "pointer-position-changed";
        return result;
    }
    Sleep(300);
    const bool got_restored = snapshot(restored);
    if (!GetCursorInfo(&ci) || !(ci.flags & CURSOR_SHOWING) || !pointer.at(pointer.from))
        result.status = "pointer-position-changed";
    else if (!got_original || !got_moved || !got_restored)
        result.status = "source-readback-unavailable";
    else if (original != restored)
        result.status = "background-changed-or-pointer-did-not-return";
    else if (original[0] != moved[0] && original[1] != moved[1])
        result.status = "visible-at-both-positions";
    else {
        result.status = "motion-not-confirmed-in-source-pixels";
        result.missing_pixels = true;
    }
    return result;
}
struct IdleCheck {
    bool idr_ok = true, cursor_missing = false;
};
static IdleCheck check_idle(Pipeline& pipe,
                       Scene& scene,
                       const Monitor& monitor,
                       GstElement* source,
                       GstElement* enc,
                       Recovery& recovery,
                       const std::string& method, const Options& o,
                       Metrics& m, GstPad* source_pad) {
    scene.moving.store(false);
    auto wait = [&](double duration) {
        double until = seconds() + duration;
        do {
            pipe.check();
            require(!scene.stop.load(), "Benchmark cancelled");
            require(same_monitor(monitor), "Display layout changed during the benchmark");
            Sleep(5);
        } while (seconds() < until);
    };
    constexpr const char* prop = "dxgi-capture-stats";
    wait(.4);
    auto measure = [&](const char* key) { return counter(source, prop, key); };
    auto fresh = measure("desktop-frames"), cursor = measure("cursor-only-frames"),
         repeat = measure("repeated-frames");
    double begin = seconds();
    wait(1.1);
    double idle_seconds = seconds() - begin;
    fresh = measure("desktop-frames") - fresh;
    cursor = measure("cursor-only-frames") - cursor;
    repeat = measure("repeated-frames") - repeat;
    auto pointer = test_pointer(scene, monitor, source, m, source_pad);
    Object sink(pipe.named("out"));
    GstPad* encoded = gst_element_get_static_pad(sink.ptr, "sink");

    gulong id = gst_pad_add_probe(encoded, GST_PAD_PROBE_TYPE_BUFFER, find_idr, &recovery, nullptr);
    GstPad* output = gst_element_get_static_pad(enc, "src");
    double requested = seconds();
    bool accepted =
        gst_pad_send_event(output, gst_video_event_new_upstream_force_key_unit(GST_CLOCK_TIME_NONE, TRUE, 1));
    g_object_set(source, "dxgi-refresh", TRUE, nullptr);
    gst_object_unref(output);
    while (seconds() - requested < 1.5 && recovery.encoded_idr_time.load() < requested && !scene.stop.load())
        Sleep(3);
    double got = recovery.encoded_idr_time.load();
    gst_pad_remove_probe(encoded, id);
    gst_object_unref(encoded);
    pipe.check();
    require(!scene.stop.load(), "Benchmark cancelled");
    printf(
        "{\"kind\":\"idle\",\"mode\":%s,\"fpsTarget\":%d,\"encoderMaxInFlight\":%u,\"round\":%u,"
        "\"durationSec\":%.3f,\"desktopUpdates\":%llu,\"cursorUpdates\":%"
        "llu,\"staticRepeats\":%llu,\"cursorMovedOnFixture\":%s,\"cursorOnlyUpdatesAfterMove\":%s,"
        "\"desktopUpdatesAfterMove\":%s,\"repeatsAfterMove\":%s,\"cursorPixelCheck\":%s,"
        "\"keyRequestAccepted\":%s,\"requestedIdrMs\":%s}\n",
        quoted(method).c_str(), o.fps, o.encoder_limit, o.round, idle_seconds,
        (unsigned long long)fresh, (unsigned long long)cursor, (unsigned long long)repeat,
        pointer.moved ? "true" : "false", pointer.moved ? std::to_string(pointer.cursor).c_str() : "null",
        pointer.moved ? std::to_string(pointer.desktop).c_str() : "null",
        pointer.moved ? std::to_string(pointer.repeated).c_str() : "null", quoted(pointer.status).c_str(),
        accepted ? "true" : "false", value(got >= requested ? 1000 * (got - requested) : NAN).c_str());
    fflush(stdout);
    return {accepted && got >= requested, pointer.missing_pixels};
}
static void capture(const Options& o,
                    const std::string& method,
                    const char* preset,
                    const Monitor& monitor,
                    Scene& scene) {
    scene.alive();
    scene.moving.store(true);
    bool window = method == "window", event = method == "event";
    std::string selection = window
                                ? "capture-api=wgc show-border=false window-capture-mode=client window-handle=" +
                                      std::to_string((uintptr_t)scene.hwnd)
                                : "capture-api=dxgi monitor-handle=" + std::to_string((uintptr_t)monitor.id);
    std::string graph = "d3d11screencapturesrc name=source show-cursor=true strict-capture-api=true " + selection +
                        " qa-dxgi-event=" + (event ? "true" : "false") +
                        " ! video/x-raw(memory:D3D11Memory),framerate=" + std::to_string(o.fps) +
                        "/1 ! queue name=captured max-size-buffers=1 max-size-time=0 max-size-bytes=0 leaky=downstream ! "
                        "d3d11convert ! video/x-raw(memory:D3D11Memory),format=NV12,width=" +
                        std::to_string(o.width) + ",height=" + std::to_string(o.height) +
                        ",pixel-aspect-ratio=1/1 ! " + encoder(o, preset) +
                        " ! fakesink name=out async=false sync=false";
    Pipeline pipe(graph);
    Object src(pipe.named("source")), enc(pipe.named("enc")), queue(pipe.named("captured"));
    // Warm up after the first capture so loading the driver is outside the measured interval.
    Metrics m(INFINITY, INFINITY, o.encoder_limit);
    Tap a(src.ptr, "src", m, Stage::Source), b(enc.ptr, "sink", m, Stage::In), c(enc.ptr, "src", m, Stage::Out);
    g_signal_connect(queue.ptr, "overrun", G_CALLBACK(queue_overrun), &m);
    Recovery recovery{o.codec == "h265"};
    Stop stopper{pipe.ptr};
    const char* prop = window ? "wgc-capture-stats" : "dxgi-capture-stats";
    const double opened = seconds();
    unsigned draw_open = scene.draws.load();
    bool active = false;
    auto startup = [&](const char* reason) {
        GstState current = GST_STATE_VOID_PENDING, pending = GST_STATE_VOID_PENDING;
        gst_element_get_state(pipe.ptr, &current, &pending, 0);
        GstStructure* stats = nullptr;
        g_object_get(src.ptr, prop, &stats, nullptr);
        guint hr = 0, polls = 0, waits = 0, recoveries = 0;
        bool has_hr = false;
        std::string where;
        if (stats) {
            const char* stage = gst_structure_get_string(stats, "capture-stage");
            if (stage)
                where = stage;
            has_hr = gst_structure_get_uint(stats, "last-acquire-hr", &hr);
            gst_structure_get_uint(stats, "acquire-attempts", &polls);
            gst_structure_get_uint(stats, "unseeded-polls", &waits);
            gst_structure_get_uint(stats, "capture-retries", &recoveries);
            gst_structure_free(stats);
        }
        std::lock_guard<std::mutex> lock(m.lock);
        printf(
            "{\"kind\":\"startup\",\"mode\":%s,\"preset\":%s,\"fpsTarget\":%d,\"encoderMaxInFlight\":%u,\"round\":%u,"
            "\"status\":%s,\"elapsedMs\":%.3f,"
            "\"draws\":%u,\"source\":%u,\"convertOut\":%u,\"encoded\":%u,\"state\":%s,\"pending\":%s,"
            "\"dxgiStage\":%s,\"lastHresult\":%s,\"polls\":%u,\"unseededPolls\":%u,\"recoveries\":%u,"
            "\"busWarning\":%s}\n",
            quoted(method).c_str(), quoted(preset).c_str(), o.fps, o.encoder_limit, o.round, quoted(reason).c_str(),
            (seconds() - opened) * 1000, scene.draws.load() - draw_open, m.total[0], m.total[1], m.total[2],
            quoted(gst_element_state_get_name(current)).c_str(),
            quoted(gst_element_state_get_name(pending)).c_str(), where.empty() ? "null" : quoted(where).c_str(),
            has_hr ? quoted(hex_hr(hr)).c_str() : "null", polls, waits, recoveries, quoted(pipe.warning).c_str());
        fflush(stdout);
    };
    try {
        pipe.start();
        while (seconds() - opened < 8) {
            scene.alive();
            pipe.check();
            {
                std::lock_guard<std::mutex> lock(m.lock);
                active = m.total[2] != 0;
            }
            if (active)
                break;
            Sleep(10);
        }
    } catch (const std::exception& err) {
        startup(err.what());
        throw;
    }
    startup(active ? "first-encoded" : "timeout");
    require(active, "No first encoded picture in eight seconds; see startup record");
    auto keep_running = [&]() {
        scene.alive();
        pipe.check();
        require(same_monitor(monitor), "Display layout changed during the benchmark");
    };
    const double warm_end = seconds() + 2;
    while (seconds() < warm_end) {
        keep_running();
        Sleep(5);
    }
    const auto before = counter(src.ptr, prop, window ? "arrivals" : "repeated-frames");
    const unsigned first_draw = scene.draws.load();
    {
        std::lock_guard<std::mutex> lock(m.lock);
        m.start = seconds();
    }
    const double deadline = m.start + o.duration;
    while (seconds() < deadline) {
        keep_running();
        Sleep(3);
    }
    {
        std::lock_guard<std::mutex> lock(m.lock);
        m.end = seconds();
    }
    const double duration = m.end - m.start;
    const unsigned last_draw = scene.draws.load();
    const auto after = counter(src.ptr, prop, window ? "arrivals" : "repeated-frames");
    IdleCheck idle;
    if (!window && o.idle_check)
        idle = check_idle(pipe, scene, monitor, src.ptr, enc.ptr, recovery, method, o, m, a.pad);
    double stop_begin = seconds();
    auto stopped = gst_element_set_state(pipe.ptr, GST_STATE_NULL);
    printf("{\"kind\":\"stop\",\"mode\":%s,\"fpsTarget\":%d,\"encoderMaxInFlight\":%u,\"round\":%u,"
           "\"elapsedMs\":%.3f,\"stopped\":%s}\n", quoted(method).c_str(), o.fps, o.encoder_limit, o.round,
           (seconds() - stop_begin) * 1000, stopped == GST_STATE_CHANGE_SUCCESS ? "true" : "false");
    require(stopped == GST_STATE_CHANGE_SUCCESS, "Capture did not stop cleanly");
    require(m.encoded > 0 && !m.enc_ms.empty() && last_draw > first_draw,
            "No timed encoded frames or the local scene did not update");
    if (!window)
        require(!m.fresh.empty(), "DXGI did not return a fresh desktop image");
    printf(
        "{\"kind\":\"capture\",\"mode\":%s,\"preset\":%s,\"display\":%s,\"durationSec\":%.6f,\"fpsTarget\":%d,"
        "\"codec\":%s,\"width\":%d,\"height\":%d,\"bitrateTargetMbps\":%d,\"sceneDrawFps\":%.2f,\"sourceFps\":%."
        "2f,\"encodedFps\":%.2f,\"actualMbps\":%.3f,\"uniqueDesktopFps\":%s,\"wgcArrivals\":%s,\"repeats\":%s,"
        "\"captureAgeP50ms\":%s,\"captureAgeP95ms\":%s,\"uniqueIntervalP95ms\":%s,\"encoderP50ms\":%s,"
        "\"encoderP95ms\":%s,\"timedEncodedFrames\":%zu,\"encoderMaxInFlight\":%u,\"round\":%u,"
        "\"encoderInputFps\":%.2f,\"rawQueueOverruns\":%u,\"droppedBeforeEncoder\":%u,\"peakInFlight\":%s,"
        "\"sourceToEncoderInputP95ms\":%s,\"taggedEncodedFrames\":%u,\"encoderPtsMatched\":%s,"
        "\"uniqueEncodedFps\":%s,\"presentToEncodedP95ms\":%s}\n",
        quoted(method).c_str(), quoted(preset).c_str(), quoted(monitor.info.szDevice).c_str(), duration, o.fps,
        quoted(o.codec).c_str(), o.width, o.height, o.mbps, double(last_draw - first_draw) / duration,
        double(m.source) / duration, double(m.encoded) / duration, 8. * double(m.bytes) / (1e6 * duration),
        window ? "null" : value(double(m.fresh.size()) / duration).c_str(),
        window ? std::to_string(after - before).c_str() : "null",
        window ? "null" : std::to_string(after - before).c_str(), value(percentile(m.fresh, .5)).c_str(),
        value(percentile(m.fresh, .95)).c_str(), value(percentile(m.unique_interval, .95)).c_str(),
        value(percentile(m.enc_ms, .5)).c_str(), value(percentile(m.enc_ms, .95)).c_str(), m.enc_ms.size(),
        o.encoder_limit, o.round, m.accepted / duration, m.queue_overruns, m.dropped_before_encoder,
        m.bad_encoder_pts ? "null" : std::to_string(m.encoder_peak).c_str(),
        value(percentile(m.raw_to_input, .95)).c_str(), m.tagged_outputs, m.bad_encoder_pts ? "false" : "true",
        m.tagged_outputs == m.encoded ? value(m.present_to_output.size() / duration).c_str() : "null",
        value(percentile(m.present_to_output, .95)).c_str());
    fflush(stdout);
    require(idle.idr_ok, "No requested IDR was observed while the fixture was still");
    require(!idle.cursor_missing, "Moving the visible pointer did not change both captured regions on the frozen fixture");
    require(!o.encoder_limit || !m.bad_encoder_pts, "Encoder timestamps could not verify the in-flight limit");
}

// Quality uses an entirely synthetic NV12 reference, so it does not read the desktop.
// It is a different pass from latency: readback and reference comparison cannot skew capture timings.
struct Generator {
    Options opt;
    GstVideoInfo info{};
    int next = 0, frames;
    std::vector<unsigned char> field;
    explicit Generator(const Options& o) : opt(o), frames(4 * o.fps), field(1024 * 256) {
        gst_video_info_set_format(&info, GST_VIDEO_FORMAT_NV12, o.width, o.height);
        for (int y = 0; y < 256; ++y)
            for (int x = 0; x < 1024; ++x)
                field[y * 1024 + x] = static_cast<unsigned char>(pattern(x % 512, y));
    }
    const unsigned char* ref(int x, int y, int index) const {
        return &field[((y + index) % 256) * 1024 + ((x + 3 * index) % 512)];
    }
};
static void feed(GstAppSrc* src, guint, gpointer user) {
    auto& g = *static_cast<Generator*>(user);
    int i = g.next;
    if (i >= g.frames) {
        gst_app_src_end_of_stream(src);
        return;
    }
    GstBuffer* buf = gst_buffer_new_allocate(nullptr, g.info.size, nullptr);
    if (!buf) {
        gst_app_src_end_of_stream(src);
        return;
    }
    GstVideoFrame image{};
    if (!gst_video_frame_map(&image, &g.info, buf, GST_MAP_WRITE)) {
        gst_buffer_unref(buf);
        gst_app_src_end_of_stream(src);
        return;
    }
    auto* luma = static_cast<unsigned char*>(GST_VIDEO_FRAME_PLANE_DATA(&image, 0));
    auto* chroma = static_cast<unsigned char*>(GST_VIDEO_FRAME_PLANE_DATA(&image, 1));
    for (int y = 0; y < g.opt.height; ++y) {
        auto* row = luma + y * GST_VIDEO_FRAME_PLANE_STRIDE(&image, 0);
        for (int x = 0; x < g.opt.width; x += 512)
            memcpy(row + x, g.ref(x, y, i), std::min(512, g.opt.width - x));
    }
    for (int y = 0; y < g.opt.height / 2; ++y) {
        auto* row = chroma + y * GST_VIDEO_FRAME_PLANE_STRIDE(&image, 1);
        memset(row, 128, g.opt.width);
    }
    gst_video_frame_unmap(&image);
    GST_BUFFER_PTS(buf) = gst_util_uint64_scale(i, GST_SECOND, g.opt.fps);
    GST_BUFFER_DURATION(buf) = gst_util_uint64_scale(i + 1, GST_SECOND, g.opt.fps) - GST_BUFFER_PTS(buf);
    ++g.next;
    gst_app_src_push_buffer(src, buf);
}
static void quality(const Options& o, const char* preset) {
    const std::string caps = "video/x-raw,format=NV12,width=" + std::to_string(o.width) +
                             ",height=" + std::to_string(o.height) + ",framerate=" + std::to_string(o.fps) +
                             "/1,colorimetry=bt709";
    Pipeline pipe("appsrc name=raw format=time block=true max-bytes=0 max-buffers=2 caps=\"" + caps +
                  "\" ! d3d11upload ! video/x-raw(memory:D3D11Memory) ! " + encoder(o, preset) + " ! d3d11" +
                  o.codec +
                  "dec ! d3d11download ! video/x-raw,format=NV12 ! appsink name=out sync=false max-buffers=2 "
                  "wait-on-eos=false");
    Object src(pipe.named("raw")), out(pipe.named("out")), enc(pipe.named("enc"));
    Generator gen(o);
    GstAppSrcCallbacks cb{};
    cb.need_data = feed;
    gst_app_src_set_callbacks(GST_APP_SRC(src.ptr), &cb, &gen, nullptr);
    Metrics m(0, INFINITY);
    m.media_begin = 2 * GST_SECOND;
    Tap in(enc.ptr, "sink", m, Stage::In), coded(enc.ptr, "src", m, Stage::Out);
    Stop stopper{pipe.ptr};
    pipe.start();
    std::vector<bool> seen(gen.frames);
    uint64_t sq = 0, n = 0;
    double deadline = seconds() + 20;
    while (true) {
        GstSample* sample = gst_app_sink_try_pull_sample(GST_APP_SINK(out.ptr), 100 * GST_MSECOND);
        if (!sample) {
            pipe.check();
            if (gst_app_sink_is_eos(GST_APP_SINK(out.ptr)))
                break;
            require(seconds() < deadline, "Timed out waiting for the hardware decoder");
            continue;
        }
        deadline = seconds() + 10;
        GstBuffer* buf = gst_sample_get_buffer(sample);
        const GstSegment* seg = gst_sample_get_segment(sample);
        guint64 pts = gst_segment_to_running_time(seg, GST_FORMAT_TIME, GST_BUFFER_PTS(buf));
        guint64 idx =
            GST_CLOCK_TIME_IS_VALID(pts) ? gst_util_uint64_scale_round(pts, o.fps, GST_SECOND) : G_MAXUINT64;
        GstVideoInfo info{};
        GstVideoFrame v{};
        bool valid = idx < seen.size() && !seen[size_t(idx)] &&
                     gst_video_info_from_caps(&info, gst_sample_get_caps(sample)) &&
                     GST_VIDEO_INFO_FORMAT(&info) == GST_VIDEO_FORMAT_NV12 &&
                     GST_VIDEO_INFO_WIDTH(&info) == o.width && GST_VIDEO_INFO_HEIGHT(&info) == o.height &&
                     gst_video_frame_map(&v, &info, buf, GST_MAP_READ);
        if (!valid) {
            gst_sample_unref(sample);
            throw std::runtime_error("Decoded picture has an unexpected timestamp or size");
        }
        seen[size_t(idx)] = true;
        if (idx < 2u * o.fps) {
            gst_video_frame_unmap(&v);
            gst_sample_unref(sample);
            continue;
        }
        auto* y0 = static_cast<const unsigned char*>(GST_VIDEO_FRAME_PLANE_DATA(&v, 0));
        for (int y = (int(idx) / 4) % 4; y < o.height; y += 4) {
            auto* row = y0 + y * GST_VIDEO_FRAME_PLANE_STRIDE(&v, 0);
            for (int x = int(idx) % 4; x < o.width; x += 4) {
                int d = int(row[x]) - int(*gen.ref(x, y, int(idx)));
                sq += unsigned(d * d);
                ++n;
            }
        }
        gst_video_frame_unmap(&v);
        gst_sample_unref(sample);
    }
    gst_element_set_state(pipe.ptr, GST_STATE_NULL);
    require(std::find(seen.begin(), seen.end(), false) == seen.end() && m.encoded == seen.size() / 2 && n > 0,
            "Quality comparison lost frames");
    printf(
        "{\"kind\":\"quality\",\"scene\":\"synthetic-moving-luma\",\"warmupSec\":2,\"durationSec\":2,\"preset\":%"
        "s,\"codec\":%s,\"fpsTarget\":%d,"
        "\"width\":%d,\"height\":%d,\"bitrateTargetMbps\":%d,\"actualMbps\":%.3f,\"frames\":%zu,\"lumaSamples\":%"
        "llu,\"squaredError\":%llu,\"lumaPsnrDb\":%s}\n",
        quoted(preset).c_str(), quoted(o.codec).c_str(), o.fps, o.width, o.height, o.mbps, 8. * m.bytes / 2e6,
        seen.size() / 2, static_cast<unsigned long long>(n), static_cast<unsigned long long>(sq),
        value(sq ? 10 * log10(255. * 255. * n / sq) : INFINITY).c_str());
    fflush(stdout);
}
static bool factory(const std::string& name) {
    auto* f = gst_element_factory_find(name.c_str());
    if (!f)
        return false;
    gst_object_unref(f);
    return true;
}
static void environment(const Monitor& mon, bool patched, bool nv) {
    DISPLAY_DEVICEA d{};
    d.cb = sizeof(d);
    std::string gpu;
    for (DWORD i = 0; EnumDisplayDevicesA(nullptr, i, &d, 0); ++i)
        if (strcmp(d.DeviceName, mon.info.szDevice) == 0) {
            gpu = d.DeviceString;
            break;
        }
    DEVMODEA mode{};
    mode.dmSize = sizeof(mode);
    bool known =
        EnumDisplaySettingsA(mon.info.szDevice, ENUM_CURRENT_SETTINGS, &mode) && mode.dmDisplayFrequency > 1;
    gchar* version = gst_version_string();
    printf(
        "{\"kind\":\"environment\",\"gstVersion\":%s,\"display\":%s,\"adapter\":%s,\"monitorHz\":%s,"
        "\"monitorWidth\":%ld,\"monitorHeight\":%ld,\"qaPlugin\":%s,\"nvencFactory\":%s}\n",
        quoted(version).c_str(), quoted(mon.info.szDevice).c_str(), quoted(gpu).c_str(),
        known ? std::to_string(mode.dmDisplayFrequency).c_str() : "null",
        mon.info.rcMonitor.right - mon.info.rcMonitor.left, mon.info.rcMonitor.bottom - mon.info.rcMonitor.top,
        patched ? "true" : "false", nv ? "true" : "false");
    g_free(version);
    fflush(stdout);
}
static void check_frame_probes() {
    Metrics m(0, INFINITY, 2);
    GstCaps* ref = gst_caps_from_string("timestamp/x-zet-dxgi-qpc");
    auto observe_frame = [&](Stage stage, GstClockTime pts, GstClockTime desktop = GST_CLOCK_TIME_NONE) {
        Probe probe{m, stage, {}, ref};
        gst_segment_init(&probe.segment, GST_FORMAT_TIME);
        auto* buffer = gst_buffer_new();
        GST_BUFFER_PTS(buffer) = pts;
        if (GST_CLOCK_TIME_IS_VALID(desktop))
            gst_buffer_add_reference_timestamp_meta(buffer, ref, desktop, GST_CLOCK_TIME_NONE);
        GstPadProbeInfo info{};
        info.type = GST_PAD_PROBE_TYPE_BUFFER;
        info.data = buffer;
        auto ret = observe(nullptr, &info, &probe);
        gst_buffer_unref(buffer);
        return ret;
    };
    observe_frame(Stage::Source, 0, 100);
    observe_frame(Stage::In, 0);
    observe_frame(Stage::Out, 0);
    for (unsigned i = 1; i < 4; ++i) {
        observe_frame(Stage::Source, i, 100 + i);
        require(observe_frame(Stage::In, i) == (i == 3 ? GST_PAD_PROBE_DROP : GST_PAD_PROBE_OK),
                "In-flight limit did not apply to raw pictures");
    }
    observe_frame(Stage::Out, 1);
    observe_frame(Stage::Out, 2);
    // The first encoded copy of desktop 103 is new even though the original input was dropped.
    for (unsigned i : {4, 5}) {
        observe_frame(Stage::Source, i);
        observe_frame(Stage::In, i);
        observe_frame(Stage::Out, i);
    }
    require(!m.bad_encoder_pts && m.encoder_peak == 2 && m.dropped_before_encoder == 1 &&
                m.accepted == 5 && m.encoded == 5 && m.tagged_outputs == 5 && m.present_to_output.size() == 4,
            "Encoded desktop identity or in-flight accounting failed");
    observe_frame(Stage::In, 6);
    observe_frame(Stage::In, 6);
    require(m.bad_encoder_pts, "Duplicate PTS enabled an unverified in-flight limit");
    gst_caps_unref(ref);

    GstVideoInfo info{};
    gst_video_info_set_format(&info, GST_VIDEO_FORMAT_BGRA, 256, 64);
    auto* surface = gst_buffer_new_allocate(nullptr, info.size, nullptr);
    gst_buffer_memset(surface, 0, 0, info.size);
    RECT screen{-256, -64, 0, 0};
    POINT a{-210, -52}, b{-82, -52};
    CursorPixels baseline, moved, restored;
    require(cursor_regions(surface, info, screen, a, b, baseline), "Could not map cursor test regions");
    const uint8_t color[] = {10, 20, 30, 0}, alpha[] = {0, 0, 0, 255};
    for (auto p : {a, b})
        gst_buffer_fill(surface, size_t(p.y - screen.top) * info.stride[0] + (p.x - screen.left) * 4, color, 4);
    require(cursor_regions(surface, info, screen, a, b, moved) &&
                baseline[0] != moved[0] && baseline[1] != moved[1], "Cursor region moved to an incorrect location");
    for (auto p : {a, b})
        gst_buffer_fill(surface, size_t(p.y - screen.top) * info.stride[0] + (p.x - screen.left) * 4, alpha, 4);
    require(cursor_regions(surface, info, screen, a, b, restored) && baseline == restored,
            "Unused alpha changed cursor evidence");
    gst_buffer_unref(surface);
}
int main(int argc, char** argv) {
    try {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        std::string cmd = argc > 1 ? argv[1] : "--suite";
        if (cmd == "--self-test") {
            gst_init(nullptr, nullptr);
            require(percentile({1, 2, 3, 4, 5}, .95) == 5 && percentile({5, 4, 1, 2, 3}, .5) == 3,
                    "Percentile test failed");
            require(pattern(31, 7) != pattern(53, 19), "Scene is empty");
            check_frame_probes();
            std::puts("Display benchmark arithmetic, raw frame admission and cursor pixels OK");
            return 0;
        }
        if (cmd == "--help") {
            std::puts(
                "Usage: --cadence | --suite | --probe | --capture {tick,event,window} {p1,p3} | --quality {p1,p3}\nOptions: "
                "--fps 30..240 --width N --height N --mbps N --seconds N --codec h264|h265 --display "
                "primary|device-name");
            return 0;
        }
        Options o;
        if (cmd == "--cadence") {
            o.fps = 120;
            o.duration = 7;
        }
        std::string method = "tick", preset = "p1", display = "primary";
        int arg = 2;
        if (cmd == "--capture") {
            require(argc >= 4, "Need capture mode and preset");
            method = argv[arg++];
            preset = argv[arg++];
        } else if (cmd == "--quality") {
            require(argc >= 3, "Need encoder preset");
            preset = argv[arg++];
        } else
            require(cmd == "--suite" || cmd == "--cadence" || cmd == "--probe", "Unknown command");
        require(method == "tick" || method == "event" || method == "window", "Unknown source");
        require(preset == "p1" || preset == "p3", "Unknown preset");
        for (; arg < argc; arg += 2) {
            require(arg + 1 < argc, "Option requires a value");
            std::string key = argv[arg];
            const char* v = argv[arg + 1];
            if (key == "--fps")
                o.fps = number(v, 30, 240);
            else if (key == "--width")
                o.width = number(v, 64, 8192);
            else if (key == "--height")
                o.height = number(v, 64, 8192);
            else if (key == "--mbps")
                o.mbps = number(v, 1, 200);
            else if (key == "--seconds")
                o.duration = number(v, 3, 120);
            else if (key == "--display")
                display = v;
            else if (key == "--codec")
                o.codec = v;
            else
                throw std::runtime_error("Unknown option");
        }
        require(!(o.width % 2 || o.height % 2) && (o.codec == "h264" || o.codec == "h265"),
                "Use even dimensions and h264 or h265");
        gst_init(nullptr, nullptr);
        GstElement* screen = gst_element_factory_make("d3d11screencapturesrc", nullptr);
        bool patched = screen && g_object_class_find_property(G_OBJECT_GET_CLASS(screen), "qa-dxgi-event");
        if (screen)
            gst_object_unref(screen);
        bool nv = factory("nvd3d11" + o.codec + "enc");
        auto mon = selected_monitor(display);
        environment(mon, patched, nv);
        if (cmd == "--probe")
            return nv && patched ? 0 : 2;
        if (cmd != "--quality")
            require(patched, "Packaged QA GStreamer plugin is not loaded");
        require(nv, "A working NVIDIA NVENC plugin and driver are required");
        if (cmd == "--capture") {
            Scene scene(mon);
            capture(o, method, preset.c_str(), mon, scene);
        } else if (cmd == "--quality")
            quality(o, preset.c_str());
        else {
            const char* modes[] = {"window", "tick", "event", "tick", "tick", "event", "tick", "window"};
            const char* sets[] = {"p1", "p1", "p1", "p3", "p3", "p1", "p1", "p1"};
            bool failed = false;
            auto run = [&](const char* stage, const char* mode, const char* p, const Options& opt, auto execute) {
                try {
                    execute();
                } catch (const std::exception& err) {
                    failed = true;
                    if (strcmp(err.what(), "Benchmark cancelled") == 0)
                        throw;
                    printf("{\"kind\":\"caseError\",\"stage\":%s,\"mode\":%s,\"preset\":%s,\"fpsTarget\":%d,"
                           "\"encoderMaxInFlight\":%u,\"round\":%u,\"message\":%s}\n",
                           quoted(stage).c_str(), quoted(mode).c_str(), quoted(p).c_str(), opt.fps,
                           opt.encoder_limit, opt.round,
                           quoted(err.what()).c_str());
                    fflush(stdout);
                }
            };
            if (cmd == "--cadence") {
                Scene scene(mon);
                Options control = o;
                control.fps = 60;
                control.duration = 4;
                for (const char* mode : {"tick", "event"})
                    run("cursor", mode, "p1", control, [&] { capture(control, mode, "p1", mon, scene); });
                // Each variant occupies each position once. Only pre-encoder raw frames can be dropped.
                // Changing the capture mode and the admission limit separately keeps their effects visible.
                const char* modes[] = {"tick", "event", "event"};
                for (unsigned round = 0; round < 3; ++round) {
                    for (unsigned position = 0; position < 3; ++position) {
                        unsigned i = (round + position) % 3;
                        const char* mode = modes[i];
                        Options trial = o;
                        trial.idle_check = false;
                        trial.encoder_limit = i == 2 ? 2 : 0;
                        trial.round = round + 1;
                        fprintf(stderr, "Round %u/3: %s, %d FPS, raw in-flight limit %u\n",
                                trial.round, mode, trial.fps, trial.encoder_limit);
                        run("cadence", mode, "p1", trial, [&] { capture(trial, mode, "p1", mon, scene); });
                    }
                }
                return failed ? 1 : 0;
            }
            {
                Scene scene(mon);
                for (int i = 0; i < 8; ++i) {
                    fprintf(stderr, "Run %d/8: %s / %s. Esc stops the suite.\n", i + 1, modes[i], sets[i]);
                    run("capture", modes[i], sets[i], o, [&] { capture(o, modes[i], sets[i], mon, scene); });
                }
                for (int fps : {30, 120})
                    if (fps != o.fps) {
                        Options rate = o;
                        rate.fps = fps;
                        rate.duration = 4;
                        for (const char* mode : {"event", "tick"})
                            run("cadence", mode, "p1", rate, [&] { capture(rate, mode, "p1", mon, scene); });
                    }
            }
            for (int mbps : {o.mbps, 8}) {
                Options quality_opt = o;
                quality_opt.mbps = mbps;
                for (const char* p : {"p1", "p3", "p3", "p1"})
                    run("quality", "synthetic", p, quality_opt, [&] { quality(quality_opt, p); });
                if (o.mbps == 8)
                    break;
            }
            return failed ? 1 : 0;
        }
        return 0;
    } catch (const std::exception& e) {
        fprintf(stderr, "%s\n", e.what());
        printf("{\"kind\":\"error\",\"message\":%s}\n", quoted(e.what()).c_str());
        return 1;
    }
}
