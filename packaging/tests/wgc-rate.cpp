// Compile with tools/build-windows-wgc.py --test-source, against the patched upstream TU.
#include "gstd3d11winrtcapture.cpp"
#include "gstd3d11dxgicapture.h"
#include "gstd3d11screencapturesrc.h"
#include <cassert>
#include <cstdio>
#include <thread>
#include <type_traits>
#include <utility>

using namespace ABI::Windows::Graphics::Capture;
using namespace Microsoft::WRL;

class RateSession final : public RuntimeClass<RuntimeClassFlags<WinRt>,
    IGraphicsCaptureSession, IGraphicsCaptureSession5> {
  InspectableClass(L"Zet.TestRateSession", BaseTrust);
 public:
  HRESULT STDMETHODCALLTYPE StartCapture() override { return S_OK; }
  HRESULT STDMETHODCALLTYPE get_MinUpdateInterval(TimeSpan* value) override {
    *value = interval;
    return S_OK;
  }
  HRESULT STDMETHODCALLTYPE put_MinUpdateInterval(TimeSpan value) override {
    ++writes;
    if (deny) return E_ACCESSDENIED;
    interval = value;
    return S_OK;
  }
  TimeSpan interval{166667};
  unsigned writes = 0;
  bool deny = false;
};

class LegacySession final : public RuntimeClass<RuntimeClassFlags<WinRt>, IGraphicsCaptureSession> {
  InspectableClass(L"Zet.TestLegacySession", BaseTrust);
 public:
  HRESULT STDMETHODCALLTYPE StartCapture() override { return S_OK; }
};

class TestFrame final : public RuntimeClass<RuntimeClassFlags<WinRt>, IDirect3D11CaptureFrame, IClosable> {
  InspectableClass(L"Zet.TestFrame", BaseTrust);
 public:
  unsigned closes = 0;
  STDMETHODIMP Close() override { ++closes; return S_OK; }
  STDMETHODIMP get_Surface(IDirect3DSurface**) override { return E_NOTIMPL; }
  HRESULT time_status = E_NOTIMPL;
  TimeSpan presented{};
  STDMETHODIMP get_SystemRelativeTime(TimeSpan* value) override { *value = presented; return time_status; }
  STDMETHODIMP get_ContentSize(SizeInt32*) override { return E_NOTIMPL; }
};

class TestPool final : public RuntimeClass<RuntimeClassFlags<WinRt>, IDirect3D11CaptureFramePool, IClosable> {
  InspectableClass(L"Zet.TestPool", BaseTrust);
 public:
  ComPtr<FrameArrivedHandler> handler;
  ComPtr<TestFrame> frames[2];
  ComPtr<TestFrame> before_resize;
  SizeInt32 size = {};
  bool closed = false;
  Wrappers::Event empty{CreateEventW(nullptr, FALSE, FALSE, nullptr)};
  unsigned reads = 0;
  STDMETHODIMP TryGetNextFrame(IDirect3D11CaptureFrame** result) override {
    ++reads;
    *result = frames[0].Detach();
    frames[0].Swap(frames[1]);
    if (!*result) SetEvent(empty.Get());
    return S_OK;
  }
  STDMETHODIMP add_FrameArrived(FrameArrivedHandler* cb, EventRegistrationToken* token) override {
    handler = cb;
    token->value = 42;
    return S_OK;
  }
  STDMETHODIMP remove_FrameArrived(EventRegistrationToken token) override {
    assert(token.value == 42);
    handler.Reset();
    return S_OK;
  }
  STDMETHODIMP Recreate(IDirect3DDevice*, DirectXPixelFormat, INT32 buffers, SizeInt32 new_size) override {
    assert(before_resize->closes == 1 && buffers == 2);
    size = new_size;
    return S_OK;
  }
  STDMETHODIMP Close() override { assert(!handler); closed = true; return S_OK; }
  STDMETHODIMP CreateCaptureSession(IGraphicsCaptureItem*, IGraphicsCaptureSession**) override { return E_NOTIMPL; }
  STDMETHODIMP get_DispatcherQueue(ABI::Windows::System::IDispatcherQueue**) override { return E_NOTIMPL; }
};

static guint64 stat(const GstStructure* snapshot, const char* field) {
  guint64 value = 0;
  assert(gst_structure_get_uint64(snapshot, field, &value));
  return value;
}

