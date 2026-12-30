use std::{ffi::c_void, process::Command, sync::MutexGuard, time::Duration};

use objc2::runtime::Bool;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use serde::Serialize;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::{Recorder, RECORDER};

const GUIDE: &str = "permissions";

extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn rekk_position_guide(webview: *mut c_void);
    fn rekk_set_drag_icon(webview: *mut c_void, x: f64, y: f64, width: f64, height: f64);
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Access {
    Authorized,
    NotDetermined,
    Denied,
    Restricted,
    Unknown,
    // Core Graphics cannot distinguish a refusal from an unanswered request.
    NotGranted,
}

#[derive(Serialize)]
pub struct PermissionStatus {
    mic_permission: Access,
    screen_permission: Access,
    audio_only: bool,
    audio_verified: bool,
}

fn mic_access() -> Access {
    let Some(media_type) = (unsafe { AVMediaTypeAudio }) else {
        return Access::Unknown;
    };
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) } {
        AVAuthorizationStatus::Authorized => Access::Authorized,
        AVAuthorizationStatus::Denied => Access::Denied,
        AVAuthorizationStatus::Restricted => Access::Restricted,
        AVAuthorizationStatus::NotDetermined => Access::NotDetermined,
        _ => Access::Unknown,
    }
}

#[tauri::command]
pub fn permission_status() -> PermissionStatus {
    PermissionStatus {
        mic_permission: mic_access(),
        audio_only: crate::audio_tap::supported(),
        audio_verified: crate::audio_probe::verified(),
        screen_permission: if unsafe { CGPreflightScreenCaptureAccess() } {
            Access::Authorized
        } else {
            Access::NotGranted
        },
    }
}

#[tauri::command]
pub fn prompt_screen_permission() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() }
}

#[tauri::command]
pub async fn request_mic_permission() -> Result<&'static str, String> {
    tauri::async_runtime::spawn_blocking(ensure_microphone_permission)
        .await
        .map_err(|err| err.to_string())??;
    Ok("authorized")
}

pub fn ensure_microphone_permission() -> Result<(), String> {
    use std::sync::mpsc;

    match mic_access() {
        Access::Authorized => Ok(()),
        Access::Denied => Err(
            "Microphone permission is denied for Rekk. Enable it in macOS Settings > Privacy & Security > Microphone."
                .to_string(),
        ),
        Access::Restricted => {
            Err("Microphone permission is restricted by macOS.".to_string())
        }
        Access::NotDetermined => {
            let media_type = unsafe { AVMediaTypeAudio.ok_or("AVMediaTypeAudio is unavailable")? };
            let (tx, rx) = mpsc::channel();
            let block = block2::RcBlock::<dyn Fn(Bool)>::new(move |granted: Bool| {
                let _ = tx.send(granted.as_bool());
            });

            unsafe {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &block);
            }

            let granted = rx
                .recv_timeout(Duration::from_secs(60))
                .map_err(|_| "Timed out waiting for microphone permission.".to_string())?;

            if granted {
                Ok(())
            } else {
                Err("Microphone permission was not granted.".to_string())
            }
        }
        _ => Err("Microphone permission state is unknown.".into()),
    }
}

#[tauri::command]
pub async fn open_privacy_settings(window: WebviewWindow, panel: String) -> Result<(), String> {
    let url = match panel.as_str() {
        "screen" => "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        "microphone" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        }
        other => return Err(format!("Unknown privacy panel: {other}")),
    };
    let result = Command::new("/usr/bin/open")
        .arg(url)
        .output()
        .map_err(|err| format!("Could not open System Settings: {err}"))?;
    if !result.status.success() {
        return Err("Open Privacy & Security in System Settings.".into());
    }
    if window.label() == GUIDE {
        window
            .with_webview(|view| unsafe { rekk_position_guide(view.inner()) })
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn show_permission_guide(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(GUIDE) {
        return window.set_focus().map_err(|err| err.to_string());
    }
    WebviewWindowBuilder::new(
        &app,
        GUIDE,
        WebviewUrl::App("index.html?permissions".into()),
    )
    .title("Rekk permissions")
    .inner_size(350., 430.)
    .decorations(false)
    .transparent(true)
    .shadow(true)
    .resizable(false)
    .always_on_top(true)
    .disable_drag_drop_handler()
    .center()
    .build()
    .map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn set_drag_icon(window: WebviewWindow, bounds: Option<[f64; 4]>) -> Result<(), String> {
    if window.label() != GUIDE {
        return Err("Only the permission guide can display the drag icon.".into());
    }
    if bounds.is_some() {
        app_bundle()?;
    }
    let [x, y, width, height] = bounds.unwrap_or_default();
    // with_webview supplies the live WKWebView on the AppKit main thread.
    window
        .with_webview(move |view| unsafe {
            rekk_set_drag_icon(view.inner(), x, y, width, height);
        })
        .map_err(|err| err.to_string())
}

fn app_bundle() -> Result<std::path::PathBuf, String> {
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|ext| ext == "app"))
        .map(|path| path.to_owned())
        .ok_or_else(|| "Run the installed Rekk.app to use this option.".into())
}

#[tauri::command]
pub fn reveal_app() -> Result<(), String> {
    tauri_plugin_opener::reveal_item_in_dir(app_bundle()?).map_err(|err| err.to_string())
}

pub(super) fn idle_recorder() -> Result<MutexGuard<'static, Option<Recorder>>, String> {
    lock_idle(&RECORDER)
}

fn lock_idle<T>(state: &std::sync::Mutex<Option<T>>) -> Result<MutexGuard<'_, Option<T>>, String> {
    let recorder = state
        .try_lock()
        .map_err(|_| "Recorder busy. Try again later.")?;
    if recorder.is_some() {
        return Err("Stop recording first.".into());
    }
    Ok(recorder)
}

#[tauri::command]
pub fn reset_permissions(app: AppHandle) -> Result<(), String> {
    let _idle = idle_recorder()?;
    let source = if crate::audio_tap::supported() {
        "AudioCapture"
    } else {
        "ScreenCapture"
    };
    for service in [source, "Microphone"] {
        let result = Command::new("/usr/bin/tccutil")
            .args(["reset", service, &app.config().identifier])
            .output()
            .map_err(|err| err.to_string())?;
        if !result.status.success() {
            return Err(format!(
                "Could not reset {service}: {}",
                String::from_utf8_lossy(&result.stderr)
            ));
        }
    }
    Ok(())
}

#[tauri::command]
pub fn restart_app(app: AppHandle) -> Result<(), String> {
    let _idle = idle_recorder()?;
    app.restart()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn diagnostics_and_restart_require_an_idle_recorder() {
        let state = Mutex::new(None);
        let mut idle = lock_idle(&state).unwrap();
        assert!(lock_idle(&state).is_err());
        *idle = Some(());
        drop(idle);
        assert_eq!(lock_idle(&state).unwrap_err(), "Stop recording first.");
    }

    #[test]
    fn preflight_does_not_claim_a_refusal() {
        let status = PermissionStatus {
            mic_permission: Access::NotDetermined,
            audio_only: false,
            audio_verified: false,
            screen_permission: Access::NotGranted,
        };
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            serde_json::json!({"mic_permission": "not_determined", "screen_permission": "not_granted", "audio_only": false, "audio_verified": false})
        );
    }
}
