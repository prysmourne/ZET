// Optional Zet QA plugin. D3D11 NV12 in, one or more byte-stream NAL groups
// per picture out. The stock NVENC elements expose only whole access units.
// Build with tools/build-windows-wgc.py --nvenc-bench <Windows release ZIP>
// and the normal source and SDK arguments. Run Run-nvenc-bench.cmd first.
// To try a validated build, place gstzetnvenc.dll in the QA host's private
// gstreamer/lib/gstreamer-1.0 folder and start with ZET_QA_NVENC_SLICES=1.
#include <gst/d3d11/gstd3d11.h>
#include <gst/video/gstvideoencoder.h>
#include <nvEncodeAPI.h>
#include <new>

static constexpr unsigned slices = 4;
static constexpr unsigned max_au = 16 * 1024 * 1024;

struct DeviceLock {
    GstD3D11Device *device;
    explicit DeviceLock(GstD3D11Device *d) : device(d) { gst_d3d11_device_lock(d); }
    ~DeviceLock() { gst_d3d11_device_unlock(device); }
};

struct Encoder {
    HMODULE library = nullptr;
    NV_ENCODE_API_FUNCTION_LIST api = {NV_ENCODE_API_FUNCTION_LIST_VER};
    NV_ENC_INITIALIZE_PARAMS init = {NV_ENC_INITIALIZE_PARAMS_VER};
    NV_ENC_CONFIG config = {NV_ENC_CONFIG_VER};
    void *session = nullptr;
    GstD3D11Device *device = nullptr;
    ID3D11Texture2D *texture = nullptr;
    NV_ENC_REGISTERED_PTR resource = nullptr;
    NV_ENC_INPUT_PTR mapped = nullptr;
    NV_ENC_OUTPUT_PTR output = nullptr;
    uint32_t *offsets = nullptr;
    unsigned index = 0;
    bool hevc = false;

    ~Encoder() {
        if (session) {
            DeviceLock lock(device);
            if (mapped) api.nvEncUnmapInputResource(session, mapped);
            if (resource) api.nvEncUnregisterResource(session, resource);
            if (output) api.nvEncDestroyBitstreamBuffer(session, output);
            api.nvEncDestroyEncoder(session);
        }
        if (texture) texture->Release();
        if (device) gst_object_unref(device);
        if (library) FreeLibrary(library);
        g_free(offsets);
    }

    bool supports(NV_ENC_CAPS cap) {
        NV_ENC_CAPS_PARAM query = {NV_ENC_CAPS_PARAM_VER};
        query.capsToQuery = cap;
        int value = 0;
        return api.nvEncGetEncodeCaps(session, init.encodeGUID, &query, &value) == NV_ENC_SUCCESS && value > 0;
    }

