package com.vrtc;

import android.content.Context;

import com.ss.bytertc.engine.RTCEngine;
import com.ss.bytertc.engine.RTCRoom;
import com.ss.bytertc.engine.RTCRoomConfig;
import com.ss.bytertc.engine.UserInfo;
import com.ss.bytertc.engine.VideoEncoderConfig;
import com.ss.bytertc.engine.data.EngineConfig;
import com.ss.bytertc.engine.data.StreamInfo;
import com.ss.bytertc.engine.data.VideoBufferType;
import com.ss.bytertc.engine.data.VideoCodecType;
import com.ss.bytertc.engine.data.VideoContentType;
import com.ss.bytertc.engine.data.VideoFrameData;
import com.ss.bytertc.engine.data.VideoPixelFormat;
import com.ss.bytertc.engine.data.VideoPictureType;
import com.ss.bytertc.engine.data.VideoRotation;
import com.ss.bytertc.engine.data.VideoSourceType;
import com.ss.bytertc.engine.mediaio.IRemoteEncodedVideoFrameObserver;
import com.ss.bytertc.engine.mediaio.RTCEncodedVideoFrame;
import com.ss.bytertc.engine.type.ChannelProfile;
import com.ss.bytertc.engine.type.LiveMode;
import com.ss.bytertc.engine.video.VideoDecoderConfig;

import org.json.JSONObject;

import java.nio.ByteBuffer;

/**
 * Bridge between RustDesk's Rust core and the Volcengine RTC SDK on Android.
 *
 * Viewer role: Rust calls {@link #start} once per session and receives every
 * encoded frame through {@link #nativeOnFrame}; the frames are re-encoded
 * nowhere and are handed straight back to RustDesk's normal video decode path.
 *
 * Host role: Rust calls {@link #startPublisher} and then {@link #pushRaw} for
 * every captured I420 frame; the SDK encodes them to H.264 itself, which is the
 * same raw-source path the desktop bridge (src/vrtc/bridge.cc) uses.
 */
public final class VrtcBridge {
    private static RTCEngine engine;
    private static RTCRoom room;
    private static boolean publisher;

    private VrtcBridge() {
    }

    /**
     * Joins {@code roomId} as a subscriber and asks the SDK to hand us the
     * publisher's stream without decoding it.
     *
     * @return 0 on success, a negative value when the SDK was not usable, or
     *         the SDK's own error code.
     */
    public static synchronized int start(String appId, String token, String roomId, String uid,
                                         String remoteUid) {
        stop();
        Context context = applicationContext();
        if (context == null) {
            return -10;
        }
        EngineConfig config = new EngineConfig();
        config.context = context;
        config.appID = appId;
        engine = RTCEngine.createRTCEngine(config, null);
        if (engine == null) {
            return -1;
        }
        int rc = engine.registerRemoteEncodedVideoFrameObserver(
                new IRemoteEncodedVideoFrameObserver() {
                    @Override
                    public void onRemoteEncodedVideoFrame(String streamId, StreamInfo info,
                                                          RTCEncodedVideoFrame frame) {
                        if (frame == null || frame.buffer == null) {
                            return;
                        }
                        byte[] data = new byte[frame.buffer.remaining()];
                        frame.buffer.get(data);
                        int codec =
                                frame.videoCodecType == VideoCodecType.VIDEO_CODEC_TYPE_BYTEVC1
                                        ? 2 : 1;
                        boolean key =
                                frame.videoPictureType == VideoPictureType.VIDEO_PICTURE_TYPE_I;
                        nativeOnFrame(data, frame.width, frame.height, key, codec);
                    }
                });
        if (rc != 0) {
            return rc;
        }
        room = engine.createRTCRoom(roomId);
        if (room == null) {
            return -2;
        }
        // The publisher's frames arrive as they are; the SDK must not decode.
        rc = engine.setVideoDecoderConfig(remoteUid, VideoDecoderConfig.VIDEO_DECODER_CONFIG_ENCODE);
        if (rc != 0) {
            return rc;
        }
        RTCRoomConfig roomConfig = new RTCRoomConfig(ChannelProfile.CHANNEL_PROFILE_COMMUNICATION,
                LiveMode.LIVE_MODE_CO_HOST, null, false, false, false, true);
        return room.joinRoom(token, new UserInfo(uid, ""), true, roomConfig);
    }

