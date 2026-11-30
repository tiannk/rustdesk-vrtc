//! Android side of the RTC video transport.
//!
//! The RTC SDK is Java-only, so this is a thin JNI shim around
//! `com.vrtc.VrtcBridge`: Rust tells it which room/token to join, and Java calls
//! back into [`Java_com_vrtc_VrtcBridge_nativeOnFrame`] with the publisher's
//! already encoded frames.

use super::deliver_frame;
use hbb_common::{anyhow::anyhow, bail, log, ResultType};
use jni::{
    objects::{JByteArray, JClass, JValue},
    sys::{jboolean, jbyte, jint, JavaVM as RawJavaVM, JNI_VERSION_1_6},
    JavaVM,
};
use std::{
    ffi::c_void,
    sync::OnceLock,
};

static JAVA_VM: OnceLock<JavaVM> = OnceLock::new();

/// Captured when Flutter's embedding loads librustdesk.so.
#[no_mangle]
pub extern "system" fn JNI_OnLoad(vm: *mut RawJavaVM, _reserved: *mut c_void) -> jint {
    if !vm.is_null() {
        // SAFETY: the JVM hands us a live JavaVM* for the lifetime of the process.
        match unsafe { JavaVM::from_raw(vm) } {
            Ok(vm) => {
                let _ = JAVA_VM.set(vm);
            }
            Err(err) => log::error!("RTC: could not keep the JavaVM handle: {err}"),
        }
    }
    JNI_VERSION_1_6
}

/// Subscribes to `room` and asks the SDK for the publisher's encoded stream.
pub fn start(
    app_id: &str,
    token: &str,
    room: &str,
    uid: &str,
    remote_uid: &str,
) -> ResultType<()> {
    let vm = JAVA_VM
        .get()
        .ok_or_else(|| anyhow!("RTC: JavaVM was not captured (JNI_OnLoad missing)"))?;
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

pub fn stop() {
    let Some(vm) = JAVA_VM.get() else {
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