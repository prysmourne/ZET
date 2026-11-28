// Decode the same HEVC access units on D3D11 and measure both paths to a renderable BGRA texture.
// A separate pass reads actual pixels. The timed pass waits for GPU completion without a readback.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <wrl/client.h>
#include <gst/app/gstappsink.h>
#include <gst/app/gstappsrc.h>
#include <gst/d3d11/gstd3d11.h>
#include <gst/video/video.h>

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdio>
#include <memory>
#include <set>
#include <stdexcept>
#include <string>
#include <vector>

using Microsoft::WRL::ComPtr;
using Clock = std::chrono::steady_clock;
constexpr unsigned clip_frames = 24, warm_frames = 24, timed_frames = 120;
constexpr unsigned input_width = 3420, input_height = 2148;
constexpr unsigned output_width = 1920, output_height = 1080;
static void check(bool ok, const char *why) { if (!ok) throw std::runtime_error(why); }

struct Unsupported : std::runtime_error { using std::runtime_error::runtime_error; };
static std::string json(const std::string &s) {
    std::string out = "\"";
    for (unsigned char c : s) {
        if (c == '"' || c == '\\') out += '\\';
        if (c < 32) { char buf[7]; std::snprintf(buf, sizeof(buf), "\\u%04x", unsigned(c)); out += buf; }
        else out += char(c);
    }
    return out + '"';
}

using Bytes = std::unique_ptr<GBytes, decltype(&g_bytes_unref)>;
struct Clip {
    std::vector<Bytes> units;
    std::string sha256;
    explicit Clip(const char *path) {
        gchar *raw = nullptr;
        gsize length = 0;
        check(g_file_get_contents(path, &raw, &length, nullptr), "Cannot read the packaged HEVC clip");
        Bytes bytes(g_bytes_new_take(raw, length), g_bytes_unref);
        gchar *digest = g_compute_checksum_for_bytes(G_CHECKSUM_SHA256, bytes.get());
        sha256 = digest; g_free(digest);
        const auto *data = reinterpret_cast<const unsigned char *>(raw);
        std::vector<size_t> offsets;
        // The included x265 fixture has one Annex B access-unit delimiter per picture.
        for (size_t i = 0; i + 4 < length; ++i) {
            if (!data[i] && !data[i + 1] && data[i + 2] == 1 && (data[i + 3] >> 1 & 63) == 35)
                offsets.push_back(i > 0 && !data[i - 1] ? i - 1 : i);
        }
        check(offsets.size() == clip_frames && offsets.front() == 0, "Unexpected HEVC fixture");
        offsets.push_back(length);
        for (size_t i = 1; i < offsets.size(); ++i)
            units.emplace_back(g_bytes_new_from_bytes(bytes.get(), offsets[i - 1], offsets[i] - offsets[i - 1]), g_bytes_unref);
    }
};

struct Pipeline {
    GstElement *ptr;
    explicit Pipeline(const std::string &graph) {
        GError *error = nullptr;
        ptr = gst_parse_launch(graph.c_str(), &error);
        if (error) {
            std::string msg = error->message;
            g_error_free(error);
            if (ptr) gst_object_unref(ptr);
            throw std::runtime_error(msg);
        }
        check(ptr != nullptr, "Could not build viewer pipeline");
    }
    Pipeline(const Pipeline &) = delete;
    ~Pipeline() { gst_element_set_state(ptr, GST_STATE_NULL); gst_object_unref(ptr); }
};
static bool available(const char *element) {
    auto *factory = gst_element_factory_find(element);
    if (!factory) return false;
    gst_object_unref(factory);
    return true;
}
static bool supports_fixture() {
    auto *factory = gst_element_factory_find("d3d11h265dec");
    auto *caps = gst_caps_from_string("video/x-h265,stream-format=byte-stream,alignment=au,profile=main,width=3420,height=2148");
    bool result = gst_element_factory_can_sink_any_caps(factory, caps);
    gst_caps_unref(caps);
    gst_object_unref(factory);
    return result;
}

struct Gpu {
    GstD3D11Device *owner = nullptr; // Owned by the current sample while used.
    ComPtr<ID3D11Query> event;
    LONG luid_high = 0;
    DWORD luid_low = 0;
    UINT vendor = 0, model = 0;