    bool open(GstD3D11Device *source, bool h265, unsigned width, unsigned height, unsigned fps, unsigned bps) {
        hevc = h265;
        device = GST_D3D11_DEVICE(gst_object_ref(source));
        library = LoadLibraryExW(L"nvEncodeAPI64.dll", nullptr, LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!library) return false;
        auto create = reinterpret_cast<decltype(&NvEncodeAPICreateInstance)>(
            GetProcAddress(library, "NvEncodeAPICreateInstance"));
        if (!create || create(&api) != NV_ENC_SUCCESS) return false;
        DeviceLock lock(device);
        ID3D11Device *d3d = gst_d3d11_device_get_device_handle(device);
        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open = {NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER};
        open.device = d3d;
        open.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
        open.apiVersion = NVENCAPI_VERSION;
        if (api.nvEncOpenEncodeSessionEx(&open, &session) != NV_ENC_SUCCESS) return false;
        init.encodeGUID = hevc ? NV_ENC_CODEC_HEVC_GUID : NV_ENC_CODEC_H264_GUID;
        if (!supports(NV_ENC_CAPS_SUPPORT_SUBFRAME_READBACK) ||
            !supports(NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE)) return false;
        init.encodeWidth = init.darWidth = width;
        init.encodeHeight = init.darHeight = height;
        init.frameRateNum = fps;
        init.frameRateDen = 1;
        init.enablePTD = 1;
        init.presetGUID = NV_ENC_PRESET_P1_GUID;
        init.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        init.enableSubFrameWrite = 1;
        init.reportSliceOffsets = 1;
        // The driver requires one entry per macroblock, not one per slice.
        offsets = g_try_new0(uint32_t, ((width + 15) / 16) * ((height + 15) / 16));
        if (!offsets) return false;
        NV_ENC_PRESET_CONFIG preset = {NV_ENC_PRESET_CONFIG_VER};
        preset.presetCfg.version = NV_ENC_CONFIG_VER;
        if (api.nvEncGetEncodePresetConfigEx(session, init.encodeGUID, init.presetGUID,
                init.tuningInfo, &preset) != NV_ENC_SUCCESS) return false;
        config = preset.presetCfg;
        config.profileGUID = hevc ? NV_ENC_HEVC_PROFILE_MAIN_GUID : NV_ENC_H264_PROFILE_BASELINE_GUID;
        config.frameIntervalP = 1;
        config.gopLength = fps * 30;
        config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
        config.rcParams.averageBitRate = config.rcParams.maxBitRate = bps;
        config.rcParams.zeroReorderDelay = 1;
        config.rcParams.enableLookahead = 0;
        if (hevc) {
            auto &h = config.encodeCodecConfig.hevcConfig;
            h.sliceMode = 3;
            h.sliceModeData = slices;
            h.idrPeriod = config.gopLength;
            h.repeatSPSPPS = 1;
        } else {
            auto &h = config.encodeCodecConfig.h264Config;
            h.sliceMode = 3;
            h.sliceModeData = slices;
            h.idrPeriod = config.gopLength;
            h.repeatSPSPPS = 1;
            h.entropyCodingMode = NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC;
        }
        init.encodeConfig = &config;
        if (api.nvEncInitializeEncoder(session, &init) != NV_ENC_SUCCESS) return false;
        NV_ENC_CREATE_BITSTREAM_BUFFER bits = {NV_ENC_CREATE_BITSTREAM_BUFFER_VER};
        if (api.nvEncCreateBitstreamBuffer(session, &bits) != NV_ENC_SUCCESS) return false;
        output = bits.bitstreamBuffer;
        // Only one picture can be in flight. Register a persistent texture
        // once and leave the capture pool free while downstream sends slices.
        D3D11_TEXTURE2D_DESC desc = {};
        desc.Width = width;
        desc.Height = height;
        desc.ArraySize = desc.MipLevels = desc.SampleDesc.Count = 1;
        desc.Format = DXGI_FORMAT_NV12;
        desc.BindFlags = D3D11_BIND_RENDER_TARGET;
        if (FAILED(d3d->CreateTexture2D(&desc, nullptr, &texture))) return false;
        NV_ENC_REGISTER_RESOURCE reg = {NV_ENC_REGISTER_RESOURCE_VER};
        reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.resourceToRegister = texture;
        reg.width = width;
        reg.height = height;
        reg.bufferFormat = NV_ENC_BUFFER_FORMAT_NV12;
        if (api.nvEncRegisterResource(session, &reg) != NV_ENC_SUCCESS) return false;
        resource = reg.registeredResource;
        return true;
    }

