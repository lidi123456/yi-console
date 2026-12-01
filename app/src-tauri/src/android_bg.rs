//! Android `:background` process entrypoints and JNI callbacks.
//!
//! Runs a compact Tokio runtime hosting the single `ClientHub` instance inside `BackgroundService`,
//! serves UI calls/events over a UID-restricted Unix domain socket, and delegates system
//! notifications / heartbeat Alarm scheduling back to Kotlin.

use jni::objects::{GlobalRef, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jlong, JNI_FALSE, JNI_TRUE};
use jni::{JNIEnv, JavaVM};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::broadcast;
use yi_client::ipc_bridge::{start_unix_server, UnixServerHandle};
use yi_client::ClientHub;

struct BgState {
    hub: Arc<ClientHub>,
    server: Option<UnixServerHandle>,
    events: broadcast::Sender<Value>,
}

static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static BG: OnceLock<Mutex<Option<BgState>>> = OnceLock::new();
static SERVICE_JVM: OnceLock<JavaVM> = OnceLock::new();
static SERVICE_REF: OnceLock<Mutex<Option<GlobalRef>>> = OnceLock::new();

fn runtime() -> Option<&'static tokio::runtime::Runtime> {
    if let Some(rt) = RT.get() {
        return Some(rt);
    }
    let built = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("yi-bg")
        .enable_all()
        .build()
        .ok()?;
    let _ = RT.set(built);
    RT.get()
}

fn bg_slot() -> &'static Mutex<Option<BgState>> {
    BG.get_or_init(|| Mutex::new(None))
}

fn service_slot() -> &'static Mutex<Option<GlobalRef>> {
    SERVICE_REF.get_or_init(|| Mutex::new(None))
}

fn call_service(
    method: &str,
    sig: &str,
    build_args: impl for<'local> FnOnce(&mut JNIEnv<'local>) -> Option<Vec<jni::objects::JValueOwned<'local>>>,
) {
    let Some(jvm) = SERVICE_JVM.get() else {
        return;
    };
    let Some(target) = service_slot().lock().unwrap().clone() else {
        return;
    };
    let Ok(mut env) = jvm.attach_current_thread() else {
        return;
    };
    let Some(args) = build_args(&mut env) else {
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        return;
    };
    let refs: Vec<JValue> = args.iter().map(|v| v.borrow()).collect();
    let _ = env.call_method(target.as_obj(), method, sig, &refs);
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn register_hooks(hub: &Arc<ClientHub>) {
    hub.set_notify_hook(Arc::new(|note| {
        if let Ok(json_str) = serde_json::to_string(&note) {
            call_service("onNativeNotification", "(Ljava/lang/String;)V", |env| {
                let s = env.new_string(&json_str).ok()?;
                Some(vec![jni::objects::JValueOwned::Object(s.into())])
            });
        }
    }));
    hub.set_cancel_notify_hook(Arc::new(|tag| {
        let tag = tag.to_string();
        call_service("onCancelNotification", "(Ljava/lang/String;)V", |env| {
            let s = env.new_string(&tag).ok()?;
            Some(vec![jni::objects::JValueOwned::Object(s.into())])
        });
    }));
    hub.set_status_summary_hook(Arc::new(|connected, total| {
        call_service("onStatusSummary", "(II)V", |_env| {
            Some(vec![
                jni::objects::JValueOwned::Int(connected as jint),
                jni::objects::JValueOwned::Int(total as jint),
            ])
        });
    }));
    hub.set_settings_hook(Arc::new(|settings| {
        let bg = &settings.background;
        let enabled = if bg.enabled { JNI_TRUE } else { JNI_FALSE };
        let back_to_bg = if bg.back_to_background { JNI_TRUE } else { JNI_FALSE };
        let exclude_recents = if bg.exclude_from_recents { JNI_TRUE } else { JNI_FALSE };
        call_service("onSettingsChanged", "(ZZZ)V", |_env| {
            Some(vec![
                jni::objects::JValueOwned::Bool(enabled),
                jni::objects::JValueOwned::Bool(back_to_bg),
                jni::objects::JValueOwned::Bool(exclude_recents),
            ])
        });
    }));
    hub.set_heartbeat_schedule_hook(Arc::new(|secs| {
        call_service("onScheduleHeartbeat", "(J)V", |_env| {
            Some(vec![jni::objects::JValueOwned::Long(secs as jlong)])
        });
    }));
}

fn start_ipc_server(hub: Arc<ClientHub>, events: broadcast::Sender<Value>, socket_path: PathBuf) -> Option<UnixServerHandle> {
    let hub_c = hub.clone();
    start_unix_server(
        socket_path,
        hub,
        events,
        Arc::new(move |ui_count| {
            if ui_count == 0 {
                hub_c.set_lifecycle(false, None);
            }
        }),
    )
    .ok()
}

#[no_mangle]
pub extern "system" fn Java_dev_yiconsole_app_BackgroundService_nativeStart<'local>(
    mut env: JNIEnv<'local>,
    this: JObject<'local>,
    data_dir: JString<'local>,
    socket_path: JString<'local>,
    bg_enabled: jboolean,
) -> jboolean {
    let data_dir: String = match env.get_string(&data_dir) {
        Ok(s) => s.into(),
        Err(_) => return JNI_FALSE,
    };
    let socket_path: String = match env.get_string(&socket_path) {
        Ok(s) => s.into(),
        Err(_) => return JNI_FALSE,
    };
    if let Ok(vm) = env.get_java_vm() {
        let _ = SERVICE_JVM.set(vm);
    }
    if let Ok(gref) = env.new_global_ref(&this) {
        *service_slot().lock().unwrap() = Some(gref);
    }
    let Some(rt) = runtime() else {
        return JNI_FALSE;
    };

    let mut slot = bg_slot().lock().unwrap();
    if let Some(ref mut existing) = *slot {
        if existing.server.is_none() {
            existing.server = rt.block_on(async {
                start_ipc_server(
                    existing.hub.clone(),
                    existing.events.clone(),
                    PathBuf::from(&socket_path),
                )
            });
        }
        let (connected, total) = existing.hub.status_summary();
        let hub_c = existing.hub.clone();
        drop(slot);
        let _g = rt.enter();
        hub_c.sync_heartbeat_schedule();
        call_service("onStatusSummary", "(II)V", |_env| {
            Some(vec![
                jni::objects::JValueOwned::Int(connected as jint),
                jni::objects::JValueOwned::Int(total as jint),
            ])
        });
        return JNI_TRUE;
    }

    let (tx, _) = broadcast::channel::<Value>(2048);
    let tx_sink = tx.clone();
    let initial_suspended = bg_enabled == JNI_FALSE;
    let hub = rt.block_on(async move {
        ClientHub::new_mobile(
            PathBuf::from(data_dir),
            None,
            false,
            Arc::new(move |v| {
                let _ = tx_sink.send(v);
            }),
            true,
            false,
            initial_suspended,
        )
    });
    register_hooks(&hub);
    let server = rt.block_on(async {
        start_ipc_server(hub.clone(), tx.clone(), PathBuf::from(&socket_path))
    });
    if server.is_none() {
        hub.stop_all();
        return JNI_FALSE;
    }
    let (connected, total) = hub.status_summary();
    let hub_c = hub.clone();
    *slot = Some(BgState {
        hub,
        server,
        events: tx,
    });
    drop(slot);
    let _g = rt.enter();
    hub_c.sync_heartbeat_schedule();
    call_service("onStatusSummary", "(II)V", |_env| {
        Some(vec![
            jni::objects::JValueOwned::Int(connected as jint),
            jni::objects::JValueOwned::Int(total as jint),
        ])
    });
    JNI_TRUE
}