    void open(GstD3D11Device *device) {
        auto *d = gst_d3d11_device_get_device_handle(device);
        ComPtr<IDXGIDevice> dx;
        ComPtr<IDXGIAdapter> adapter;
        ComPtr<IDXGIAdapter1> adapter1;
        DXGI_ADAPTER_DESC1 desc{};
        check(SUCCEEDED(d->QueryInterface(IID_PPV_ARGS(&dx))) && SUCCEEDED(dx->GetAdapter(&adapter)) &&
              SUCCEEDED(adapter.As(&adapter1)) && SUCCEEDED(adapter1->GetDesc1(&desc)), "Cannot identify D3D11 adapter");
        if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) throw Unsupported("Software D3D adapter");
        luid_high = desc.AdapterLuid.HighPart; luid_low = desc.AdapterLuid.LowPart;
        vendor = desc.VendorId; model = desc.DeviceId;
        D3D11_QUERY_DESC q{D3D11_QUERY_EVENT, 0};
        check(SUCCEEDED(d->CreateQuery(&q, &event)), "D3D11 completion query unavailable");
        owner = device;
    }
    void finish() const {
        auto *context = gst_d3d11_device_get_device_context_handle(owner);
        gst_d3d11_device_lock(owner);
        context->End(event.Get());
        context->Flush();
        const auto until = Clock::now() + std::chrono::seconds(3);
        HRESULT hr;
        while ((hr = context->GetData(event.Get(), nullptr, 0, D3D11_ASYNC_GETDATA_DONOTFLUSH)) == S_FALSE &&
               Clock::now() < until) SwitchToThread();
        gst_d3d11_device_unlock(owner);
        check(hr == S_OK, "D3D11 completion query timed out or failed");
    }
};

using Buffer = std::unique_ptr<GstBuffer, decltype(&gst_buffer_unref)>;

static Buffer texture(GstD3D11Device *device, const GstVideoInfo &info, guint flags) {
    auto *pool = gst_d3d11_buffer_pool_new(device);
    auto *config = gst_buffer_pool_get_config(pool);
    auto *params = gst_d3d11_allocation_params_new(device, &info, GST_D3D11_ALLOCATION_FLAG_DEFAULT, flags, 0);
    auto *caps = gst_video_info_to_caps(&info);
    gst_buffer_pool_config_set_params(config, caps, info.size, 0, 0);
    gst_caps_unref(caps);
    gst_buffer_pool_config_add_option(config, GST_BUFFER_POOL_OPTION_VIDEO_META);
    gst_buffer_pool_config_set_d3d11_allocation_params(config, params);
    gst_d3d11_allocation_params_free(params);
    GstBuffer *buffer = nullptr;
    if (gst_buffer_pool_set_config(pool, config) && gst_buffer_pool_set_active(pool, TRUE)) {
        gst_buffer_pool_acquire_buffer(pool, &buffer, nullptr);
        gst_buffer_pool_set_active(pool, FALSE);
    }
    gst_object_unref(pool);
    check(buffer != nullptr, "Cannot allocate render texture");
    return Buffer(buffer, gst_buffer_unref);
}

// Mapping with GST_MAP_D3D11 synchronizes GstD3D11Memory and exposes the real
// resource. The source can be a non-zero array slice in the decoder's DPB.
struct TextureMap {
    GstMemory *memory;
    GstMapInfo map{};
    TextureMap(GstMemory *mem, GstMapFlags access) : memory(mem) {
        check(gst_memory_map(mem, &map, GstMapFlags(access | GST_MAP_D3D11)), "Cannot map D3D11 texture");
    }
    ~TextureMap() { gst_memory_unmap(memory, &map); }
    TextureMap(const TextureMap &) = delete;
    ID3D11Resource *resource() const { return reinterpret_cast<ID3D11Resource *>(map.data); }
    UINT slice() const { return gst_d3d11_memory_get_subresource_index(GST_D3D11_MEMORY_CAST(memory)); }
};

