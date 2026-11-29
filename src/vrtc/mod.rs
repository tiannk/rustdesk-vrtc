//! Volcengine RTC video-transport bridge.
//!
//! This module is intentionally small. It does not participate in RustDesk
//! pairing/authentication/control. Its only responsibility is to exchange
//! already-encoded video frames with a Volcengine RTC room so that the
//! existing RustDesk VideoFrame decoder/renderer and UI remain unchanged.
#![cfg(not(target_os = "android"))]

use std::sync::{Arc, OnceLock, RwLock};
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub struct RtcSession {
    pub app_id: String,
    pub room_id: String,
    pub uid: String,
    pub token: String,
}

#[derive(Default)]
struct Registry {
    sessions: RwLock<HashMap<String, RtcSession>>,
}

static REGISTRY: OnceLock<Registry> = OnceLock::new();

fn registry() -> &'static Registry {
    REGISTRY.get_or_init(Default::default)
}

pub fn put_session(key: String, session: RtcSession) {
    registry().sessions.write().unwrap().insert(key, session);
}

pub fn take_session(key: &str) -> Option<RtcSession> {
    registry().sessions.write().unwrap().remove(key)
}

/// Returns true only when the RTC bridge is configured for this runtime.
pub fn enabled() -> bool {
    std::env::var_os("VRC_RTC_TOKEN_URL").is_some()
        || !registry().sessions.read().unwrap().is_empty()
}

/// Stub for the platform-specific encoded-frame publisher.
/// Control/pairing code never calls into this path.
pub fn publish_encoded(_key: &str, _frame: &[u8], _key_frame: bool, _w: u32, _h: u32) -> bool {
    false
}

/// Stub for the platform-specific encoded-frame sink.
pub fn drain_encoded(_key: &str) -> Vec<Vec<u8>> {
    Vec::new()
}
