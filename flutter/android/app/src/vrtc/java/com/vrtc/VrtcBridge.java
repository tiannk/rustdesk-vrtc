package com.vrtc;

import android.content.Context;

import com.ss.bytertc.engine.RTCEngine;
import com.ss.bytertc.engine.RTCRoom;
import com.ss.bytertc.engine.RTCRoomConfig;
import com.ss.bytertc.engine.UserInfo;
import com.ss.bytertc.engine.data.EngineConfig;
import com.ss.bytertc.engine.data.StreamInfo;
import com.ss.bytertc.engine.data.VideoCodecType;
import com.ss.bytertc.engine.data.VideoPictureType;
import com.ss.bytertc.engine.mediaio.IRemoteEncodedVideoFrameObserver;
import com.ss.bytertc.engine.mediaio.RTCEncodedVideoFrame;
import com.ss.bytertc.engine.type.ChannelProfile;
import com.ss.bytertc.engine.type.LiveMode;
import com.ss.bytertc.engine.video.VideoDecoderConfig;

/**
 * Viewer-side bridge between RustDesk's Rust core and the Volcengine RTC SDK.
 *
 * Rust calls {@link #start} once per session and receives every encoded frame
 * through {@link #nativeOnFrame}; the frames are re-encoded nowhere and are
 * handed straight back to RustDesk's normal video decode path.
 */
public final class VrtcBridge {
    private static RTCEngine engine;
    private static RTCRoom room;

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

    public static synchronized void stop() {
        if (room != null) {
            room.leaveRoom();
            room.destroy();
            room = null;
        }
        if (engine != null) {
            engine.registerRemoteEncodedVideoFrameObserver(null);
            RTCEngine.destroyRTCEngine();
            engine = null;
        }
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