    bool submit(GstD3D11Memory *mem, bool idr, unsigned bps) {
        D3D11_TEXTURE2D_DESC desc;
        if (mem->device != device || !gst_d3d11_memory_get_texture_desc(mem, &desc) ||
            desc.Format != DXGI_FORMAT_NV12 || desc.Width < init.encodeWidth || desc.Height < init.encodeHeight)
            return false;
        DeviceLock lock(device);
        if (config.rcParams.averageBitRate != bps) {
            config.rcParams.averageBitRate = config.rcParams.maxBitRate = bps;
            NV_ENC_RECONFIGURE_PARAMS change = {NV_ENC_RECONFIGURE_PARAMS_VER};
            change.reInitEncodeParams = init;
            if (api.nvEncReconfigureEncoder(session, &change) != NV_ENC_SUCCESS) return false;
        }
        GstMapInfo data = GST_MAP_INFO_INIT;
        if (!gst_memory_map(&mem->mem, &data, GstMapFlags(GST_MAP_READ | GST_MAP_D3D11))) return false;
        D3D11_BOX area = {0, 0, 0, init.encodeWidth, init.encodeHeight, 1};
        gst_d3d11_device_get_device_context_handle(device)->CopySubresourceRegion(
            texture, 0, 0, 0, 0, gst_d3d11_memory_get_resource_handle(mem),
            gst_d3d11_memory_get_subresource_index(mem), &area);
        gst_memory_unmap(&mem->mem, &data);
        NV_ENC_MAP_INPUT_RESOURCE map = {NV_ENC_MAP_INPUT_RESOURCE_VER};
        map.registeredResource = resource;
        if (api.nvEncMapInputResource(session, &map) != NV_ENC_SUCCESS) return false;
        mapped = map.mappedResource;
        NV_ENC_PIC_PARAMS pic = {NV_ENC_PIC_PARAMS_VER};
        pic.inputWidth = init.encodeWidth;
        pic.inputHeight = init.encodeHeight;
        pic.inputBuffer = mapped;
        pic.bufferFmt = map.mappedBufferFmt;
        pic.outputBitstream = output;
        pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        pic.frameIdx = index++;
        if (idr || !pic.frameIdx)
            pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        return api.nvEncEncodePicture(session, &pic) == NV_ENC_SUCCESS;
    }

    // Publish only NALs delimited by a following start code until the driver
    // reports all four slices. No driver offsets are trusted as byte lengths.
    unsigned boundary(const guint8 *data, unsigned size, bool final) const {
        unsigned count = 0, last = 0;
        for (unsigned i = 2; i + (hevc ? 2 : 1) < size; ++i) {
            if (data[i] != 1 || data[i - 1] || data[i - 2]) continue;
            unsigned type = hevc ? ((data[i + 1] >> 1) & 63) : (data[i + 1] & 31);
            if (hevc ? type < 32 : (type == 1 || type == 5)) {
                ++count;
                last = i >= 3 && !data[i - 3] ? i - 3 : i - 2;
            }
        }
        if (final) return count == slices ? size : 0;
        return count >= 2 ? last : 0;
    }

