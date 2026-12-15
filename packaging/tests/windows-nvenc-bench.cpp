// Feed identical synthetic NV12 pictures to the stock and experimental paths.
// Time from entry into the encoder until the first and final buffers reach
// appsink. The measured interval excludes pattern generation and CPU upload.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <gst/app/gstappsink.h>
#include <gst/app/gstappsrc.h>
#include <gst/video/video.h>
#include <algorithm>
#include <cmath>
#include <cstdio>
#include <string>
#include <vector>

constexpr unsigned width = 1920, height = 1080, fps = 60, warmup = 30, count = 180;

struct Pipeline {
    GstElement *pipeline = nullptr;
    GstElement *source = nullptr, *sink = nullptr, *encoder = nullptr;
    ~Pipeline() {
        if (pipeline) gst_element_set_state(pipeline, GST_STATE_NULL);
        if (source) gst_object_unref(source);
        if (sink) gst_object_unref(sink);
        if (encoder) gst_object_unref(encoder);
        if (pipeline) gst_object_unref(pipeline);
    }
    bool open(const std::string &graph) {
        GError *error = nullptr;
        pipeline = gst_parse_launch(graph.c_str(), &error);
        if (error) {
            fprintf(stderr, "%s\n", error->message);
            g_error_free(error);
            return false;
        }
        if (!pipeline) return false;
        source = gst_bin_get_by_name(GST_BIN(pipeline), "input");
        encoder = gst_bin_get_by_name(GST_BIN(pipeline), "enc");
        sink = gst_bin_get_by_name(GST_BIN(pipeline), "out");
        return source && encoder && sink &&
               gst_element_set_state(pipeline, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE;
    }
    void report_error() {
        GstBus *bus = gst_element_get_bus(pipeline);
        GstMessage *msg = gst_bus_pop_filtered(bus, GST_MESSAGE_ERROR);
        if (msg) {
            GError *error = nullptr;
            gst_message_parse_error(msg, &error, nullptr);
            fprintf(stderr, "%s\n", error->message);
            g_error_free(error);
            gst_message_unref(msg);
        }
        gst_object_unref(bus);
    }
};

static guint8 luma(unsigned i, unsigned x, unsigned y) {
    unsigned a = x + 7 * i, b = y + 3 * i;
    return 16 + ((a ^ b ^ ((a / 37 + b / 23) * 47)) % 220);
}

static GstBuffer *picture(unsigned i) {
    auto buf = gst_buffer_new_allocate(nullptr, width * height * 3 / 2, nullptr);
    GstMapInfo data = GST_MAP_INFO_INIT;
    if (!gst_buffer_map(buf, &data, GST_MAP_WRITE)) {
        gst_buffer_unref(buf);
        return nullptr;
    }
    for (unsigned y = 0; y < height; ++y) {
        for (unsigned x = 0; x < width; ++x) {
            data.data[y * width + x] = luma(i, x, y);
        }
    }
    memset(data.data + width * height, 128, width * height / 2);
    gst_buffer_unmap(buf, &data);
    GST_BUFFER_PTS(buf) = gst_util_uint64_scale(i, GST_SECOND, fps);
    GST_BUFFER_DURATION(buf) = GST_SECOND / fps;
    return buf;
}

using Pictures = std::vector<std::vector<guint8>>;

// Reassemble and decode the warmup pictures after timing. This also catches
// drivers that return overlapping or truncated bitstream ranges on readback.
static double verify(const std::string &codec, const Pictures &pictures) {
    Pipeline p;
    if (!p.open("appsrc name=input format=time caps=video/x-" + codec +
                ",alignment=au,stream-format=byte-stream,framerate=60/1 ! " + codec +
                "parse ! d3d11" + codec + "dec name=enc ! d3d11download ! "
                "video/x-raw,format=NV12 ! appsink name=out sync=false wait-on-eos=false")) return 0;
    for (unsigned i = 0; i < pictures.size(); ++i) {
        GstBuffer *buf = gst_buffer_new_memdup(pictures[i].data(), pictures[i].size());
        GST_BUFFER_PTS(buf) = gst_util_uint64_scale(i, GST_SECOND, fps);
        GST_BUFFER_DURATION(buf) = GST_SECOND / fps;
        if (gst_app_src_push_buffer(GST_APP_SRC(p.source), buf) != GST_FLOW_OK) return 0;
    }
    if (gst_app_src_end_of_stream(GST_APP_SRC(p.source)) != GST_FLOW_OK) return 0;
    guint64 squared_error = 0;
    for (unsigned i = 0; i < pictures.size(); ++i) {
        GstSample *sample = gst_app_sink_try_pull_sample(GST_APP_SINK(p.sink), 3 * GST_SECOND);
        if (!sample) {
            p.report_error();
            return 0;
        }
        GstVideoInfo info;
        GstVideoFrame frame = {};
        if (!gst_video_info_from_caps(&info, gst_sample_get_caps(sample)) ||
            info.width != width || info.height != height ||
            !gst_video_frame_map(&frame, &info, gst_sample_get_buffer(sample), GST_MAP_READ)) {
            gst_sample_unref(sample);
            return 0;
        }
        auto base = static_cast<const guint8 *>(GST_VIDEO_FRAME_PLANE_DATA(&frame, 0));
        for (unsigned y = 0; y < height; ++y) {
            auto row = base + int(y) * GST_VIDEO_FRAME_PLANE_STRIDE(&frame, 0);
            for (unsigned x = 0; x < width; ++x) {
                int delta = int(row[x]) - luma(i, x, y);
                squared_error += delta * delta;
            }
        }
        gst_video_frame_unmap(&frame);
        gst_sample_unref(sample);
    }
    return 10 * std::log10(255. * 255. * pictures.size() * width * height /
                           std::max<guint64>(squared_error, 1));
}

static double percentile(std::vector<gint64> v, unsigned p) {
    std::sort(v.begin(), v.end());
    return v[(v.size() * p + 99) / 100 - 1] / 1000.;
}

static double cpu_ms() {
    FILETIME created, exited, kernel, user;
    if (!GetProcessTimes(GetCurrentProcess(), &created, &exited, &kernel, &user)) return 0;
    auto ticks = [](FILETIME t) { return (guint64(t.dwHighDateTime) << 32) + t.dwLowDateTime; };
    return (ticks(kernel) + ticks(user)) / 10000.;
}

static bool run(bool hevc, bool slices, unsigned round, bool &verified) {
    const std::string codec = hevc ? "h265" : "h264";
    std::string graph = "appsrc name=input is-live=true format=time caps=video/x-raw,format=NV12,"
        "width=1920,height=1080,framerate=60/1,interlace-mode=progressive ! d3d11upload ! "
        "video/x-raw(memory:D3D11Memory),format=NV12 ! ";
    if (slices) {
        graph += std::string("zetnvenc name=enc fps=60 bitrate=7999488 hevc=") + (hevc ? "true" : "false");
    } else {
        graph += "nvd3d11" + codec + "enc name=enc preset=p1 tune=ultra-low-latency rc-mode=cbr "
                 "zerolatency=true gop-size=1800 bitrate=7812 ! video/x-" + codec +
                 ",alignment=au,stream-format=byte-stream,profile=" + (hevc ? "main" : "constrained-baseline");
    }
    // A single outstanding input prevents overlap between consecutive measurements.
    LARGE_INTEGER start = {};
    Pipeline p;
    if (!p.open(graph + " ! appsink name=out sync=false async=false wait-on-eos=false")) return false;
    GstPad *pad = gst_element_get_static_pad(p.encoder, "sink");
    gst_pad_add_probe(pad, GST_PAD_PROBE_TYPE_BUFFER, [](GstPad *, GstPadProbeInfo *, gpointer value) {
        InterlockedExchange64(&static_cast<LARGE_INTEGER *>(value)->QuadPart, g_get_monotonic_time());
        return GST_PAD_PROBE_OK;
    }, &start, nullptr);
    gst_object_unref(pad);
    std::vector<gint64> first, last, lead;
    Pictures pictures(warmup);
    unsigned split = 0;
    guint64 bytes = 0;
    double cpu_start = 0;
    for (unsigned i = 0; i < warmup + count; ++i) {
        if (i == warmup) cpu_start = cpu_ms();
        GstBuffer *raw = picture(i);
        if (!raw || gst_app_src_push_buffer(GST_APP_SRC(p.source), raw) != GST_FLOW_OK) return false;
        gint64 first_at = 0, last_at = 0;
        GstClockTime pts = GST_CLOCK_TIME_NONE;
        for (unsigned part = 0; ; ++part) {
            GstSample *sample = gst_app_sink_try_pull_sample(GST_APP_SINK(p.sink), 3 * GST_SECOND);
            gint64 now = g_get_monotonic_time();
            if (!sample) {
                p.report_error();
                return false;
            }
            GstBuffer *buf = gst_sample_get_buffer(sample);
            if (!part) {
                first_at = now;
                pts = GST_BUFFER_PTS(buf);
            }
            last_at = now;
            bool valid = GST_CLOCK_TIME_IS_VALID(pts) && pts == GST_BUFFER_PTS(buf) &&
                         gst_buffer_get_size(buf) > 0 && part < 4;
            auto size = gst_buffer_get_size(buf);
            if (i >= warmup) {
                bytes += size;
            } else {
                auto &au = pictures[i];
                size_t offset = au.size();
                au.resize(offset + size);
                valid &= gst_buffer_extract(buf, 0, au.data() + offset, size) == size;
            }
            bool end = !slices || GST_BUFFER_FLAG_IS_SET(buf, GST_BUFFER_FLAG_MARKER);
            gst_sample_unref(sample);
            if (!valid) return false;
            if (end) {
                if (part && i >= warmup) ++split;
                break;
            }
        }
        auto begin = InterlockedCompareExchange64(&start.QuadPart, 0, 0);
        if (!begin || first_at < begin) return false;
        if (i >= warmup) {
            first.push_back(first_at - begin);
            last.push_back(last_at - begin);
            lead.push_back(last_at - first_at);
        }
    }
    // Include all threads and the same synthetic frame generator in both runs.
    double cpu_per_frame = (cpu_ms() - cpu_start) / count;
    gst_element_set_state(p.pipeline, GST_STATE_NULL);
    double quality = verify(codec, pictures);
    const char *status = !(quality > 0) ? "decode-failed" :
                         slices && !split ? "no-subframes" : "ok";
    verified = quality > 0 && (!slices || split > 0);
    printf("{\"round\":%u,\"codec\":\"%s\",\"path\":\"%s\",\"status\":\"%s\",\"size\":\"1920x1080\","
           "\"fpsSetting\":60,\"targetBps\":7999488,\"frames\":%u,\"splitFrames\":%u,\"bytes\":%llu,"
           "\"firstP50Ms\":%.3f,\"firstP95Ms\":%.3f,\"lastP50Ms\":%.3f,\"lastP95Ms\":%.3f,"
           "\"firstLeadP50Ms\":%.3f,\"processCpuMsPerFrame\":%.3f,"
           "\"decodedWarmupFrames\":%u,\"warmupLumaPsnrDb\":%.3f}\n",
           round, codec.c_str(), slices ? "slices" : "stock", status,
           count, split, bytes, percentile(first, 50), percentile(first, 95),
           percentile(last, 50), percentile(last, 95), percentile(lead, 50),
           cpu_per_frame, quality > 0 ? warmup : 0, quality);
    return true;
}

int main() {
    gst_registry_fork_set_enabled(FALSE);
    gst_init(nullptr, nullptr);
    bool failed = false;
    for (bool hevc : {true, false}) {
        for (unsigned round = 1; round <= 3; ++round) {
            for (bool slices : {round == 2, round != 2}) {
                bool verified = false;
                if (!run(hevc, slices, round, verified)) {
                    printf("{\"round\":%u,\"codec\":\"%s\",\"path\":\"%s\",\"status\":\"unavailable\"}\n",
                           round, hevc ? "h265" : "h264", slices ? "slices" : "stock");
                }
                if (!verified) failed = true;
                fflush(stdout);
            }
        }
    }
    gst_deinit();
    return failed ? 1 : 0;
}
