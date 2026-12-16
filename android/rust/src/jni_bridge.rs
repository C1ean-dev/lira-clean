use super::{MobileCore, TestNetwork};
use jni::{
    Env, native_method,
    objects::{Global, JByteArray, JObject, JShortArray, JString},
};
use serde_json::json;
use std::{
    path::Path,
    sync::{Mutex, OnceLock},
};

static CORE: Mutex<Option<MobileCore>> = Mutex::new(None);
// Holds the application context for the process lifetime, never an Activity.
static CONTEXT: OnceLock<Global<JObject<'static>>> = OnceLock::new();

#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern #[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn compat_picture() -> [byte],
};
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn push_video_frame(frame: [byte], keyframe: int, width: int, height: int, source: int),
};

fn compat_picture<'local>(
    env: &mut Env<'local>,
    _class: jni::objects::JClass<'local>,
) -> jni::errors::Result<JByteArray<'local>> {
    let frame = CORE
        .lock()
        .ok()
        .and_then(|core| core.as_ref().and_then(|core| core.take_compat_frame()));
    match frame {
        Some(bytes) => env.byte_array_from_slice(&bytes),
        None => Ok(JByteArray::null()),
    }
}

fn push_video_frame(
    env: &mut Env<'_>,
    _class: jni::objects::JClass<'_>,
    frame: JByteArray<'_>,
    keyframe: i32,
    width: i32,
    height: i32,
    source: i32,
) -> jni::errors::Result<()> {
    let Ok(len) = frame.len(env) else {
        return Ok(());
    };
    if len <= 0 || len > 8 * 1024 * 1024 {
        return Ok(());
    }
    let mut signed = vec![0_i8; len as usize];
    if frame.get_region(env, 0, &mut signed).is_err() {
        return Ok(());
    }
    let bytes: Vec<u8> = signed.into_iter().map(|byte| byte as u8).collect();
    if let Ok(core) = CORE.lock()
        && let Some(core) = core.as_ref()
        && width > 0
        && height > 0
    {
        core.push_video_frame(
            bytes,
            keyframe != 0,
            width.min(65535) as u16,
            height.min(65535) as u16,
            source,
        );
    }
    Ok(())
}

fn capture(samples: [short]),
};
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn playback() -> [short],
};
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn picture(id: JString, detail: int) -> [byte],
};
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn keyframe(id: JString),
};

fn keyframe(
    _env: &mut Env<'_>,
    _class: jni::objects::JClass<'_>,
    id: JString<'_>,
) -> jni::errors::Result<()> {
    if let Ok(core) = CORE.lock()
        && let Some(core) = core.as_ref()
    {
        core.invalidate_screen_frame(&id.to_string());
    }
    Ok(())
}

fn picture<'local>(
    env: &mut Env<'local>,
    _class: jni::objects::JClass<'local>,
    id: JString<'local>,
    detail: i32,
) -> jni::errors::Result<JByteArray<'local>> {
    let frame = CORE.lock().ok().and_then(|core| {
        core.as_ref()?
            .take_screen_frame(&id.to_string(), detail != 0)
    });
    match frame {
        Some(bytes) => env.byte_array_from_slice(&bytes),
        None => Ok(JByteArray::null()),
    }
}

#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn compat_picture() -> [byte],
};
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn push_video_frame(frame: [byte], keyframe: int, width: int, height: int, source: int),
};

fn compat_picture<'local>(
    env: &mut Env<'local>,
    _class: jni::objects::JClass<'local>,
) -> jni::errors::Result<JByteArray<'local>> {
    let frame = CORE
        .lock()
        .ok()
        .and_then(|core| core.as_ref().and_then(|core| core.take_compat_frame()));
    match frame {
        Some(bytes) => env.byte_array_from_slice(&bytes),
        None => Ok(JByteArray::null()),
    }
}

fn push_video_frame(
    env: &mut Env<'_>,
    _class: jni::objects::JClass<'_>,
    frame: JByteArray<'_>,
    keyframe: i32,
    width: i32,
    height: i32,
    source: i32,
) -> jni::errors::Result<()> {
    let Ok(len) = frame.len(env) else {
        return Ok(());
    };
    if len <= 0 || len > 8 * 1024 * 1024 {
        return Ok(());
    }
    let mut signed = vec![0_i8; len as usize];
    if frame.get_region(env, 0, &mut signed).is_err() {
        return Ok(());
    }
    let bytes: Vec<u8> = signed.into_iter().map(|byte| byte as u8).collect();
    if let Ok(core) = CORE.lock()
        && let Some(core) = core.as_ref()
        && width > 0
        && height > 0
    {
        core.push_video_frame(
            bytes,
            keyframe != 0,
            width.min(65535) as u16,
            height.min(65535) as u16,
            source,
        );
    }
    Ok(())
}

