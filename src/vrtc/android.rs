//! Android side of the RTC video transport.
//!
//! The RTC SDK is Java-only, so this is a thin JNI shim around
//! `com.vrtc.VrtcBridge`: Rust tells it which room/token to join, encoded frames
//! come back through [`Java_com_vrtc_VrtcBridge_nativeOnFrame`] (viewer role)
//! and raw I420 frames go out through [`push_raw`] (publisher role).

use super::deliver_frame;
use hbb_common::{bail, log, ResultType};
use jni::{
    objects::{JByteArray, JClass, JValue},
    sys::{jboolean, jbyte, jint},
    JavaVM,
};

/// The JVM handle captured by RustDesk's own `JNI_OnLoad`
/// (`libs/scrap/src/android/ffi.rs`), read back through `ndk-context`.
fn java_vm() -> ResultType<JavaVM> {
    let ptr = ndk_context::android_context().vm();
    if ptr.is_null() {
        bail!("RTC: Android JavaVM is not available");
    }
    // SAFETY: ndk-context stores the JavaVM* handed over at library load and the
    // JVM outlives this library.
    Ok(unsafe { JavaVM::from_raw(ptr.cast())? })
}

/// Subscribes to `room` and asks the SDK for the publisher's encoded stream.
pub fn start(
    app_id: &str,
    token: &str,
    room: &str,
    uid: &str,
    remote_uid: &str,
) -> ResultType<()> {
    let vm = java_vm()?;
    let mut env = vm.attach_current_thread()?;
    let class = env.find_class("com/vrtc/VrtcBridge")?;
    let app_id = env.new_string(app_id)?;
    let token = env.new_string(token)?;
    let room = env.new_string(room)?;
    let uid = env.new_string(uid)?;
    let remote_uid = env.new_string(remote_uid)?;
    let rc = env
        .call_static_method(
            class,
            "start",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;\
             Ljava/lang/String;)I",
            &[
                JValue::Object(&app_id),
                JValue::Object(&token),
                JValue::Object(&room),
                JValue::Object(&uid),
                JValue::Object(&remote_uid),
            ],
        )?
        .i()?;
    if rc != 0 {
        bail!("RTC: Volcengine RTC join failed with {rc}");
    }
    log::info!("RTC: joined room as subscriber");
    Ok(())
}

/// Host role: joins `room` publishing an external raw video source, mirroring
/// `vrtc_init(..., publisher = 1, ...)` on the desktop bridge.
pub fn start_publisher(
    app_id: &str,
    token: &str,
    room: &str,
    uid: &str,
    width: i32,
    height: i32,
) -> ResultType<()> {
    let vm = java_vm()?;
    let mut env = vm.attach_current_thread()?;
    let class = env.find_class("com/vrtc/VrtcBridge")?;
    let app_id = env.new_string(app_id)?;
    let token = env.new_string(token)?;
    let room = env.new_string(room)?;
    let uid = env.new_string(uid)?;
    let rc = env
        .call_static_method(
            class,
            "startPublisher",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;II)I",
            &[
                JValue::Object(&app_id),
                JValue::Object(&token),
                JValue::Object(&room),
                JValue::Object(&uid),
                JValue::Int(width),
                JValue::Int(height),
            ],
        )?
        .i()?;
    if rc != 0 {
        bail!("RTC: Volcengine RTC publisher join failed with {rc}");
    }
    log::info!("RTC: joined room as publisher ({width}x{height})");
    Ok(())
}

/// One captured I420 frame, zero-copy. The SDK reads the three direct buffers
/// before `pushRaw` returns (same contract as the desktop `vrtc_push_raw`), so
/// they may point straight into RustDesk's yuv scratch buffer.
pub fn push_raw(
    y: &[u8],
    y_stride: i32,
    u: &[u8],
    u_stride: i32,
    v: &[u8],
    v_stride: i32,
    width: i32,
    height: i32,
    timestamp_us: i64,
) -> ResultType<()> {
    let vm = java_vm()?;
    let mut env = vm.attach_current_thread()?;
    // This runs at frame rate from a Rust-owned thread, so keep the locals in a
    // dedicated frame that is released right after the call.
    let rc = env.with_local_frame(16, |env| {
        push_raw_inner(
            env,
            y,
            y_stride,
            u,
            u_stride,
            v,
            v_stride,
            width,
            height,
            timestamp_us,
        )
    })?;
    if rc != 0 {
        bail!("Volcengine RTC raw push failed: {rc}");
    }
    Ok(())
}

fn push_raw_inner(
    env: &mut jni::JNIEnv,
    y: &[u8],
    y_stride: i32,
    u: &[u8],
    u_stride: i32,
    v: &[u8],
    v_stride: i32,
    width: i32,
    height: i32,
    timestamp_us: i64,
) -> ResultType<i32> {
    let class = env.find_class("com/vrtc/VrtcBridge")?;
    // SAFETY: the caller keeps the yuv slices alive for the whole call and the
    // SDK consumes them synchronously.
    let yb = unsafe { env.new_direct_byte_buffer(y.as_ptr() as *mut u8, y.len()) }?;
    let ub = unsafe { env.new_direct_byte_buffer(u.as_ptr() as *mut u8, u.len()) }?;
    let vb = unsafe { env.new_direct_byte_buffer(v.as_ptr() as *mut u8, v.len()) }?;
    let rc = env
        .call_static_method(
            class,
            "pushRaw",
            "(Ljava/nio/ByteBuffer;ILjava/nio/ByteBuffer;ILjava/nio/ByteBuffer;IIIJ)I",
            &[
                JValue::Object(&yb),
                JValue::Int(y_stride),
                JValue::Object(&ub),
                JValue::Int(u_stride),
                JValue::Object(&vb),
                JValue::Int(v_stride),
                JValue::Int(width),
                JValue::Int(height),
                JValue::Long(timestamp_us),
            ],
        )?
        .i()?;
    Ok(rc)
}

pub fn stop() {
    let Ok(vm) = java_vm() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let Ok(class) = env.find_class("com/vrtc/VrtcBridge") else {
        return;
    };
    let _ = env.call_static_method(class, "stop", "()V", &[]);
}

/// Called from Java for every encoded frame the SDK delivers.
#[no_mangle]
pub extern "system" fn Java_com_vrtc_VrtcBridge_nativeOnFrame(
    mut env: jni::JNIEnv,
    _class: JClass,
    data: JByteArray,
    width: jint,
    height: jint,
    key: jboolean,
    codec: jint,
) {
    let len = env.get_array_length(&data).unwrap_or(0) as usize;
    if len == 0 {
        return;
    }
    let mut buf = vec![0 as jbyte; len];
    if env.get_byte_array_region(&data, 0, &mut buf).is_err() {
        return;
    }
    // SAFETY: `jbyte` is `i8` and a RustDesk video access unit is never negative
    // when reinterpreted as bytes.
    let bytes: Vec<u8> = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len) }
        .to_vec();
    deliver_frame(
        0,
        bytes,
        width,
        height,
        key != 0,
        if codec == 2 { 2 } else { 1 },
    );
}