    GstFlowReturn read(GstVideoEncoder *encoder, GstVideoCodecFrame *frame) {
        // Only publish after validating a complete first IDR. An unsupported
        // readback layout then fails before Zet commits to this encoder.
        unsigned sent = 0, seen = 0;
        gint64 deadline = g_get_monotonic_time() + G_TIME_SPAN_SECOND;
        while (g_get_monotonic_time() < deadline) {
            NV_ENC_LOCK_BITSTREAM bits = {NV_ENC_LOCK_BITSTREAM_VER};
            bits.outputBitstream = output;
            bits.sliceOffsets = offsets;
            bits.doNotWait = 1;
            auto status = api.nvEncLockBitstream(session, &bits);
            if (status == NV_ENC_ERR_LOCK_BUSY) {
                SwitchToThread();
                continue;
            }
            if (status != NV_ENC_SUCCESS) return GST_FLOW_ERROR;
            bool final = bits.numSlices == slices;
            unsigned size = bits.bitstreamSizeInBytes;
            auto bytes = static_cast<const guint8 *>(bits.bitstreamBufferPtr);
            bool valid = bytes && size <= max_au && size >= sent &&
                         (index != 1 || !final || bits.pictureType == NV_ENC_PIC_TYPE_IDR) &&
                         bits.numSlices >= seen && bits.numSlices <= slices;
            unsigned end = 0;
            if (valid && bits.numSlices > seen && (final || index > 1)) {
                end = boundary(bytes, size, final);
                valid = end >= sent && (!final || end > sent);
            }
            seen = bits.numSlices;
            if (valid && end > sent) {
                if (bits.pictureType == NV_ENC_PIC_TYPE_IDR) GST_VIDEO_CODEC_FRAME_SET_SYNC_POINT(frame);
                frame->output_buffer = gst_buffer_new_memdup(bytes + sent, end - sent);
                valid = frame->output_buffer != nullptr;
                sent = end;
            }
            if (api.nvEncUnlockBitstream(session, output) != NV_ENC_SUCCESS || !valid)
                return GST_FLOW_ERROR;
            if (final) {
                DeviceLock lock(device);
                if (api.nvEncUnmapInputResource(session, mapped) != NV_ENC_SUCCESS) return GST_FLOW_ERROR;
                mapped = nullptr;
                return GST_FLOW_OK;
            }
            if (frame->output_buffer) {
                GstFlowReturn flow = gst_video_encoder_finish_subframe(encoder, frame);
                if (flow != GST_FLOW_OK) return flow;
            } else {
                SwitchToThread();
            }
        }
        return GST_FLOW_ERROR;
    }
};

struct ZetNv {
    GstVideoEncoder parent;
    Encoder *encoder;
    guint width, height, fps;
    gboolean hevc;
    gint bitrate;
};
using ZetNvClass = GstVideoEncoderClass;
G_DEFINE_TYPE(ZetNv, zet_nv, GST_TYPE_VIDEO_ENCODER)

enum { PROP_HEVC = 1, PROP_FPS, PROP_BITRATE };

static gboolean stop(GstVideoEncoder *enc) {
    auto self = reinterpret_cast<ZetNv *>(enc);
    delete self->encoder;
    self->encoder = nullptr;
    return TRUE;
}

static gboolean set_format(GstVideoEncoder *enc, GstVideoCodecState *input) {
    auto self = reinterpret_cast<ZetNv *>(enc);
    stop(enc);
    self->width = GST_VIDEO_INFO_WIDTH(&input->info);
    self->height = GST_VIDEO_INFO_HEIGHT(&input->info);
    // Private caps avoid implying alignment=nal for grouped Annex B slices.
    auto caps = gst_caps_new_empty_simple("video/x-zet-nvenc");
    auto output = gst_video_encoder_set_output_state(enc, caps, input);
    if (!output) return FALSE;
    gst_video_codec_state_unref(output);
    return gst_video_encoder_negotiate(enc);
}

static GstFlowReturn handle_frame(GstVideoEncoder *enc, GstVideoCodecFrame *frame) {
    auto self = reinterpret_cast<ZetNv *>(enc);
    auto raw = gst_buffer_peek_memory(frame->input_buffer, 0);
    GstFlowReturn flow = GST_FLOW_ERROR;
    if (raw && gst_is_d3d11_memory(raw)) {
        auto mem = reinterpret_cast<GstD3D11Memory *>(raw);
        auto bps = g_atomic_int_get(&self->bitrate);
        bool ready = self->encoder != nullptr;
        if (!ready) {
            self->encoder = new (std::nothrow) Encoder();
            ready = self->encoder && self->encoder->open(mem->device, self->hevc, self->width,
                                                        self->height, self->fps, bps);
        }
        if (ready && self->encoder->submit(mem, GST_VIDEO_CODEC_FRAME_IS_FORCE_KEYFRAME(frame), bps))
            flow = self->encoder->read(enc, frame);
    }
    if (flow != GST_FLOW_OK) {
        if (flow == GST_FLOW_ERROR)
            GST_ELEMENT_ERROR(enc, STREAM, ENCODE, ("NVENC slice readback unavailable or inconsistent"), (nullptr));
        gst_buffer_replace(&frame->output_buffer, nullptr);
        gst_video_encoder_finish_frame(enc, frame);
        stop(enc);
        return flow;
    }
    return gst_video_encoder_finish_frame(enc, frame);
}