struct Renderer {
    GstVideoInfo input{}, output{};
    GstD3D11Converter *shader = nullptr;
    Buffer visible{nullptr, gst_buffer_unref}, target{nullptr, gst_buffer_unref};
    unsigned copied = 0;
    void close() { visible.reset(); target.reset(); gst_clear_object(&shader); }
    ~Renderer() { close(); }
    void open(GstD3D11Device *device, GstCaps *caps) {
        check(gst_video_info_from_caps(&input, caps) && GST_VIDEO_INFO_FORMAT(&input) == GST_VIDEO_FORMAT_NV12 &&
              input.width == input_width && input.height == input_height && input.par_n == input.par_d,
              "Unexpected fixture dimensions, pixel aspect or NV12 format");
        gst_video_info_set_format(&output, GST_VIDEO_FORMAT_BGRA, output_width, output_height);
        auto *options = gst_structure_new("converter-config", GST_D3D11_CONVERTER_OPT_BACKEND,
                        GST_TYPE_D3D11_CONVERTER_BACKEND, GST_D3D11_CONVERTER_BACKEND_SHADER, nullptr);
        shader = gst_d3d11_converter_new(device, &input, &output, options);
        check(shader != nullptr, "Cannot create the shared D3D11 pixel shader");
        GstVideoRectangle src{0, 0, input.width, input.height}, dst{0, 0, output.width, output.height}, fit{};
        gst_video_center_rect(&src, &dst, &fit, TRUE);
        g_object_set(shader, "dest-x", fit.x, "dest-y", fit.y, "dest-width", fit.w, "dest-height", fit.h,
                     "fill-border", TRUE, nullptr);
        target = texture(device, output, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE);
    }
    GstBuffer *render(GstBuffer *source, const D3D11_TEXTURE2D_DESC &desc) {
        auto *memory = gst_buffer_peek_memory(source, 0);
        auto *gpu_mem = GST_D3D11_MEMORY_CAST(memory);
        const auto *crop = gst_buffer_get_video_crop_meta(source);
        const guint x = crop ? crop->x : 0, y = crop ? crop->y : 0;
        check(desc.Format == DXGI_FORMAT_NV12 && (!crop || (crop->width == input_width && crop->height == input_height)) &&
              !(x % 2 || y % 2) && desc.Width >= input_width && x <= desc.Width - input_width &&
              desc.Height >= input_height && y <= desc.Height - input_height, "Invalid visible NV12 region");

        // GStreamer's shader uses different edge coordinates for a padded texture.
        // Normalize only if the visible raster is padded/cropped or inaccessible as a pair of SRVs.
        if (desc.Width != input_width || desc.Height != input_height || desc.ArraySize != 1 ||
            gst_d3d11_memory_get_shader_resource_view_size(gpu_mem) != 2) {
            if (!visible) visible = texture(gpu_mem->device, input, D3D11_BIND_SHADER_RESOURCE);
            TextureMap from(memory, GST_MAP_READ), to(gst_buffer_peek_memory(visible.get(), 0), GST_MAP_WRITE);
            const D3D11_BOX region{x, y, 0, x + input_width, y + input_height, 1};
            gst_d3d11_device_lock(gpu_mem->device);
            auto *context = gst_d3d11_device_get_device_context_handle(gpu_mem->device);
            context->CopySubresourceRegion(to.resource(), to.slice(), 0, 0, 0, from.resource(), from.slice(), &region);
            gst_d3d11_device_unlock(gpu_mem->device);
            source = visible.get();
            ++copied;
        }
        check(gst_d3d11_converter_convert_buffer(shader, source, target.get()), "D3D11 shader failed to render");
        return source;
    }
};

