// Volcengine RTC bridge for RustDesk's already encoded video stream.
//
// The host pushes RustDesk-encoded H.264/H.265 access units into the RTC SDK as
// an external encoded video source. The viewer registers an encoded frame
// observer and hands the frames back to RustDesk's normal receive path.
//
// Nothing here decodes or re-encodes: the SDK is only used as a transport.

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <mutex>
#include <string>
#include <vector>

// The SDK headers gate the Windows branch of BYTERTC_STATIC_API on WIN32,
// which MSVC never defines (it defines _WIN32), so the GCC visibility
// attribute leaks through and breaks MSVC. Force the Windows path here.
#if defined(_MSC_VER) && !defined(WIN32)
#define WIN32
#endif

#include "bytertc_engine.h"
#include "rtc/bytertc_video_frame.h"

namespace {

using namespace bytertc;

struct FrameCb {
    void (*fn)(int, const uint8_t*, int, int, int, int, int);
    int display;
};

std::mutex g_cb_mutex;
FrameCb g_frame_cb = {nullptr, 0};

IRTCEngine* g_engine = nullptr;
IRTCRoom* g_room = nullptr;
bool g_publisher = false;

class RemoteEncodedObserver : public IRemoteEncodedVideoFrameObserver {
public:
    void onRemoteEncodedVideoFrame(const char* stream_id, const StreamInfo& stream_info,
                                   const IEncodedVideoFrame& frame) override {
        (void)stream_id;
        (void)stream_info;
        const uint8_t* data = frame.data();
        int size = frame.dataSize();
        if (!data || size <= 0) {
            return;
        }
        int key = frame.pictureType() == kVideoPictureTypeI ? 1 : 0;
        int codec = frame.codecType() == kVideoCodecTypeByteVC1 ? 2 : 1;
        std::lock_guard<std::mutex> lock(g_cb_mutex);
        if (!g_frame_cb.fn) {
            return;
        }
        g_frame_cb.fn(g_frame_cb.display, data, size, frame.width(), frame.height(), key, codec);
    }
};

RemoteEncodedObserver g_observer;

// Tells the SDK that we feed encoded frames ourselves. The callbacks carry no
// work for us: RustDesk's own encoder owns frame rate, bitrate and key frames.
class ExternalEncoderHandler : public IExternalVideoEncoderEventHandler {
public:
    void onStart(const char* stream_id, const StreamInfo& stream_info) override {
        (void)stream_id;
        (void)stream_info;
    }
    void onStop(const char* stream_id, const StreamInfo& stream_info) override {
        (void)stream_id;
        (void)stream_info;
    }
    void onRateUpdate(const char* stream_id, const StreamInfo& stream_info, int32_t video_index,
                      VideoRateInfo info) override {
        (void)stream_id;
        (void)stream_info;
        (void)video_index;
        (void)info;
    }
    void onRequestKeyFrame(const char* stream_id, const StreamInfo& stream_info,
                           int32_t video_index) override {
        (void)stream_id;
        (void)stream_info;
        (void)video_index;
    }
    void onActiveVideoLayer(const char* stream_id, const StreamInfo& stream_info,
                            int32_t video_index, bool active) override {
        (void)stream_id;
        (void)stream_info;
        (void)video_index;
        (void)active;
    }
};

ExternalEncoderHandler g_encoder_handler;

// The SDK requires a handler at creation; it also reports why creation or the
// room join failed, which is otherwise invisible.
class EngineEventHandler : public IRTCEngineEventHandler {
public:
    void onError(int err) override {
        fprintf(stderr, "vrtc: sdk error %d\n", err);
        fflush(stderr);
    }
    void onWarning(int warn) override {
        fprintf(stderr, "vrtc: sdk warning %d\n", warn);
        fflush(stderr);
    }
    void onLoginResult(const char* uid, int error_code, int elapsed) override {
        fprintf(stderr, "vrtc: login uid=%s code=%d elapsed=%d\n", uid ? uid : "", error_code,
                elapsed);
        fflush(stderr);
    }
};

EngineEventHandler g_engine_handler;

int free_frame_data(uint8_t* data, int size, void* opaque) {
    (void)size;
    (void)opaque;
    delete[] data;
    return 0;
}

}  // namespace