static void zet_nv_class_init(ZetNvClass *klass) {
    auto object = G_OBJECT_CLASS(klass);
    object->set_property = [](GObject *obj, guint id, const GValue *v, GParamSpec *ps) {
        auto self = reinterpret_cast<ZetNv *>(obj);
        switch (id) {
            case PROP_HEVC: self->hevc = g_value_get_boolean(v); break;
            case PROP_FPS: self->fps = g_value_get_uint(v); break;
            case PROP_BITRATE: g_atomic_int_set(&self->bitrate, g_value_get_int(v)); break;
            default: G_OBJECT_WARN_INVALID_PROPERTY_ID(obj, id, ps);
        }
    };
    object->get_property = [](GObject *obj, guint id, GValue *v, GParamSpec *ps) {
        auto self = reinterpret_cast<ZetNv *>(obj);
        switch (id) {
            case PROP_HEVC: g_value_set_boolean(v, self->hevc); break;
            case PROP_FPS: g_value_set_uint(v, self->fps); break;
            case PROP_BITRATE: g_value_set_int(v, g_atomic_int_get(&self->bitrate)); break;
            default: G_OBJECT_WARN_INVALID_PROPERTY_ID(obj, id, ps);
        }
    };
    g_object_class_install_property(object, PROP_HEVC, g_param_spec_boolean(
        "hevc", "HEVC", "Use HEVC instead of H.264", FALSE, G_PARAM_READWRITE));
    g_object_class_install_property(object, PROP_FPS, g_param_spec_uint(
        "fps", "Frame rate", "Target frames per second", 1, 240, 60, G_PARAM_READWRITE));
    g_object_class_install_property(object, PROP_BITRATE, g_param_spec_int(
        "bitrate", "Bitrate", "Bitrate in bits per second", 1, G_MAXINT, 8000000,
        GParamFlags(G_PARAM_READWRITE | GST_PARAM_MUTABLE_PLAYING)));
    auto element = GST_ELEMENT_CLASS(klass);
    gst_element_class_set_static_metadata(element, "Zet NVENC readback test", "Codec/Encoder/Video",
                                         "Emit D3D11 encoded slices before the end of each picture", "Zet");
    static GstStaticPadTemplate sink = GST_STATIC_PAD_TEMPLATE("sink", GST_PAD_SINK, GST_PAD_ALWAYS,
        GST_STATIC_CAPS("video/x-raw(memory:D3D11Memory),format=NV12,width=(int)[ 2, 8192 ],height=(int)[ 2, 8192 ]"));
    static GstStaticPadTemplate src = GST_STATIC_PAD_TEMPLATE("src", GST_PAD_SRC, GST_PAD_ALWAYS,
        GST_STATIC_CAPS("video/x-zet-nvenc"));
    gst_element_class_add_static_pad_template(element, &sink);
    gst_element_class_add_static_pad_template(element, &src);
    klass->set_format = set_format;
    klass->handle_frame = handle_frame;
    klass->stop = stop;
}

static void zet_nv_init(ZetNv *self) {
    self->fps = 60;
    self->bitrate = 8000000;
}

static gboolean plugin_init(GstPlugin *plugin) {
    return gst_element_register(plugin, "zetnvenc", GST_RANK_NONE, zet_nv_get_type());
}

#define PACKAGE "zetnvenc"
GST_PLUGIN_DEFINE(GST_VERSION_MAJOR, GST_VERSION_MINOR, zetnvenc, "Zet subframe test",
                  plugin_init, "1.0", "MIT/X11", PACKAGE, "https://github.com/prysmourne/ZET")