#[no_mangle]
pub extern "system" fn Java_dev_yiconsole_app_BackgroundService_nativeStop<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    *service_slot().lock().unwrap() = None;
    let prev = bg_slot().lock().unwrap().take();
    if let Some(mut state) = prev {
        if let Some(srv) = state.server.take() {
            srv.stop();
        }
        state.hub.stop_all();
    }
}

#[no_mangle]
pub extern "system" fn Java_dev_yiconsole_app_BackgroundService_nativeOnNetworkChanged<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    available: jboolean,
    kind: JString<'local>,
) {
    let kind: String = env.get_string(&kind).map(Into::into).unwrap_or_else(|_| "other".into());
    let hub = bg_slot().lock().unwrap().as_ref().map(|s| s.hub.clone());
    let Some(hub) = hub else { return };
    let Some(rt) = RT.get() else { return };
    let _g = rt.enter();
    hub.on_network_changed(available != JNI_FALSE, kind);
}

#[no_mangle]
pub extern "system" fn Java_dev_yiconsole_app_BackgroundService_nativeHeartbeatTick<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jlong {
    let hub = bg_slot().lock().unwrap().as_ref().map(|s| s.hub.clone());
    let Some(hub) = hub else { return 0 };
    let Some(rt) = RT.get() else { return 0 };
    rt.block_on(hub.on_heartbeat_tick()) as jlong
}

#[no_mangle]
pub extern "system" fn Java_dev_yiconsole_app_BackgroundService_nativeOnUiLifecycle<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    foreground: jboolean,
    suspended_secs: jlong,
) {
    let hub = bg_slot().lock().unwrap().as_ref().map(|s| s.hub.clone());
    let Some(hub) = hub else { return };
    let Some(rt) = RT.get() else { return };
    let _g = rt.enter();
    if foreground != JNI_FALSE {
        hub.on_foreground_resume(suspended_secs.max(0) as u64);
    } else {
        hub.set_lifecycle(false, None);
    }
}

#[no_mangle]
pub extern "system" fn Java_dev_yiconsole_app_BackgroundService_nativeSuspendAndDisconnect<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    let hub = bg_slot().lock().unwrap().as_ref().map(|s| s.hub.clone());
    let Some(hub) = hub else { return };
    let Some(rt) = RT.get() else { return };
    let _g = rt.enter();
    hub.suspend_and_disconnect();
}