static void test_dxgi_frame_lease() {
  struct Duplication {
    unsigned releases = 0;
    HRESULT ReleaseFrame() { ++releases; return DXGI_ERROR_ACCESS_LOST; }
  } duplication;
  using Lease = GstD3D11DxgiFrameLease<Duplication>;
  static_assert(!std::is_copy_constructible_v<Lease> && !std::is_copy_assignable_v<Lease>);
  { GstD3D11DxgiFrameLease<Duplication> timeout; }
  assert(duplication.releases == 0);
  {
    GstD3D11DxgiFrameLease<Duplication> metadata_error;
    metadata_error.owner = &duplication;
  }
  assert(duplication.releases == 1);
  {
    GstD3D11DxgiFrameLease<Duplication> finished;
    finished.owner = &duplication;
    assert(finished.release() == DXGI_ERROR_ACCESS_LOST);
  }
  assert(duplication.releases == 2);
  std::puts("DXGI frame returned once on success or metadata failure and never on timeout");
}

static void test_dxgi_cadence() {
  for (const auto [n,d] : {std::pair{30000,1001}, {30,1}, {45,1}, {60000,1001}, {60,1}})
    assert(gst_d3d11_dxgi_event_rate(n, d));
  for (const auto [n,d] : {std::pair{0,0}, {1,1}, {29,1}, {61,1}, {120000,1001}, {120,1}, {240,1}})
    assert(!gst_d3d11_dxgi_event_rate(n, d));

  GstD3D11DxgiCadence capture{}, preview{};
  assert(!capture.events(true));
  assert(!capture.change_rate(120, 1));
  assert(!capture.change_rate(120000, 1000));
  assert(capture.change_rate(60000, 1001));
  assert(!capture.change_rate(60000, 1001));
  assert(capture.change_rate(60, 1));
  capture.previous.desktop_time = 1;
  assert(!capture.events(true));
  capture.pinned = true;
  capture.last_emit = GST_SECOND;
  assert(capture.events(true) && !capture.events(false) && !preview.events(true));
  auto frame = capture.previous;
  assert(!frame.changed_since(capture.previous, TRUE));
  ++frame.pointer_time;
  assert(frame.changed_since(capture.previous, TRUE) && !frame.changed_since(capture.previous, FALSE));
  ++frame.desktop_time;
  assert(frame.changed_since(capture.previous, TRUE) && frame.changed_since(capture.previous, FALSE));
  assert(!capture.heartbeat(GST_SECOND) && !capture.heartbeat(1250 * GST_MSECOND - 1));
  assert(capture.heartbeat(1250 * GST_MSECOND) && capture.heartbeat(GST_SECOND - 1));
  using Cadence = GstD3D11DxgiCadence;
  assert(Cadence::emitted_slot(1, 33 * GST_MSECOND, 60, 1) == 1);
  assert(Cadence::emitted_slot(1, 34 * GST_MSECOND, 60, 1) == 2);
  assert(Cadence::emitted_slot(2, 33 * GST_MSECOND, 60, 1) == 2);
  assert(Cadence::emitted_slot(0, 1001 * GST_MSECOND, 60000, 1001) == 60);
  capture.lose_duplication();
  assert(!capture.previous.desktop_time && !capture.events(true));
  capture.previous.desktop_time = 2;
  assert(!capture.events(true));
  capture = {};
  capture.pinned = true;
  capture.previous.desktop_time = 3;
  assert(capture.events(true));
  std::puts("DXGI interval selection, independent sources, cursor, heartbeat and fallback OK");
}