extern "C" {

// publisher != 0: host role, pushes encoded frames.
// publisher == 0: viewer role, receives encoded frames through frame_cb.
int vrtc_init(const char* app_id, const char* token, const char* room_id, const char* uid,
              const char* remote_uid, int publisher, int width, int height, int fps,
              int bitrate_kbps,
              void (*frame_cb)(int, const uint8_t*, int, int, int, int, int), int display) {
    if (g_engine) {
        return -3;
    }
    {
        std::lock_guard<std::mutex> lock(g_cb_mutex);
        g_frame_cb = {frame_cb, display};
    }

    EngineConfig engine_config;
    engine_config.app_id = app_id;
    // The SDK defaults to fetching its access node over KCP (UDP), which times
    // out on networks that only allow HTTP egress; the HTTP get-access path must
    // be selected explicitly. VOLC_RTC_PARAMETERS overrides the JSON.
    const char* params = getenv("VOLC_RTC_PARAMETERS");
    engine_config.parameters =
        params ? params : "{\"enable_kcp_get_access\":false}";
    g_engine = IRTCEngine::createRTCEngine(engine_config, &g_engine_handler);
    if (!g_engine) {
        return -1;
    }
    g_publisher = publisher != 0;

    int rc = g_engine->registerRemoteEncodedVideoFrameObserver(&g_observer);
    if (rc != 0) {
        return rc;
    }

    if (g_publisher) {
        // Custom capture: RustDesk hands us raw I420 frames and the SDK encodes
        // them. Its external *encoded* frame API only accepts H.264/ByteVC1, and
        // RustDesk's software encoders emit VP9/AV1 on machines without a
        // hardware H.264/H.265 encoder.
        rc = g_engine->setVideoSourceType(kVideoSourceTypeExternal);
        if (rc != 0) {
            return rc;
        }
        VideoEncoderConfig encoder_config;
        encoder_config.width = width;
        encoder_config.height = height;
        encoder_config.frame_rate = fps;
        encoder_config.max_bitrate = bitrate_kbps;
        encoder_config.min_bitrate = bitrate_kbps / 4;
        encoder_config.key_frame_interval_ms = 2000;
        encoder_config.encoder_preference = kVideoEncodePreferenceQuality;
        rc = g_engine->setVideoEncoderConfig(encoder_config);
        if (rc != 0) {
            return rc;
        }
        // Not needed for a raw external source (the SDK encodes internally);
        // kept best-effort so an SDK that rejects it still joins the room.
        g_engine->setExternalVideoEncoderEventHandler(&g_encoder_handler);
    }

    g_room = g_engine->createRTCRoom(room_id);
    if (!g_room) {
        return -2;
    }

    // The viewer tells the SDK not to decode the publisher's stream: frames are
    // delivered as-is through the encoded frame observer above.
    if (!g_publisher && remote_uid && remote_uid[0] != '\0') {
        rc = g_engine->setVideoDecoderConfig(remote_uid, kVideoDecoderConfigEncode);
        if (rc != 0) {
            return rc;
        }
    }

    UserInfo user_info;
    user_info.uid = uid;
    RTCRoomConfig room_config;
    room_config.room_profile_type = kRoomProfileTypeLive;
    room_config.live_mode = kRoomLiveModeCoHost;
    room_config.stream_id = nullptr;
    room_config.is_auto_publish_audio = false;
    room_config.is_auto_publish_video = g_publisher;
    room_config.is_auto_subscribe_audio = false;
    room_config.is_auto_subscribe_video = !g_publisher;
    return g_room->joinRoom(token, user_info, true, room_config);
}

int vrtc_push(int codec, int key, int64_t pts_us, const uint8_t* data, int size, int width,
              int height) {
    if (!g_engine || !data || size <= 0) {
        return -1;
    }
    EncodedVideoFrameBuilder builder;
    builder.codec_type = codec == 2 ? kVideoCodecTypeByteVC1 : kVideoCodecTypeH264;
    builder.picture_type = key ? kVideoPictureTypeI : kVideoPictureTypeP;
    builder.width = width;
    builder.height = height;
    builder.timestamp_us = pts_us;
    builder.timestamp_dts_us = pts_us;
    builder.data = new uint8_t[static_cast<size_t>(size)];
    std::memcpy(builder.data, data, static_cast<size_t>(size));
    builder.size = size;
    builder.memory_deleter = free_frame_data;
    IEncodedVideoFrame* frame = bytertc::buildEncodedVideoFrame(builder);
    if (!frame) {
        delete[] builder.data;
        return -2;
    }
    int rc = g_engine->pushExternalEncodedVideoFrame(0, frame);
    frame->release();
    return rc;
}

// External raw video source: one I420 frame from RustDesk's capturer. The
// SDK encodes it, so no RustDesk encoder is involved on this path.
int vrtc_push_raw(int width, int height, const uint8_t* y, int y_stride, const uint8_t* u,
                  int u_stride, const uint8_t* v, int v_stride, int64_t timestamp_us) {
    if (!g_engine || !y || !u || !v) {
        return -1;
    }
    VideoFrameData frame;
    frame.buffer_type = kVideoBufferTypeRawMemory;
    frame.pixel_format = kVideoPixelFormatI420;
    frame.content_type = kVideoContentTypeNormalFrame;
    frame.number_of_planes = 3;
    frame.plane_data[0] = const_cast<uint8_t*>(y);
    frame.plane_data[1] = const_cast<uint8_t*>(u);
    frame.plane_data[2] = const_cast<uint8_t*>(v);
    frame.plane_stride[0] = y_stride;
    frame.plane_stride[1] = u_stride;
    frame.plane_stride[2] = v_stride;
    frame.width = width;
    frame.height = height;
    frame.rotation = kVideoRotation0;
    frame.timestamp_us = timestamp_us;
    return g_engine->pushExternalVideoFrame(frame);
}

void vrtc_fini(void) {
    if (g_room) {
        g_room->leaveRoom();
        g_room->destroy();
        g_room = nullptr;
    }
    {
        std::lock_guard<std::mutex> lock(g_cb_mutex);
        g_frame_cb = {nullptr, 0};
    }
    if (g_engine) {
        g_engine->registerRemoteEncodedVideoFrameObserver(nullptr);
        if (g_publisher) {
            g_engine->setExternalVideoEncoderEventHandler(nullptr);
        }
        IRTCEngine::destroyRTCEngine();
        g_engine = nullptr;
    }
    g_publisher = false;
}

}  // extern "C"