fn capture(
    env: &mut Env<'_>,
    _class: jni::objects::JClass<'_>,
    samples: JShortArray<'_>,
) -> jni::errors::Result<()> {
    if samples.len(env)? != 480 {
        return Ok(());
    }
    let mut pcm = [0_i16; 480];
    samples.get_region(env, 0, &mut pcm)?;
    if let Ok(core) = CORE.lock()
        && let Some(core) = core.as_ref()
    {
        core.capture(&pcm);
    }
    Ok(())
}
fn playback<'local>(
    env: &mut Env<'local>,
    _class: jni::objects::JClass<'local>,
) -> jni::errors::Result<JShortArray<'local>> {
    let pcm = CORE
        .lock()
        .ok()
        .and_then(|core| core.as_ref().map(MobileCore::playback))
        .unwrap_or_else(|| vec![0; 480]);
    let array = env.new_short_array(480)?;
    array.set_region(env, 0, &pcm)?;
    Ok(array)
}

// jni 0.22's generated ABI check uses AtomicBool::fetch_update, renamed in
// Rust 1.99. Keep this allowance restricted to the upstream macro expansion.
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn start(context: JObject, path: JString, catalog: JString, h264: int, live_forwarding: int) -> JString,
};
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn request(input: JString) -> JString,
};
#[allow(deprecated)]
const _: jni::NativeMethod = native_method! {
    java_type = "dev.lira.clean.NativeCore",
    static extern fn stop(),
};

fn stop(_env: &mut Env<'_>, _class: jni::objects::JClass<'_>) -> jni::errors::Result<()> {
    if let Ok(mut core) = CORE.lock() {
        drop(core.take());
    }
    Ok(())
}

fn start<'local>(
    env: &mut Env<'local>,
    _class: jni::objects::JClass<'local>,
    context: JObject<'local>,
    path: JString<'local>,
    catalog: JString<'local>,
    h264: i32,
    live_forwarding: i32,
) -> jni::errors::Result<JString<'local>> {
    let context = env.new_global_ref(context)?;
    let vm = env.get_java_vm()?;
    CONTEXT.get_or_init(|| {
        // SAFETY: initialized once, before libp2p DNS starts; the global reference
        // is retained for the process lifetime, along with Android's Java VM.
        unsafe {
            ndk_context::initialize_android_context(vm.get_raw().cast(), context.as_raw().cast());
        }
        context
    });
    let path = path.to_string();
    let catalog = catalog.to_string();
    let forwarding = live_forwarding != 0;
    let result = match CORE.lock() {
        Ok(mut core) => {
            if let Some(existing) = core.as_ref() {
                existing.set_live_forwarding(forwarding);
                json!({"ok":true})
            } else {
                match MobileCore::start(
                    Path::new(&path),
                    TestNetwork {
                        loopback: !catalog.is_empty(),
                        catalog: (!catalog.is_empty()).then_some(catalog),
                    },
                ) {
                    Ok(mut value) => {
                        value.h264 = h264 & 1 != 0;
                        value.svc = h264 & 2 != 0;
                        value.set_live_forwarding(forwarding);
                        *core = Some(value);
                        json!({"ok":true})
                    }
                    Err(error) => json!({
                        "ok":false,
                        "error":"Não foi possível abrir a rede e o perfil. Tente novamente quando houver conexão.",
                        "diagnostic":error,
                    }),
                }
            }
        }
        Err(_) => json!({"ok":false,"error":"Rede indisponível."}),
    };
    JString::from_str(env, result.to_string())
}

fn request<'local>(
    env: &mut Env<'local>,
    _class: jni::objects::JClass<'local>,
    input: JString<'local>,
) -> jni::errors::Result<JString<'local>> {
    let input = input.to_string();
    let result = match CORE.lock() {
        Ok(core) => core
            .as_ref()
            .map(|core| core.request(&input))
            .unwrap_or_else(|| json!({"ok":false,"error":"A rede ainda está iniciando."})),
        Err(_) => json!({"ok":false,"error":"Rede indisponível."}),
    };
    JString::from_str(env, result.to_string())
}