static void test_dxgi_frames() {
  GstD3D11DxgiFrame image{}, frame{};
  GstD3D11DxgiStats stream{}, preview{};
  auto acquire = [&](gint64 desktop, gint64 pointer, guint updates, gboolean protected_image) {
    DXGI_OUTDUPL_FRAME_INFO info{};
    info.LastPresentTime.QuadPart = desktop;
    info.LastMouseUpdateTime.QuadPart = pointer;
    info.AccumulatedFrames = updates;
    info.ProtectedContentMaskedOut = protected_image;
    return gst_d3d11_dxgi_observe_poll(&image, &info, &frame);
  };
  auto timeout = [&] { return gst_d3d11_dxgi_observe_poll(&image, nullptr, &frame); };
  assert(timeout() == GST_D3D11_DXGI_FLOW_WAIT_UPDATE);
  assert(acquire(0, 70, 0, FALSE) == GST_D3D11_DXGI_FLOW_WAIT_UPDATE);
  assert(timeout() == GST_D3D11_DXGI_FLOW_WAIT_UPDATE);
  assert(acquire(100, 0, 3, TRUE) == GST_FLOW_OK);
  gst_d3d11_dxgi_stats_delivered(&stream, &frame, TRUE);
  assert(timeout() == GST_FLOW_OK);
  gst_d3d11_dxgi_stats_delivered(&preview, &frame, TRUE);
  gst_d3d11_dxgi_stats_delivered(&stream, &frame, TRUE);
  assert(acquire(0, 110, 0, FALSE) == GST_FLOW_OK);
  gst_d3d11_dxgi_stats_delivered(&preview, &frame, TRUE);
  assert(timeout() == GST_FLOW_OK);
  gst_d3d11_dxgi_stats_delivered(&stream, &frame, TRUE);
  assert(acquire(200, 210, 1, FALSE) == GST_FLOW_OK);
  gst_d3d11_dxgi_stats_delivered(&stream, &frame, TRUE);
  assert(acquire(0, 250, 0, FALSE) == GST_FLOW_OK);
  gst_d3d11_dxgi_stats_delivered(&stream, &frame, FALSE);

  auto* stats = gst_d3d11_dxgi_stats_snapshot(&stream);
  assert(stat(stats, "frames") == 5 && stat(stats, "desktop-frames") == 2);
  assert(stat(stats, "cursor-only-frames") == 1 && stat(stats, "repeated-frames") == 2);
  gboolean active = TRUE;
  assert(gst_structure_get_boolean(stats, "event-active", &active) && !active);
  stream.event_active = TRUE;
  GstStructure* running = gst_d3d11_dxgi_stats_snapshot(&stream);
  assert(gst_structure_get_boolean(running, "event-active", &active) && active);
  gst_structure_free(running);
  assert(stat(stats, "timeouts") == 2 && stat(stats, "acquired-desktop-frames") == 2);
  assert(stat(stats, "accumulated-frames") == 4 && stat(stats, "coalesced-frames") == 2);
  assert(stat(stats, "protected-masked-frames") == 3);
  gst_structure_free(stats);
  stats = gst_d3d11_dxgi_stats_snapshot(&preview);
  assert(stat(stats, "desktop-frames") == 1 && stat(stats, "cursor-only-frames") == 1);
  assert(stat(stats, "acquired-desktop-frames") == 0 && stat(stats, "accumulated-frames") == 0);
  gst_structure_free(stats);
  image = {}; // A new duplication surface cannot reuse an old image after ACCESS_LOST.
  assert(timeout() == GST_D3D11_DXGI_FLOW_WAIT_UPDATE);
  std::puts("DXGI first image, desktop, cursor-only, cached, masked and shared-source accounting OK");
}

static void test_strict_capture() {
  auto* pipeline = gst_pipeline_new(nullptr);
  auto* source = GST_BASE_SRC(g_object_new(gst_d3d11_screen_capture_src_get_type(), nullptr));
  gst_bin_add(GST_BIN(pipeline), GST_ELEMENT(source));
  auto* klass = G_OBJECT_GET_CLASS(source);
  auto* property = g_object_class_find_property(klass, "dxgi-capture-stats");
  assert(property && G_PARAM_SPEC_VALUE_TYPE(property) == GST_TYPE_STRUCTURE);
  assert((property->flags & G_PARAM_READABLE) && !(property->flags & G_PARAM_WRITABLE));
  auto* refresh = g_object_class_find_property(klass, "dxgi-refresh");
  assert(refresh && G_PARAM_SPEC_VALUE_TYPE(refresh) == G_TYPE_BOOLEAN);
  assert((refresh->flags & G_PARAM_WRITABLE) && !(refresh->flags & G_PARAM_READABLE));
  g_object_set(source, "dxgi-refresh", TRUE, nullptr);
  gboolean strict = TRUE;
  GstStructure* idle = nullptr;
  g_object_get(source, "strict-capture-api", &strict, "dxgi-capture-stats", &idle, nullptr);
  assert(!strict && !idle);
  g_object_set(source, "strict-capture-api", TRUE, nullptr);
  auto* bus = gst_element_get_bus(pipeline);
  auto rejects = [&] {
    assert(!GST_BASE_SRC_GET_CLASS(source)->start(source));
    auto* message = gst_bus_timed_pop_filtered(bus, GST_SECOND, GST_MESSAGE_ERROR);
    assert(message);
    GError* error = nullptr;
    gst_message_parse_error(message, &error, nullptr);
    assert(error && g_str_has_prefix(error->message, "Strict capture requires an explicit monitor or a WGC window"));
    g_error_free(error);
    gst_message_unref(message);
  };
  rejects(); // No implicit primary monitor.
  if (g_object_class_find_property(klass, "window-handle")) {
    g_object_set(source, "window-handle", (guint64) 1, "capture-api", 0, nullptr);
    rejects(); // A DXGI request cannot open a monitor in place of a window.
  }
  gst_object_unref(bus);
  gst_object_unref(pipeline);
  std::puts("Strict DXGI/WGC target validation and idle properties OK");
}