// Hash only visible bytes. NV12 chroma rows have the same byte width as luma
// and half the height. A driver may pad the pitch of either texture.
struct FrameMap {
    GstVideoFrame data{};
    FrameMap(const GstVideoInfo &info, GstBuffer *buffer) {
        check(gst_video_frame_map(&data, &info, buffer, GST_MAP_READ), "Cannot read pixels for verification");
    }
    ~FrameMap() { gst_video_frame_unmap(&data); }
    FrameMap(const FrameMap &) = delete;
    std::string hash(guint plane, guint width, guint height) const {
        const auto *row = static_cast<const guchar *>(GST_VIDEO_FRAME_PLANE_DATA(&data, plane));
        const auto stride = GST_VIDEO_FRAME_PLANE_STRIDE(&data, plane);
        check(stride >= static_cast<int>(width), "Invalid video texture row pitch");
        GChecksum *sum = g_checksum_new(G_CHECKSUM_SHA256);
        for (guint y = 0; y < height; ++y) g_checksum_update(sum, row + size_t(y) * stride, width);
        std::string result = g_checksum_get_string(sum);
        g_checksum_free(sum);
        return result;
    }
};

struct Image {
    GstClockTime pts;
    std::string y, uv, bgra;
};

struct Run {
    const Clip &clip;
    bool system, verify;
    unsigned pushed = 0, source = 0, host = 0, done = 0;
    GstClockTime pts = GST_CLOCK_TIME_NONE;
    Clock::time_point start;
    Gpu gpu;
    std::string error;
    bool unsupported = false;
    std::vector<double> times;
    Renderer renderer;
    std::string input_caps;
    D3D11_TEXTURE2D_DESC decoder_texture{}, first_texture{};
    LONG decoder_high = 0;
    DWORD decoder_low = 0;
    std::vector<Image> pixels;
    unsigned count() const { return verify ? clip_frames : warm_frames + timed_frames; }
};
static void feed(GstAppSrc *src, guint, gpointer data) {
    auto &run = *static_cast<Run *>(data);
    if (run.pushed == run.count()) { gst_app_src_end_of_stream(src); return; }
    unsigned i = run.pushed++;
    auto *buffer = gst_buffer_new_wrapped_bytes(run.clip.units[i % clip_frames].get());
    GST_BUFFER_PTS(buffer) = gst_util_uint64_scale(i, GST_SECOND, 60);
    GST_BUFFER_DURATION(buffer) = gst_util_uint64_scale(i + 1, GST_SECOND, 60) - GST_BUFFER_PTS(buffer);
    gst_app_src_push_buffer(src, buffer);
}

static bool gpu_memory(GstBuffer *buffer) {
    return gst_buffer_n_memory(buffer) == 1 && gst_is_d3d11_memory(gst_buffer_peek_memory(buffer, 0));
}
static GstPadProbeReturn origin(GstPad *, GstPadProbeInfo *info, gpointer data) {
    auto &run = *static_cast<Run *>(data);
    auto *buffer = GST_PAD_PROBE_INFO_BUFFER(info);
    if (!gpu_memory(buffer)) run.error = "Decoder did not produce a D3D11 texture";
    else if (!run.source) {
        auto *dmem = GST_D3D11_MEMORY_CAST(gst_buffer_peek_memory(buffer, 0));
        if (!gst_d3d11_memory_get_texture_desc(dmem, &run.decoder_texture))
            run.error = "Cannot describe decoder texture";
        gint64 luid = 0;
        g_object_get(dmem->device, "adapter-luid", &luid, nullptr);
        run.decoder_low = static_cast<DWORD>(luid);
        run.decoder_high = static_cast<LONG>(static_cast<guint64>(luid) >> 32);
    }
    ++run.source;
    run.pts = GST_BUFFER_PTS(buffer);
    run.start = Clock::now();
    return GST_PAD_PROBE_OK;
}
static GstPadProbeReturn in_system(GstPad *, GstPadProbeInfo *info, gpointer data) {
    auto &run = *static_cast<Run *>(data);
    auto *buffer = GST_PAD_PROBE_INFO_BUFFER(info);
    guint count = gst_buffer_n_memory(buffer);
    if (!count) run.error = "Download produced an empty buffer";
    for (guint i = 0; i < count; ++i)
        if (!gst_memory_is_type(gst_buffer_peek_memory(buffer, i), GST_ALLOCATOR_SYSMEM)) run.error = "Download did not produce system memory";
    ++run.host;
    return GST_PAD_PROBE_OK;
}