    /**
     * Host role: joins {@code roomId} publishing an external raw video source.
     * Mirrors the desktop bridge's publisher setup: the SDK encodes the pushed
     * I420 frames itself (RustDesk's software encoders may emit VP9/AV1, which
     * the SDK's external encoded-frame API does not accept).
     *
     * @return 0 on success, a negative value when the SDK was not usable, or
     *         the SDK's own error code.
     */
    public static synchronized int startPublisher(String appId, String token, String roomId,
                                                  String uid, int width, int height) {
        stop();
        Context context = applicationContext();
        if (context == null) {
            return -10;
        }
        EngineConfig config = new EngineConfig();
        config.context = context;
        config.appID = appId;
        // Same as the desktop bridge: force the HTTP get-access path so networks
        // that block the SDK's UDP/KCP lookup still reach the access nodes.
        try {
            JSONObject parameters = new JSONObject();
            parameters.put("enable_kcp_get_access", false);
            config.parameters = parameters;
        } catch (Throwable ignored) {
        }
        engine = RTCEngine.createRTCEngine(config, null);
        if (engine == null) {
            return -1;
        }
        int rc = engine.setVideoSourceType(VideoSourceType.VIDEO_SOURCE_TYPE_EXTERNAL);
        if (rc != 0) {
            return rc;
        }
        VideoEncoderConfig encoderConfig = new VideoEncoderConfig();
        encoderConfig.width = width;
        encoderConfig.height = height;
        encoderConfig.frameRate = 60;
        encoderConfig.maxBitrate = 30000;
        encoderConfig.minBitrate = 7500;
        encoderConfig.keyFrameIntervalMs = 2000;
        encoderConfig.encodePreference = VideoEncoderConfig.EncoderPreference.MAINTAIN_QUALITY;
        rc = engine.setVideoEncoderConfig(encoderConfig);
        if (rc != 0) {
            return rc;
        }
        room = engine.createRTCRoom(roomId);
        if (room == null) {
            return -2;
        }
        publisher = true;
        RTCRoomConfig roomConfig = new RTCRoomConfig(ChannelProfile.CHANNEL_PROFILE_LIVE,
                LiveMode.LIVE_MODE_CO_HOST, null, false, true, false, false);
        return room.joinRoom(token, new UserInfo(uid, ""), true, roomConfig);
    }

    /**
     * Pushes one I420 frame into the SDK's external raw video source. The SDK
     * consumes the buffers before this call returns, so they may be direct
     * buffers over RustDesk's own yuv scratch memory (zero-copy).
     */
    public static synchronized int pushRaw(ByteBuffer y, int yStride, ByteBuffer u, int uStride,
                                           ByteBuffer v, int vStride, int width, int height,
                                           long timestampUs) {
        if (engine == null) {
            return -3;
        }
        VideoFrameData frame = new VideoFrameData();
        frame.bufferType = VideoBufferType.RAW_MEMORY;
        frame.pixelFormat = VideoPixelFormat.I420;
        frame.contentType = VideoContentType.NORMAL_FRAME;
        frame.timestampUs = timestampUs;
        frame.width = width;
        frame.height = height;
        frame.rotation = VideoRotation.VIDEO_ROTATION_0;
        frame.numberOfPlanes = 3;
        frame.planeData = new ByteBuffer[]{y, u, v};
        frame.planeStride = new int[]{yStride, uStride, vStride};
        return engine.pushExternalVideoFrame(frame);
    }

    public static synchronized void stop() {
        if (room != null) {
            room.leaveRoom();
            room.destroy();
            room = null;
        }
        if (engine != null) {
            if (!publisher) {
                engine.registerRemoteEncodedVideoFrameObserver(null);
            }
            RTCEngine.destroyRTCEngine();
            engine = null;
        }
        publisher = false;
    }

    /** Flutter's embedding loads librustdesk.so, so no loadLibrary here. */
    private static Context applicationContext() {
        try {
            Class<?> activityThread = Class.forName("android.app.ActivityThread");
            Object app = activityThread.getMethod("currentApplication").invoke(null);
            return (Context) app;
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static native void nativeOnFrame(byte[] data, int width, int height, boolean key,
                                             int codec);
}
