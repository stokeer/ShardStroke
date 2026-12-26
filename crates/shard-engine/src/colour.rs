//! The color settings of the open projects.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use shard_color::{Engine, Manager, Settings};
use shard_formats::alg::{Object, Value};

/// Managers by project file (empty: a project without one).
static OPEN: OnceLock<Mutex<HashMap<String, Arc<Manager>>>> = OnceLock::new();

/// The color management of project `key`; `read` gives the settings its file holds, asked once.
/// `SHARD_WORKING=srgb|aces` overrides them.
pub fn of(key: &str, read: impl FnOnce() -> Option<Settings>) -> Arc<Manager> {
    static FORCED: OnceLock<Option<Arc<Manager>>> = OnceLock::new();
    let forced = FORCED.get_or_init(|| match std::env::var("SHARD_WORKING").ok().as_deref() {
        Some("srgb") => Some(Manager::legacy()),
        Some("aces") => Some(Arc::new(Manager::new(&Settings { engine: Engine::Ocio, config: "aces".into(), ..Default::default() }))),
        _ => None,
    });
    if let Some(m) = forced {
        return m.clone();
    }
    let open = OPEN.get_or_init(Default::default);
    if let Some(m) = open.lock().ok().and_then(|m| m.get(key).cloned()) {
        return m;
    }
    set(key, &read().unwrap_or_default())
}

/// Give project `key` other settings; everything that opens it from now on uses them.
pub fn set(key: &str, settings: &Settings) -> Arc<Manager> {
    let m = Arc::new(Manager::new(settings));
    if let Ok(mut open) = OPEN.get_or_init(Default::default).lock() {
        open.insert(key.to_string(), m.clone());
    }
    m
}

/// The project is opened again from its file: its own settings apply.
pub fn forget(key: &str) {
    if let Some(mut open) = OPEN.get().and_then(|m| m.lock().ok()) {
        open.remove(key);
    }
}

/// The settings a project document holds.
pub fn settings_in(root: &Object) -> Settings {
    let text = |o: &Object, k: &str| o.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let int = |o: &Object, k: &str| o.get(k).and_then(Value::as_i64).unwrap_or(0);
    let flag = |o: &Object, k: &str| o.get(k).is_some_and(|v| matches!(v, Value::Bool(true)) || v.as_i64() == Some(1));
    let common = |o: &Object, engine: Engine| Settings {
        engine,
        import: ["colorSpaceBitmapInt8", "colorSpaceBitmapInt16", "colorSpaceBitmapFloat"].map(|k| text(o, k)),
        export: ["colorSpaceExportInt8", "colorSpaceExportInt16", "colorSpaceExportFloat"].map(|k| text(o, k)),
        procedural: text(o, "colorSpaceProceduralSource"),
        ..Default::default()
    };
    let part = |k: &str| root.get(k).and_then(Value::as_object);
    match int(root, "colorManagementWorkflow") {
        1 => part("colorManagementOCIO").map(|o| Settings {
            config: text(o, "colorConfigFilepath"),
            standard_srgb: text(o, "colorSpaceStandardSRGB"),
            detect_names: int(o, "autoDetectMethod") == 1,
            ..common(o, Engine::Ocio)
        }),
        2 => part("colorManagementACE").map(|o| Settings {
            working: text(o, "workingColorSpace"),
            embedded_icc: flag(o, "useEmbeddedICC"),
            detect_names: false,
            ..common(o, Engine::Icc)
        }),
        _ => None,
    }
    .unwrap_or_default()
}
