// Skink Sync — lightweight background file synchronisation.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod engine;
mod licence;
mod service;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::DialogExt;

use engine::config::{Job, Settings};
use engine::state::ConflictInfo;
use engine::util::fmt_bytes;
use engine::verify::VerifyReport;
use engine::versions::VersionItem;
use service::{Service, Snapshot};

struct AppState(Arc<Service>);
struct LicenceState(Arc<licence::Licence>);

type R<T> = Result<T, String>;

/// The window is created on demand and destroyed when closed, so that while
/// Skink Sync runs in the background no web view is kept in memory.
fn show_main(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let _ = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("Skink Sync")
        .inner_size(1060.0, 720.0)
        .min_inner_size(880.0, 600.0)
        .center()
        .build();
}

fn close_to_tray(app: &AppHandle) -> bool {
    app.try_state::<AppState>().map(|s| s.0.settings().close_action == "tray").unwrap_or(false)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> R<T> + Send + 'static) -> R<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

#[tauri::command]
fn get_snapshot(s: State<AppState>) -> Snapshot {
    s.0.snapshot()
}

#[tauri::command]
async fn save_job(s: State<'_, AppState>, job: Job) -> R<Job> {
    let svc = s.0.clone();
    blocking(move || svc.save_job(job)).await
}

#[tauri::command]
fn delete_job(s: State<AppState>, id: String) -> R<()> {
    s.0.delete_job(&id)
}

#[tauri::command]
fn run_job(s: State<AppState>, id: String) {
    s.0.enqueue(&id);
}

#[tauri::command]
fn run_all(s: State<AppState>) {
    s.0.run_all();
}

#[tauri::command]
fn stop_job(s: State<AppState>, id: String) {
    s.0.stop(&id);
}

#[tauri::command]
fn set_paused(s: State<AppState>, paused: bool) -> R<()> {
    s.0.set_paused(paused)
}

#[tauri::command]
fn save_settings(app: AppHandle, s: State<AppState>, settings: Settings) -> R<()> {
    let auto = app.autolaunch();
    let current = auto.is_enabled().unwrap_or(false);
    if settings.launch_at_login != current {
        let r = if settings.launch_at_login { auto.enable() } else { auto.disable() };
        r.map_err(|e| format!("Could not change launch at login: {e}"))?;
    }
    s.0.save_settings(settings)
}

#[tauri::command]
async fn verify_job(s: State<'_, AppState>, id: String) -> R<VerifyReport> {
    let svc = s.0.clone();
    blocking(move || svc.verify(&id)).await
}

#[tauri::command]
async fn list_versions(s: State<'_, AppState>, id: String) -> R<Vec<VersionItem>> {
    let svc = s.0.clone();
    blocking(move || svc.versions(&id)).await
}

#[tauri::command]
async fn restore_version(s: State<'_, AppState>, id: String, side: String, version: String) -> R<()> {
    let svc = s.0.clone();
    blocking(move || svc.restore(&id, &side, &version)).await
}

#[tauri::command]
fn list_conflicts(s: State<AppState>, id: String) -> Vec<ConflictInfo> {
    s.0.conflicts(&id)
}

#[tauri::command]
async fn resolve_conflict(s: State<'_, AppState>, id: String, path: String, choice: String) -> R<()> {
    let svc = s.0.clone();
    blocking(move || svc.resolve(&id, &path, &choice)).await
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> R<Option<String>> {
    blocking(move || {
        Ok(app
            .dialog()
            .file()
            .set_title("Choose a folder")
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.display().to_string()))
    })
    .await
}

#[tauri::command]
fn open_folder(path: String) -> R<()> {
    #[cfg(target_os = "windows")]
    let cmd = "explorer";
    #[cfg(target_os = "macos")]
    let cmd = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let cmd = "xdg-open";
    std::process::Command::new(cmd).arg(path).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[tauri::command]
async fn licence_activate(key: String, s: State<'_, AppState>, l: State<'_, LicenceState>) -> R<licence::LicenceView> {
    let (svc, lic) = (s.0.clone(), l.0.clone());
    blocking(move || {
        let v = lic.activate(&key)?;
        svc.set_licence(v.clone());
        Ok(v)
    })
    .await
}

#[tauri::command]
async fn licence_check(s: State<'_, AppState>, l: State<'_, LicenceState>) -> R<licence::LicenceView> {
    let (svc, lic) = (s.0.clone(), l.0.clone());
    blocking(move || {
        let v = lic.validate();
        svc.set_licence(v.clone());
        Ok(v)
    })
    .await
}

#[tauri::command]
async fn licence_deactivate(s: State<'_, AppState>, l: State<'_, LicenceState>) -> R<licence::LicenceView> {
    let (svc, lic) = (s.0.clone(), l.0.clone());
    blocking(move || {
        lic.deactivate()?;
        let v = lic.view();
        svc.set_licence(v.clone());
        Ok(v)
    })
    .await
}

/// Opens a web page or a new email. Only https and mailto links are allowed.
#[tauri::command]
fn open_link(url: String) -> R<()> {
    if !(url.starts_with("https://") || url.starts_with("mailto:")) {
        return Err("Only web and email links can be opened".into());
    }
    #[cfg(target_os = "windows")]
    let r = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", &url]).spawn();
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg(&url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(&url).spawn();
    r.map(|_| ()).map_err(|e| e.to_string())
}

fn tray_tooltip(snap: &Snapshot) -> String {
    if snap.settings.paused {
        return "Skink Sync — paused".into();
    }
    if let Some(id) = &snap.running {
        let name = snap.jobs.iter().find(|j| &j.job.id == id).map(|j| j.job.name.as_str()).unwrap_or("");
        let rate = if snap.rate > 0 { format!(" · {}/s", fmt_bytes(snap.rate)) } else { String::new() };
        return format!("Skink Sync — syncing {name}{rate}");
    }
    let errors = snap.jobs.iter().filter(|j| j.status.state == "error").count();
    let conflicts: u32 = snap.jobs.iter().map(|j| j.status.conflicts).sum();
    if errors > 0 {
        format!("Skink Sync — {errors} job(s) need attention")
    } else if conflicts > 0 {
        format!("Skink Sync — {conflicts} conflict(s) to review")
    } else {
        "Skink Sync — all files up to date".into()
    }
}

fn main() {
    let minimized_arg = std::env::args().any(|a| a == "--minimized");

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_main(app)))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--minimized"])))
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            get_snapshot,
            save_job,
            delete_job,
            run_job,
            run_all,
            stop_job,
            set_paused,
            save_settings,
            verify_job,
            list_versions,
            restore_version,
            list_conflicts,
            resolve_conflict,
            pick_folder,
            open_folder,
            licence_activate,
            licence_check,
            licence_deactivate,
            open_link
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            // SKINK_SYNC_HOME overrides the settings folder (portable installs, testing).
            let dir = match std::env::var_os("SKINK_SYNC_HOME") {
                Some(d) => std::path::PathBuf::from(d),
                None => app.path().app_config_dir()?,
            };
            let svc = Service::new(dir.clone()).map_err(std::io::Error::other)?;

            // Licence: decide from the saved state straight away (works offline), then re-check online
            // at start-up and every 24 h. Re-evaluated every 30 min so the offline grace period ends on time.
            let lic = Arc::new(licence::Licence::load(&dir));
            svc.set_licence(lic.view());
            {
                let (lic, svc) = (lic.clone(), svc.clone());
                std::thread::Builder::new()
                    .name("skink-licence".into())
                    .spawn(move || {
                        let mut first = true;
                        loop {
                            if lic.has_key() && (first || lic.due()) {
                                svc.set_licence(lic.validate());
                            } else {
                                svc.set_licence(lic.view());
                            }
                            first = false;
                            std::thread::sleep(std::time::Duration::from_secs(30 * 60));
                        }
                    })
                    .expect("licence thread");
            }
            app.manage(LicenceState(lic.clone()));

            // Tray icon and menu.
            let open = MenuItem::with_id(app, "open", "Open Skink Sync", true, None::<&str>)?;
            let sync_all = MenuItem::with_id(app, "sync_all", "Sync all now", true, None::<&str>)?;
            let pause = MenuItem::with_id(app, "pause", "Pause syncing", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit Skink Sync", true, None::<&str>)?;
            let sep1 = PredefinedMenuItem::separator(app)?;
            let sep2 = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&open, &sep1, &sync_all, &pause, &sep2, &quit])?;
            let tray_svc = svc.clone();
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().cloned().expect("app icon"))
                .tooltip("Skink Sync")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, ev| match ev.id.as_ref() {
                    "open" => show_main(app),
                    "sync_all" => tray_svc.run_all(),
                    "pause" => {
                        let p = !tray_svc.settings().paused;
                        let _ = tray_svc.set_paused(p);
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                        show_main(tray.app_handle());
                    }
                })
                .build(app)?;

            // Push every state change to the window and the tray.
            let handle = app.handle().clone();
            let last_paused = AtomicBool::new(false);
            let last_tip = std::sync::Mutex::new(String::new());
            svc.set_emitter(Box::new(move |snap| {
                if last_paused.swap(snap.settings.paused, Ordering::Relaxed) != snap.settings.paused {
                    let _ = pause.set_text(if snap.settings.paused { "Resume syncing" } else { "Pause syncing" });
                }
                let tip = tray_tooltip(&snap);
                let mut lt = last_tip.lock().unwrap();
                if *lt != tip {
                    if let Some(t) = handle.tray_by_id("main") {
                        let _ = t.set_tooltip(Some(&tip));
                    }
                    *lt = tip;
                }
                drop(lt);
                if handle.get_webview_window("main").is_some() {
                    let _ = handle.emit("snapshot", &snap);
                }
            }));

            let start_hidden = (minimized_arg || svc.settings().start_minimized) && lic.view().licensed;
            app.manage(AppState(svc.clone()));
            svc.start();
            if !start_hidden {
                show_main(app.handle());
            } else if !close_to_tray(app.handle()) {
                // "Start in the background" in taskbar mode: start minimised on the taskbar.
                show_main(app.handle());
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.minimize();
                }
            }
            Ok(())
        })
        .on_window_event(|_w, ev| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = ev {
                // Default: the close button minimises to the taskbar / Dock and syncing carries on.
                // With "Hide to tray" the window is destroyed to free the web view's memory.
                if !close_to_tray(_w.app_handle()) {
                    api.prevent_close();
                    let _ = _w.minimize();
                }
            }
            if let tauri::WindowEvent::Destroyed = ev {
                #[cfg(target_os = "macos")]
                let _ = _w.app_handle().set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
        })
        .build(tauri::generate_context!())
        .expect("error while starting Skink Sync");

    app.run(|_app, ev| {
        // Closing the window keeps Skink Sync running in the tray; only "Quit" exits.
        if let RunEvent::ExitRequested { api, code, .. } = ev {
            if code.is_none() {
                api.prevent_exit();
            }
        }
    });
}
