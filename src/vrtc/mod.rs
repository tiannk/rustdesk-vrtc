//! Volcengine RTC transport for RustDesk encoded video frames.
//!
//! The transport is pre-configured on. Set `RUSTDESK_VRTC=0` to fall back to
//! RustDesk's existing TCP video path.
//!
//! Design notes:
//! - Only the *video transport* is replaced. Pairing, the ID server, NAT
//!   traversal, input control and UI stay untouched.
//! - The host keeps encoding frames with RustDesk's own encoder, then pushes the
//!   already-encoded H.264/H.265 access units into the RTC SDK instead of writing
//!   them to the peer's TCP stream.
//! - The client subscribes to the room, gets encoded frames back out of the RTC
//!   SDK and re-injects them as a normal protobuf `VideoFrame` message, so the
//!   existing receive path (`handle_msg_from_peer`) runs exactly as before.
//! - Room name is derived from the remote device ID only: `rd-<id>`. The host
//!   publishes to `rd-<own id>`, the viewer subscribes to `rd-<peer id>`.
//! - No AppKey/secret lives in the client: both roles fetch a short-lived,
//!   video-only token from a local/remote token issuer over HTTP.

use hbb_common::{
    anyhow::anyhow,
    bail,
    config::Config,
    log,
    protobuf::Message as _,
    tokio::sync::mpsc::UnboundedSender,
    ResultType,
};
use serde::Deserialize;
use std::{
    ffi::{c_char, c_int, CString},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

#[cfg(target_os = "android")]
pub mod android;

#[cfg(any(target_os = "linux", target_os = "windows"))]
extern "C" {
    fn vrtc_init(
        app_id: *const c_char,
        token: *const c_char,
        room_id: *const c_char,
        uid: *const c_char,
        remote_uid: *const c_char,
        publisher: c_int,
        width: c_int,
        height: c_int,
        fps: c_int,
        bitrate_kbps: c_int,
        frame_cb: Option<unsafe extern "C" fn(c_int, *const u8, c_int, c_int, c_int, c_int, c_int)>,
        display: c_int,
    ) -> c_int;
    fn vrtc_push_raw(
        width: c_int,
        height: c_int,
        y: *const u8,
        y_stride: c_int,
        u: *const u8,
        u_stride: c_int,
        v: *const u8,
        v_stride: c_int,
        timestamp_us: i64,
    ) -> c_int;
    fn vrtc_fini();
}

#[derive(Deserialize)]
struct TokenResponse {
    app_id: String,
    room_id: String,
    uid: String,
    #[serde(default)]
    token: String,
}

struct Session {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    _app_id: Arc<CString>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    _token: Arc<CString>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    _room_id: Arc<CString>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    _uid: Arc<CString>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    _remote_uid: Arc<CString>,
    /// app_id, token, room, uid — kept as strings for the JNI publisher.
    #[cfg(target_os = "android")]
    _ids: (String, String, String, String),
    publisher: bool,
}

struct State {
    session: Option<Session>,
    frames: Option<UnboundedSender<RtcFrame>>,
    /// Capture size reported by the host's screen capturer.
    size: (i32, i32),
}

/// One encoded frame coming back from the RTC subscription.
#[derive(Clone)]
pub struct RtcFrame {
    pub display: i32,
    pub data: Vec<u8>,
    pub width: i32,
    pub height: i32,
    pub key: bool,
    /// 1 = H.264, 2 = H.265/HEVC.
    pub codec: i32,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> &'static Mutex<State> {
    STATE.get_or_init(|| {
        Mutex::new(State {
            session: None,
            frames: None,
            size: (0, 0),
        })
    })
}

/// Video transport replacement is enabled only when explicitly requested.
pub fn enabled() -> bool {
    // Pre-configured: RTC video is the default transport. `RUSTDESK_VRTC=0`
    // restores the legacy TCP video path.
    std::env::var("RUSTDESK_VRTC").as_deref() != Ok("0")
}

fn issuer_url() -> String {
    std::env::var("RUSTDESK_VRTC_TOKEN_URL")
        .unwrap_or_else(|_| "http://47.87.64.220:8710/rtc-token".to_owned())
}

/// Room/UID strings must stay within the RTC SDK's character set
/// (`[A-Za-z0-9_-]`, at most 64 bytes) and are validated server side by the
/// token issuer, so anything else is dropped instead of escaped.
pub fn sanitize_id(value: &str) -> String {
    let filtered: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    if filtered.is_empty() {
        "unknown".to_owned()
    } else {
        filtered
    }
}

fn room_for(peer_id: &str) -> String {
    format!("rd-{}", sanitize_id(peer_id))
}

fn urlencode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => out.push(byte as char),
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

fn token_url(role: &str, room: &str, uid: &str) -> String {
    format!(
        "{}?room={}&role={}&uid={}",
        issuer_url(),
        urlencode(room),
        urlencode(role),
        urlencode(uid)
    )
}

fn parse_token(body: &str) -> ResultType<TokenResponse> {
    let parsed: TokenResponse = serde_json::from_str(body)?;
    if parsed.token.is_empty() || parsed.app_id.is_empty() || parsed.room_id.is_empty() {
        bail!("RTC token issuer returned an incomplete response");
    }
    Ok(parsed)
}

fn fetch_token_blocking(role: &str, room: &str, uid: &str) -> ResultType<TokenResponse> {
    let url = token_url(role, room, uid);
    // Reuse RustDesk's own HTTP client so proxy/TLS settings apply unchanged.
    let client = crate::hbbs_http::create_http_client_with_url(&url);
    let body = client
        .get(url.as_str())
        .timeout(Duration::from_secs(5))
        .send()?
        .error_for_status()?
        .text()?;
    parse_token(&body)
}

fn store_session(
    token: TokenResponse,
    publisher: bool,
    remote_uid: &str,
    size: (i32, i32),
    frames: Option<UnboundedSender<RtcFrame>>,
) -> ResultType<()> {
    let session = Session {
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        _app_id: Arc::new(CString::new(token.app_id)?),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        _token: Arc::new(CString::new(token.token)?),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        _room_id: Arc::new(CString::new(token.room_id)?),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        _uid: Arc::new(CString::new(token.uid)?),
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        _remote_uid: Arc::new(CString::new(remote_uid)?),
        #[cfg(target_os = "android")]
        _ids: (token.app_id, token.token, token.room_id, token.uid),
        publisher,
    };
    let mut lock = state().lock().unwrap();
    lock.session = Some(session);
    lock.frames = frames;
    lock.size = size;
    Ok(())
}

/// Host side: publish the already encoded screen stream for `Config::get_id()`.
pub fn init_publisher(width: i32, height: i32) -> ResultType<()> {
    let id = Config::get_id();
    let room = room_for(&id);
    let uid = format!("host-{}", sanitize_id(&id));
    let width = width.min(3840).max(1);
    let height = height.min(2160).max(1);
    {
        let lock = state().lock().unwrap();
        if lock.session.as_ref().map(|s| s.publisher).unwrap_or(false) && lock.size == (width, height) {
            // Already publishing at this resolution.
            return Ok(());
        }
    }
    if is_publisher() {
        stop();
    }
    let token = fetch_token_blocking("publisher", &room, &uid)?;
    store_session(token, true, "", (width, height), None)?;
    start_engine(true, width, height)
}

/// Viewer side: subscribe to the room of the remote device and hand frames back.
#[cfg(not(target_os = "android"))]
pub fn init_subscriber(peer_id: &str, sink: UnboundedSender<RtcFrame>) -> ResultType<()> {
    let room = room_for(peer_id);
    let uid = format!("client-{}", sanitize_id(peer_id));
    stop();
    let token = fetch_token_blocking("subscriber", &room, &uid)?;
    store_session(token, false, &format!("host-{}", sanitize_id(peer_id)), (0, 0), Some(sink))?;
    start_engine(false, 0, 0)
}

/// Viewer side on Android: the RTC SDK is Java-only, so the session is started
/// through the JNI bridge in [`android`].
#[cfg(target_os = "android")]
pub fn init_subscriber(peer_id: &str, sink: UnboundedSender<RtcFrame>) -> ResultType<()> {
    let room = room_for(peer_id);
    let uid = format!("client-{}", sanitize_id(peer_id));
    let remote_uid = format!("host-{}", sanitize_id(peer_id));
    stop();
    let token = fetch_token_blocking("subscriber", &room, &uid)?;
    {
        let mut lock = state().lock().unwrap();
        lock.session = Some(Session {
            publisher: false,
            _ids: Default::default(),
        });
        lock.frames = Some(sink);
        lock.size = (0, 0);
    }
    android::start(
        &token.app_id,
        &token.token,
        &token.room_id,
        &token.uid,
        &remote_uid,
    )
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn start_engine(publisher: bool, width: i32, height: i32) -> ResultType<()> {
    // Clone the C strings out and drop the lock before calling into the SDK:
    // the engine may invoke observers (which take the same lock) while joining.
    let (app_id, token, room_id, uid, remote_uid) = {
        let lock = state().lock().unwrap();
        let session = lock
            .session
            .as_ref()
            .ok_or_else(|| anyhow!("RTC session not initialized"))?;
        (
            session._app_id.clone(),
            session._token.clone(),
            session._room_id.clone(),
            session._uid.clone(),
            session._remote_uid.clone(),
        )
    };
    let rc = unsafe {
        vrtc_init(
            app_id.as_ptr(),
            token.as_ptr(),
            room_id.as_ptr(),
            uid.as_ptr(),
            remote_uid.as_ptr(),
            if publisher { 1 } else { 0 },
            width,
            height,
            60,
            30_000,
            Some(on_encoded_frame),
            0,
        )
    };
    if rc != 0 {
        bail!("Volcengine RTC engine init failed: {rc}");
    }
    log::info!("Volcengine RTC engine joined room (publisher={publisher}, {width}x{height})");
    Ok(())
}

/// Android host role: the engine lives in the Java bridge, so the session is
/// started through [`android::start_publisher`] instead of the native shim.
/// Subscribers on Android go through `init_subscriber` and never reach here.
#[cfg(target_os = "android")]
fn start_engine(publisher: bool, width: i32, height: i32) -> ResultType<()> {
    if !publisher {
        return Ok(());
    }
    let (app_id, token, room_id, uid) = {
        let lock = state().lock().unwrap();
        let session = lock
            .session
            .as_ref()
            .ok_or_else(|| anyhow!("RTC session not initialized"))?;
        session._ids.clone()
    };
    android::start_publisher(&app_id, &token, &room_id, &uid, width, height)
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "android")))]
fn start_engine(_publisher: bool, _width: i32, _height: i32) -> ResultType<()> {
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
extern "C" fn on_encoded_frame(
    display: c_int,
    data: *const u8,
    size: c_int,
    width: c_int,
    height: c_int,
    key: c_int,
    codec: c_int,
) {
    if data.is_null() || size <= 0 {
        return;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data, size as usize) }.to_vec();
    deliver_frame(display, bytes, width, height, key != 0, codec);
}