static void test_frame_age() {
  auto frame = Make<TestFrame>();
  guint64 age = 0;
  assert(!GstD3D11WinRTCaptureInner::FrameAge(frame.Get(), 1000, age));
  frame->time_status = S_OK;
  for (gint64 invalid : {-1, 0, 1001}) {
    frame->presented.Duration = invalid;
    assert(!GstD3D11WinRTCaptureInner::FrameAge(frame.Get(), 1000, age));
  }
  frame->presented.Duration = 470;
  assert(GstD3D11WinRTCaptureInner::FrameAge(frame.Get(), 1000, age) && age == 53);
  assert(GstD3D11WinRTCaptureInner::FrameAge(frame.Get(), 470, age) && age == 0);

  LARGE_INTEGER frequency, before, after;
  assert(QueryPerformanceFrequency(&frequency) && QueryPerformanceCounter(&before));
  auto ticks = [&](LARGE_INTEGER qpc) {
    return gst_util_uint64_scale(qpc.QuadPart, 10000000, frequency.QuadPart);
  };
  const guint64 start = ticks(before);
  const guint64 presented = start > 2500000 ? start - 2500000 : 1;
  frame->presented.Duration = presented;
  assert(GstD3D11WinRTCaptureInner::MeasureAge(frame.Get(), age));
  assert(QueryPerformanceCounter(&after));
  assert(age >= (start - presented) / 10 && age <= (ticks(after) - presented) / 10);
}

static void test_frame_arrival() {
  auto pool = Make<TestPool>();
  ComPtr<FrameArrivedHandler> late_callback;
  CRITICAL_SECTION lock;
  InitializeCriticalSection(&lock);
  {
    GstD3D11WinRTCaptureInner capture;
    assert(SUCCEEDED(pool.As(&capture.pool)));
    assert(SUCCEEDED(capture.WatchFrames()));
    late_callback = pool->handler;
    gboolean flushing = FALSE;
    auto older = Make<TestFrame>();
    auto newest = Make<TestFrame>();
    std::thread producer([&] {
      assert(WaitForSingleObject(pool->empty.Get(), 2000) == WAIT_OBJECT_0);
      // The streaming thread is still inside WaitForFrame.
      auto* idle = gst_d3d11_wgc_stats_snapshot(&capture.arrival->stats);
      assert(stat(idle, "arrivals") == 0 && stat(idle, "frames") == 0);
      gst_structure_free(idle);
      Sleep(10);
      GstD3D11CSLockGuard guard(&lock);
      pool->frames[0] = older;
      pool->frames[1] = newest;
      assert(SUCCEEDED(pool->handler->Invoke(pool.Get(), nullptr)));
    });
    {
      GstD3D11CSLockGuard guard(&lock);
      CaptureFrame picked;
      assert(SUCCEEDED(capture.WaitForFrame(picked, &lock, flushing)));
      assert(picked.value.Get() == newest.Get());
      assert(pool->reads == 3 && older->closes == 1 && newest->closes == 0);
      pool->before_resize = newest;
      assert(SUCCEEDED(capture.ResizePool(picked, {1920, 1080})));
      assert(!picked.value && pool->size.Width == 1920 && pool->size.Height == 1080);
    }
    producer.join();
    assert(newest->closes == 1);
    auto* stats = &capture.arrival->stats;
    auto* first = gst_d3d11_wgc_stats_snapshot(stats);
    // The notification is visible even before the output buffer is ready.
    assert(stat(first, "arrivals") == 1 && stat(first, "frames") == 0);
    gst_d3d11_wgc_stats_frame_delivered(stats, 100, 200);
    auto* emitted = gst_d3d11_wgc_stats_snapshot(stats);
    assert(stat(first, "frames") == 0);  // Returned snapshots are independent.
    assert(stat(emitted, "arrivals") == 1 && stat(emitted, "frames") == 1);
    assert(stat(emitted, "superseded") == 1 && stat(emitted, "wait-us") > 0);
    assert(stat(emitted, "clock-us") == 100 && stat(emitted, "pool-us") == 200);
    for (const char* name : {"device-lock-us", "copy-submit-us", "frame-age-us", "age-samples"})
      assert(stat(emitted, name) == 0);
    gst_structure_free(emitted);
    gst_structure_free(first);

    for (bool close_window : {false, true}) {
      flushing = FALSE;
      unsigned reads = pool->reads;
      std::thread stop([&] {
        assert(WaitForSingleObject(pool->empty.Get(), 2000) == WAIT_OBJECT_0);
        GstD3D11CSLockGuard guard(&lock);
        capture.closed = close_window;
        flushing = !close_window;
        SetEvent(capture.arrival->event.Get());
      });
      {
        GstD3D11CSLockGuard guard(&lock);
        CaptureFrame idle;
        assert(SUCCEEDED(capture.WaitForFrame(idle, &lock, flushing)));
        assert((flushing || capture.closed) && !idle.value && pool->reads == reads + 1);
      }
      stop.join();
    }
    capture.closed = false;
    pool->frames[0] = Make<TestFrame>();
    auto after_resize = pool->frames[0];
    assert(SUCCEEDED(pool->handler->Invoke(pool.Get(), nullptr)));
    {
      GstD3D11CSLockGuard guard(&lock);
      CaptureFrame picked;
      assert(SUCCEEDED(capture.WaitForFrame(picked, &lock, flushing)));
      assert(picked.value.Get() == after_resize.Get());
    }
    assert(after_resize->closes == 1);
    gst_d3d11_wgc_stats_frame_delivered(stats, 1, 20);
    auto* next = gst_d3d11_wgc_stats_snapshot(stats);
    assert(stat(next, "arrivals") == 2 && stat(next, "frames") == 2 && stat(next, "superseded") == 1);
    assert(stat(next, "clock-us") == 101 && stat(next, "pool-us") == 220);
    gst_structure_free(next);
  }
  DeleteCriticalSection(&lock);
  assert(pool->closed && !pool->handler && SUCCEEDED(late_callback->Invoke(nullptr, nullptr)));
  std::puts("Event wake, newest frame, resize, surface return, stop, close and late callback OK");
}

