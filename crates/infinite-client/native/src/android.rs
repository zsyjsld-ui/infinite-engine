use crate::ffi::*;
use jni::{
    JNIEnv,
    objects::{JByteArray, JClass},
    sys::{jbyteArray, jint, jlong},
};
use std::ptr::null_mut;

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_open(
    env: JNIEnv,
    _: JClass,
    config: JByteArray,
) -> jlong {
    let Ok(data) = env.convert_byte_array(config) else {
        return 0;
    };
    if data.len() > 32768 {
        return 0;
    }
    open(&data) as jlong
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_consent(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    receive: jint,
    share: jint,
) {
    ie_assets_consent(id as u64, receive as u32, share as u32);
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_sample(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    flags: jint,
    rtt: jint,
    jitter: jint,
    frame: jint,
    queue: jint,
) {
    ie_assets_sample(
        id as u64,
        flags as u32,
        rtt as u32,
        jitter as u32,
        frame as u32,
        queue as u32,
    );
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_mapLoaded(
    _: JNIEnv,
    _: JClass,
    id: jlong,
    ms: jint,
) {
    ie_assets_map_loaded(id as u64, ms.max(0) as u32);
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_close(
    _: JNIEnv,
    _: JClass,
    id: jlong,
) {
    ie_assets_close(id as u64);
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_size(
    env: JNIEnv,
    _: JClass,
    id: jlong,
    path: JByteArray,
) -> jint {
    let Some(c) = get(id as u64) else { return -1 };
    let Ok(name) = env.convert_byte_array(path) else {
        return -1;
    };
    let Ok(key) = std::str::from_utf8(&name) else {
        return -1;
    };
    c.size(key).map_or(-1, |n| n as jint)
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_read(
    env: JNIEnv,
    _: JClass,
    id: jlong,
    path: JByteArray,
    offset: jint,
    length: jint,
) -> jbyteArray {
    if offset < 0 || !(0..=8388608).contains(&length) {
        return null_mut();
    }
    let Some(c) = get(id as u64) else {
        return null_mut();
    };
    let Ok(name) = env.convert_byte_array(path) else {
        return null_mut();
    };
    let Ok(key) = std::str::from_utf8(&name) else {
        return null_mut();
    };
    let Ok(data) = c.read_range(key, offset as usize, length as usize) else {
        return null_mut();
    };
    env.byte_array_from_slice(&data)
        .map(|a| a.into_raw())
        .unwrap_or(null_mut())
}
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_status(
    env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jbyteArray {
    let Some(c) = get(id as u64) else {
        return null_mut();
    };
    let Ok(data) = serde_json::to_vec(&c.status()) else {
        return null_mut();
    };
    env.byte_array_from_slice(&data)
        .map(|a| a.into_raw())
        .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_infinite_assets_NativeAssets_incidents(
    env: JNIEnv,
    _: JClass,
    id: jlong,
) -> jbyteArray {
    let Some(c) = get(id as u64) else { return null_mut() };
    env.byte_array_from_slice(c.incident_bundle().as_bytes())
        .map(|a| a.into_raw())
        .unwrap_or(null_mut())
}