/// Hands one encoded frame to whoever is consuming the RTC subscription.
fn deliver_frame(display: i32, data: Vec<u8>, width: i32, height: i32, key: bool, codec: i32) {
    let frame = RtcFrame {
        display,
        data,
        width,
        height,
        key,
        codec: if codec == 2 { 2 } else { 1 },
    };
    let sink = state().lock().unwrap().frames.clone();
    if let Some(sink) = sink {
        if sink.send(frame).is_err() {
            log::trace!("RTC frame receiver closed");
        }
    }
}

pub fn stop() {
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    {
        unsafe {
            vrtc_fini();
        }
    }
    #[cfg(target_os = "android")]
    android::stop();
    let mut lock = state().lock().unwrap();
    lock.session = None;
    lock.frames = None;
    lock.size = (0, 0);
}

pub fn is_publisher() -> bool {
    state()
        .lock()
        .unwrap()
        .session
        .as_ref()
        .map(|s| s.publisher)
        .unwrap_or(false)
}

/// Host side: hand one captured I420 frame to the SDK, which encodes it.
///
/// RustDesk's software encoders emit VP9/AV1 when the machine has no hardware
/// H.264/H.265 encoder, and the SDK's external encoded-frame API only accepts
/// H.264/ByteVC1, so the raw frame path is the one that works everywhere.
pub fn publish_raw_frame(fmt: &scrap::EncodeYuvFormat, yuv: &[u8], pts_us: i64) -> ResultType<()> {
    #[cfg(any(target_os = "android", target_os = "linux", target_os = "windows"))]
    {
        if fmt.pixfmt != scrap::Pixfmt::I420 || fmt.stride.len() < 3 {
            return Ok(());
        }
        let chroma_h = (fmt.h + 1) / 2;
        if yuv.len() <= fmt.v + fmt.stride[1] * chroma_h {
            return Ok(());
        }
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let rc = unsafe {
            vrtc_push_raw(
                fmt.w as c_int,
                fmt.h as c_int,
                yuv.as_ptr(),
                fmt.stride[0] as c_int,
                yuv[fmt.u..].as_ptr(),
                fmt.stride[1] as c_int,
                yuv[fmt.v..].as_ptr(),
                fmt.stride[2] as c_int,
                pts_us,
            )
        };
        #[cfg(target_os = "android")]
        let rc = match android::push_raw(
            &yuv[..fmt.u],
            fmt.stride[0] as i32,
            &yuv[fmt.u..fmt.v],
            fmt.stride[1] as i32,
            &yuv[fmt.v..],
            fmt.stride[2] as i32,
            fmt.w as i32,
            fmt.h as i32,
            pts_us,
        ) {
            Ok(()) => 0,
            Err(err) => {
                log::error!("Volcengine RTC raw push failed: {err}");
                -1
            }
        };
        if rc != 0 {
            bail!("Volcengine RTC raw push failed: {rc}");
        }
    }
    #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows")))]
    let _ = (fmt, yuv, pts_us);
    Ok(())
}

/// Viewer side: wrap an encoded RTC frame back into the protobuf message the
/// normal receive path already understands.
pub fn frame_to_message(frame: &RtcFrame) -> Option<Vec<u8>> {
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, Message, VideoFrame};

    let mut vf = VideoFrame::new();
    vf.display = frame.display;
    let frames = EncodedVideoFrames {
        frames: vec![EncodedVideoFrame {
            data: frame.data.clone().into(),
            key: frame.key,
            pts: 0,
            ..Default::default()
        }],
        ..Default::default()
    };
    if frame.codec == 2 {
        vf.set_h265s(frames);
    } else {
        vf.set_h264s(frames);
    }
    let mut msg = Message::new();
    msg.set_video_frame(vf);
    msg.write_to_bytes().ok()
}