int main() {
  gst_init(nullptr, nullptr);
  GST_DEBUG_CATEGORY_INIT(gst_d3d11_screen_capture_debug, "zet-wgc-test", 0, "WGC rate test");
  auto* klass = G_OBJECT_CLASS(g_type_class_ref(gst_d3d11_screen_capture_src_get_type()));
  auto* status = g_object_class_find_property(klass, "wgc-high-rate-active");
  assert(status && (status->flags & G_PARAM_READABLE) && !(status->flags & G_PARAM_WRITABLE));
  auto* stats = g_object_class_find_property(klass, "wgc-capture-stats");
  assert(stats && G_PARAM_SPEC_VALUE_TYPE(stats) == GST_TYPE_STRUCTURE);
  assert((stats->flags & G_PARAM_READABLE) && !(stats->flags & G_PARAM_WRITABLE));
  auto* source = g_object_new(gst_d3d11_screen_capture_src_get_type(), nullptr);
  GstStructure* idle = nullptr;
  g_object_get(source, "wgc-capture-stats", &idle, nullptr);
  assert(!idle);  // No WGC session on an idle source.
  g_object_unref(source);
  g_type_class_unref(klass);

  for (int fps : {60, 120, 200, 240}) {
    GstD3D11WinRTCaptureInner capture;
    auto session = Make<RateSession>();
    assert(SUCCEEDED(session.As(&capture.session)));
    assert(!capture.ConfigureRate(60000, 1001));
    assert(!capture.ConfigureRate(59, 1));
    assert(session->writes == 0);
    assert(capture.ConfigureRate(fps * 1001, 1001));
    assert(session->interval.Duration == 10000);  // TimeSpan uses 100 ns ticks.
    assert(capture.ConfigureRate(fps, 1) && session->writes == 1);
    assert(!capture.ConfigureRate(30, 1));
    assert(session->writes == 2 && session->interval.Duration == 166667);
    session->deny = true;
    assert(!capture.ConfigureRate(fps, 1) && session->interval.Duration == 166667);
    std::printf("%d fps: 1 ms, original restored, rejection reported\n", fps);
  }

  GstD3D11WinRTCaptureInner legacy;
  auto session = Make<LegacySession>();
  assert(SUCCEEDED(session.As(&legacy.session)));
  assert(!legacy.ConfigureRate(200, 1));
  std::puts("Legacy session and GObject status OK");
  test_frame_age();
  test_frame_arrival();
  test_dxgi_frame_lease();
  test_dxgi_cadence();
  test_dxgi_frames();
  test_strict_capture();
  std::puts("Independent WGC timing snapshots, pool replacements and compositor QPC age OK");
}
