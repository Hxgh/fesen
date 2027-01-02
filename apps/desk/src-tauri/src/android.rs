use fesen_core::platform::android::Engine;
use jni::{
    JNIEnv,
    objects::{JObject, JString},
    sys::{jboolean, jlong, jstring},
};
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicI64, Ordering},
    },
};

fn engines() -> &'static Mutex<HashMap<jlong, Arc<Engine>>> {
    static ENGINES: OnceLock<Mutex<HashMap<jlong, Arc<Engine>>>> = OnceLock::new();
    ENGINES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_handle() -> jlong {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

fn get_engine(handle: jlong) -> Option<Arc<Engine>> {
    if handle == 0 {
        return None;
    }
    engines().lock().unwrap().get(&handle).cloned()
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenTile_nativeCanResume(
    mut env: JNIEnv<'_>,
    _object: JObject<'_>,
    path: JString<'_>,
) -> jboolean {
    let Ok(path) = env.get_string(&path) else {
        return 0;
    };
    let path: String = path.into();
    Engine::can_resume(path.as_ref()).into()
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeStart(
    env: JNIEnv<'_>,
    object: JObject<'_>,
    path: JString<'_>,
) -> jlong {
    let Some(engine) = Engine::start(env, object, path) else {
        return 0;
    };
    let handle = next_handle();
    engines().lock().unwrap().insert(handle, engine);
    handle
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeRequest(
    mut env: JNIEnv<'_>,
    _object: JObject<'_>,
    engine: jlong,
    body: JString<'_>,
) -> jstring {
    let Some(engine) = get_engine(engine) else {
        return env
            .new_string(r#"{"error":"not_connected"}"#)
            .map_or(std::ptr::null_mut(), |s| s.into_raw());
    };
    let Ok(data) = env.get_string(&body) else {
        return std::ptr::null_mut();
    };
    let body: String = data.into();
    let reply = engine.request(&body);
    env.new_string(reply)
        .map_or(std::ptr::null_mut(), |s| s.into_raw())
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeHalt(
    _env: JNIEnv<'_>,
    _object: JObject<'_>,
    engine: jlong,
) {
    if let Some(engine) = get_engine(engine) {
        engine.halt();
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeRunning(
    _env: JNIEnv<'_>,
    _object: JObject<'_>,
    engine: jlong,
) -> jboolean {
    get_engine(engine)
        .is_some_and(|engine| engine.running())
        .into()
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeNetworkChanged(
    _env: JNIEnv<'_>,
    _object: JObject<'_>,
    engine: jlong,
) {
    if let Some(engine) = get_engine(engine) {
        engine.network_changed();
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeSetDelegated(
    _env: JNIEnv<'_>,
    _object: JObject<'_>,
    engine: jlong,
    delegated: jboolean,
) {
    if let Some(engine) = get_engine(engine) {
        engine.set_delegated(delegated != 0);
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeRefreshEcoLease(
    _env: JNIEnv<'_>,
    _object: JObject<'_>,
    engine: jlong,
) {
    if let Some(engine) = get_engine(engine) {
        engine.refresh_eco_lease();
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_fesen_bridge_FesenVpn_nativeDrop(
    _env: JNIEnv<'_>,
    _object: JObject<'_>,
    engine: jlong,
) {
    if engine == 0 {
        return;
    }
    let removed = engines().lock().unwrap().remove(&engine);
    if let Some(engine) = removed {
        engine.halt();
        drop(engine);
    }
}