static GstFlowReturn received(GstAppSink *sink, gpointer data) {
    auto &run = *static_cast<Run *>(data);
    // All transforms after the source probe are synchronous. Verify PTS and
    // one-to-one delivery before using its timestamp for this GPU completion.
    std::unique_ptr<GstSample, decltype(&gst_sample_unref)> sample(gst_app_sink_pull_sample(sink), gst_sample_unref);
    try {
        check(sample != nullptr && run.error.empty(), run.error.empty() ? "Missing rendered sample" : run.error.c_str());
        auto *buffer = gst_sample_get_buffer(sample.get());
        check(run.source == run.done + 1 && GST_CLOCK_TIME_IS_VALID(run.pts) && run.pts == GST_BUFFER_PTS(buffer),
              "Decoder and rendered frame timestamps differ");
        check(gpu_memory(buffer), "Final sample is not a GPU texture");
        auto *memory = GST_D3D11_MEMORY_CAST(gst_buffer_peek_memory(buffer, 0));
        const GstClockTime expected = gst_util_uint64_scale(run.done, GST_SECOND, 60);
        if (expected != run.pts)
            throw std::runtime_error("Unexpected decoder PTS at picture " + std::to_string(run.done) +
                ": expected " + std::to_string(expected) + ", got " + std::to_string(run.pts));
        D3D11_TEXTURE2D_DESC desc{};
        check(gst_d3d11_memory_get_texture_desc(memory, &desc), "Cannot describe input texture");
        if (!run.gpu.owner) {
            run.gpu.open(memory->device);
            check(run.gpu.luid_high == run.decoder_high && run.gpu.luid_low == run.decoder_low,
                  "Decoder and renderer are on different adapters");
            auto *caps = gst_sample_get_caps(sample.get());
            run.renderer.open(memory->device, caps);
            gchar *caps_text = gst_caps_to_string(caps);
            run.input_caps = caps_text; g_free(caps_text);
            run.first_texture = desc;
        }
        check(memory->device == run.gpu.owner, "D3D11 device changed mid-run");
        auto *visible = run.renderer.render(buffer, desc);
        if (run.verify) {
            FrameMap nv12(run.renderer.input, visible), bgra(run.renderer.output, run.renderer.target.get());
            run.pixels.push_back({run.pts, nv12.hash(0, input_width, input_height),
                nv12.hash(1, input_width, input_height / 2), bgra.hash(0, output_width * 4, output_height)});
        } else {
            run.gpu.finish();
            if (run.done >= warm_frames)
                run.times.push_back(std::chrono::duration<double, std::milli>(Clock::now() - run.start).count());
        }
        ++run.done;
        return GST_FLOW_OK;
    } catch (const Unsupported &e) { run.error = e.what(); run.unsupported = true; }
    catch (const std::exception &e) { run.error = e.what(); }
    return GST_FLOW_ERROR;
}
static void probe(GstElement *pipe, const char *name, GstPadProbeCallback callback, Run &run) {
    auto *element = gst_bin_get_by_name(GST_BIN(pipe), name);
    auto *pad = gst_element_get_static_pad(element, "src");
    gst_pad_add_probe(pad, GST_PAD_PROBE_TYPE_BUFFER, callback, &run, nullptr);
    gst_object_unref(pad); gst_object_unref(element);
}
static double percentile(std::vector<double> &sorted, unsigned percent) {
    return sorted[(sorted.size() * percent + 99) / 100 - 1];
}
static void play(Run &run) {
    const std::string nv12 = "video/x-raw(memory:D3D11Memory),format=NV12";
    const std::string detour = run.system ? "d3d11download ! video/x-raw,format=NV12 ! identity name=host ! d3d11upload ! " + nv12 + " ! " : "";
    // Let the decoder choose the same pool in both runs. A downstream allocation
    // proposal can otherwise move a decoder-surface copy ahead of our start probe.
    Pipeline pipe("appsrc name=input format=time max-buffers=2 max-bytes=0 block=true "
                  "caps=video/x-h265,stream-format=byte-stream,alignment=au,framerate=60/1 ! h265parse ! "
                  "d3d11h265dec ! " + nv12 + " ! identity name=decoded drop-allocation=true signal-handoffs=false ! " + detour +
                  "appsink name=output sync=false max-buffers=1 wait-on-eos=false");
    probe(pipe.ptr, "decoded", origin, run);
    if (run.system) probe(pipe.ptr, "host", in_system, run);
    auto *src = gst_bin_get_by_name(GST_BIN(pipe.ptr), "input");
    GstAppSrcCallbacks cb{}; cb.need_data = feed;
    gst_app_src_set_callbacks(GST_APP_SRC(src), &cb, &run, nullptr); gst_object_unref(src);
    auto *sink = gst_bin_get_by_name(GST_BIN(pipe.ptr), "output");
    GstAppSinkCallbacks scb{}; scb.new_sample = received;
    gst_app_sink_set_callbacks(GST_APP_SINK(sink), &scb, &run, nullptr); gst_object_unref(sink);
    check(gst_element_set_state(pipe.ptr, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE, "D3D11 decode pipeline failed to start");
    auto *bus = gst_element_get_bus(pipe.ptr);
    auto *message = gst_bus_timed_pop_filtered(bus, 45 * GST_SECOND, GstMessageType(GST_MESSAGE_ERROR | GST_MESSAGE_EOS));
    gst_object_unref(bus);
    gst_element_set_state(pipe.ptr, GST_STATE_NULL);
    run.renderer.close();
    run.gpu.event.Reset();
    run.gpu.owner = nullptr;
    std::string problem;
    if (!message) problem = "Timed out waiting for decoded frames";
    else {
        if (GST_MESSAGE_TYPE(message) == GST_MESSAGE_ERROR) {
            GError *error = nullptr; gst_message_parse_error(message, &error, nullptr);
            problem = error->message; g_error_free(error);
        }
        gst_message_unref(message);
    }
    if (!run.error.empty() || !problem.empty()) {
        const std::string detail = std::string(run.system ? "gpu-system-gpu" : "gpu-direct") +
            (run.verify ? " verification" : " timing") + ", picture " + std::to_string(run.done) +
            ": " + (run.error.empty() ? problem : run.error);
        if (run.unsupported) throw Unsupported(detail);
        throw std::runtime_error(detail);
    }
    check(run.pushed == run.count() && run.source == run.count() && run.done == run.count() &&
          run.host == (run.system ? run.count() : 0), "Missing or extra frames in viewer benchmark");
}

struct Comparison {
    size_t pts = 0, y = 0, uv = 0, bgra = 0, first;
    size_t reference_distinct, direct_distinct;
    Comparison(const std::vector<Image> &a, const std::vector<Image> &b) : first(a.size()) {
        check(a.size() == b.size() && !a.empty(), "Cannot compare incomplete frame sets");
        std::set<std::string> distinct_a, distinct_b;
        for (size_t i = 0; i < a.size(); ++i) {
            distinct_a.insert(a[i].bgra); distinct_b.insert(b[i].bgra);
            pts += a[i].pts != b[i].pts; y += a[i].y != b[i].y; uv += a[i].uv != b[i].uv;
            bgra += a[i].bgra != b[i].bgra;
            if (first == a.size() && (pts || y || uv || bgra)) first = i;
        }
        reference_distinct = distinct_a.size(); direct_distinct = distinct_b.size();
    }
    bool valid(size_t count) const {
        return !(pts || y || uv || bgra) && reference_distinct == count && direct_distinct == count;
    }
};

static const char *path_name(bool system) { return system ? "gpu-system-gpu" : "gpu-direct"; }

static void report_input(const Run &r) {
    const auto &d = r.first_texture, &decoder = r.decoder_texture;
    std::printf("{\"kind\":\"viewer_input\",\"path\":\"%s\",\"caps\":%s,\"textureWidth\":%u,\"textureHeight\":%u,"
                "\"decoderWidth\":%u,\"decoderHeight\":%u,\"decoderBindFlags\":%u,\"decoderArraySize\":%u,"
                "\"textureArraySize\":%u,\"textureBindFlags\":%u,\"normalizedGpuCopies\":%u,"
                "\"vendorId\":%u,\"deviceId\":%u,\"adapterLuidHigh\":%ld,\"adapterLuidLow\":%lu}\n",
                path_name(r.system), json(r.input_caps).c_str(), d.Width, d.Height,
                decoder.Width, decoder.Height, decoder.BindFlags, decoder.ArraySize, d.ArraySize, d.BindFlags,
                r.renderer.copied, r.gpu.vendor, r.gpu.model, r.gpu.luid_high, r.gpu.luid_low);
    std::fflush(stdout);
}

static bool same_decoder_texture(const Run &a, const Run &b) {
    const auto &left = a.decoder_texture, &right = b.decoder_texture;
    return left.Width == right.Width && left.Height == right.Height && left.Format == right.Format &&
           left.ArraySize == right.ArraySize && left.BindFlags == right.BindFlags;
}

static void verify_paths(const Run &a, const Run &b) {
    const bool same_colors = gst_video_colorimetry_is_equal(&a.renderer.input.colorimetry, &b.renderer.input.colorimetry)
                          && a.renderer.input.chroma_site == b.renderer.input.chroma_site;
    Comparison c(a.pixels, b.pixels);
    const bool same_source = same_decoder_texture(a, b);
    const bool ok = same_source && same_colors && c.valid(clip_frames);
    std::printf("{\"kind\":\"viewer_pixels\",\"frames\":%zu,\"matchingColorimetryAndChromaSite\":%s,"
                "\"matchingDecoderLayout\":%s,\"differentPts\":%zu,\"differentLumaFrames\":%zu,\"differentChromaFrames\":%zu,"
                "\"differentBgraFrames\":%zu,\"referenceDistinct\":%zu,\"directDistinct\":%zu,\"timingsAllowed\":%s}\n",
                a.pixels.size(), same_colors ? "true" : "false", same_source ? "true" : "false", c.pts, c.y, c.uv, c.bgra,
                c.reference_distinct, c.direct_distinct, ok ? "true" : "false");
    if (c.first < a.pixels.size()) {
        for (const auto *run : {&a, &b}) {
            const auto &p = run->pixels[c.first];
            std::printf("{\"kind\":\"viewer_first_difference\",\"frame\":%zu,\"path\":\"%s\",\"ptsNs\":%llu,"
                        "\"lumaSha256\":%s,\"chromaSha256\":%s,\"bgraSha256\":%s}\n",
                        c.first, path_name(run->system), (unsigned long long) p.pts, json(p.y).c_str(),
                        json(p.uv).c_str(), json(p.bgra).c_str());
        }
    }
    std::fflush(stdout);
    check(same_source, "Decoder texture geometry or binding differs before the timed section");
    check(same_colors, "Colorimetry or chroma siting differs before rendering");
    check(!c.pts, "The two paths rendered different timestamps");
    check(!c.y && !c.uv, "Visible NV12 pixels differ before the common shader");
    check(!c.bgra, "Final BGRA pixels differ after the common shader");
    check(ok, "One or both paths repeated fixture pictures");
}

// Deliberately give the two buffers different pitch/padding. Hashing padding
// would reject equal visual content; omitting UV would let a color error pass.
static std::array<std::string, 2> padded_nv12(gint stride, guint8 padding, bool change_uv) {
    constexpr guint w = 8, h = 4;
    gsize offsets[GST_VIDEO_MAX_PLANES]{0, size_t(stride) * h};
    gint strides[GST_VIDEO_MAX_PLANES]{stride, stride};
    std::vector<guint8> bytes(size_t(stride) * (h + h / 2), padding);
    for (guint row = 0; row < h + h / 2; ++row)
        for (guint x = 0; x < w; ++x) bytes[row * stride + x] = guint8(13 * row + x);
    if (change_uv) ++bytes[offsets[1]];
    Buffer buffer(gst_buffer_new_allocate(nullptr, bytes.size(), nullptr), gst_buffer_unref);
    gst_buffer_fill(buffer.get(), 0, bytes.data(), bytes.size());
    gst_buffer_add_video_meta_full(buffer.get(), GST_VIDEO_FRAME_FLAG_NONE, GST_VIDEO_FORMAT_NV12,
                                   w, h, 2, offsets, strides);
    GstVideoInfo info{};
    gst_video_info_set_format(&info, GST_VIDEO_FORMAT_NV12, w, h);
    FrameMap mapped(info, buffer.get());
    return {mapped.hash(0, w, h), mapped.hash(1, w, h / 2)};
}

static void self_test() {
    gst_init(nullptr, nullptr);
    const auto tight = padded_nv12(8, 0, false);
    const auto padded = padded_nv12(32, 201, false);
    const auto altered = padded_nv12(32, 201, true);
    check(tight == padded && altered[0] == padded[0] && altered[1] != padded[1],
          "Visible-plane verification ignored UV or consumed padding");
    std::vector<Image> a{{0, "y0", "uv0", "rgb0"}, {1, "y1", "uv1", "rgb1"}};
    auto b = a;
    check(Comparison(a, b).valid(2), "Matching moving frames rejected");
    b[1].uv = "changed";
    Comparison chroma(a, b);
    check(chroma.uv == 1 && !chroma.y && !chroma.bgra && chroma.first == 1 && !chroma.valid(2),
          "Chroma mismatch was lost");
    b = a; b[0].bgra = "changed"; b[1].pts = 3;
    Comparison shifted(a, b);
    check(shifted.bgra == 1 && shifted.pts == 1 && !shifted.valid(2), "Output or PTS mismatch was lost");
    a[1] = a[0];
    check(!Comparison(a, a).valid(2), "Frozen picture allowed timings");
    std::puts("{\"kind\":\"viewer_self_test\",\"passed\":true}");
}

int main(int argc, char **argv) {
    try {
        if (argc > 2) throw std::runtime_error("Usage: ZetViewerBench.exe [fixture.hevc | --self-test]");
        if (argc == 2 && std::string(argv[1]) == "--self-test") { self_test(); return 0; }
        const char *path = argc == 2 ? argv[1] : "viewer-3420x2148.hevc";
        Clip clip(path);
        gst_init(nullptr, nullptr);
        std::printf("{\"kind\":\"viewer_environment\",\"protocol\":3,\"gst\":%s,\"fixtureSha256\":%s,"
                    "\"source\":\"3420x2148 HEVC\",\"target\":\"1920x1080 BGRA\",\"renderer\":\"shader\"}\n",
                    json(gst_version_string()).c_str(), json(clip.sha256).c_str());
        std::fflush(stdout);
        for (const char *element : {"d3d11h265dec", "d3d11download", "d3d11upload", "h265parse", "appsrc", "appsink"})
            if (!available(element)) throw Unsupported(std::string("Missing factory: ") + element);
        if (!supports_fixture()) throw Unsupported("D3D11 decoder does not advertise 3420x2148 HEVC Main");
        Run reference{clip, true, true}; play(reference); report_input(reference);
        const auto &adapter = reference.gpu;
        auto same_adapter = [&](const Gpu &device) {
            check(device.luid_low == adapter.luid_low && device.luid_high == adapter.luid_high, "Compared paths on different GPU adapters");
        };
        Run direct{clip, false, true}; play(direct); report_input(direct);
        same_adapter(direct.gpu);
        verify_paths(reference, direct);
        unsigned pass = 0;
        for (bool system : {true, false, false, true, true, false}) {
            Run run{clip, system, false}; play(run); same_adapter(run.gpu);
            check(same_decoder_texture(reference, run), "Decoder layout changed during the timing series");
            check(run.times.size() == timed_frames, "Incomplete timing sample");
            std::sort(run.times.begin(), run.times.end());
            std::printf("{\"kind\":\"viewer_gpu\",\"pass\":%u,\"path\":\"%s\",\"samples\":%zu,\"normalizedGpuCopiesIncludingWarmup\":%u,"
                        "\"decodeOutputToBgraGpuCompleteP50ms\":%.4f,\"p95ms\":%.4f}\n",
                        ++pass, path_name(system), run.times.size(), run.renderer.copied,
                        percentile(run.times, 50), percentile(run.times, 95));
            std::fflush(stdout);
        }
        return 0;
    } catch (const Unsupported &e) { std::printf("{\"kind\":\"viewer_skip\",\"reason\":%s}\n", json(e.what()).c_str()); return 2; }
    catch (const std::exception &e) { std::printf("{\"kind\":\"viewer_error\",\"reason\":%s}\n", json(e.what()).c_str()); return 1; }
}
