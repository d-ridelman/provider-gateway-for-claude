//! Tray icon: the window hides here, the gateway keeps running; Exit stops it.

use crate::tr;
use tauri::Manager;
use tauri::menu::{Menu, MenuItem};

pub const TRAY: &str = "main";

pub fn show_main(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Найденная новая версия PGC (ADR-034); до `manage` состояния её нет.
fn update_version(app: &tauri::AppHandle) -> Option<String> {
    let shared = app.try_state::<crate::state::AppShared>()?;
    let update = shared.update.lock().unwrap_or_else(|p| p.into_inner());
    update.as_ref().map(|update| update.version.clone())
}

fn menu(app: &tauri::AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let open = MenuItem::with_id(app, "open", tr!("Открыть", "Open"), true, None::<&str>)?;
    let quit = MenuItem::with_id(
        app,
        "quit",
        tr!("Выход (остановить шлюз)", "Exit (stop the gateway)"),
        true,
        None::<&str>,
    )?;
    match update_version(app) {
        Some(version) => {
            let update = MenuItem::with_id(
                app,
                "update",
                tr!("Обновить до {version}…", "Update to {version}…"),
                true,
                None::<&str>,
            )?;
            Menu::with_items(app, &[&update, &open, &quit])
        }
        None => Menu::with_items(app, &[&open, &quit]),
    }
}

fn tooltip(app: &tauri::AppHandle) -> String {
    match update_version(app) {
        Some(version) => tr!(
            "Provider Gateway for Claude — вышла версия {version}",
            "Provider Gateway for Claude — version {version} is out"
        ),
        None => "Provider Gateway for Claude".to_string(),
    }
}

pub fn build(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    // The tray's own 32 px icon (tools/make_icon.py): the window icon would hand it the 256 px frame to shrink.
    TrayIconBuilder::with_id(TRAY)
        .icon(tauri::include_image!("icons/tray.png"))
        .tooltip(tooltip(app))
        .menu(&menu(app)?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main(app),
            // Окно спросит и поставит — тем же путём, что и кнопка в заголовке.
            "update" => {
                use tauri::Emitter;
                show_main(app);
                let _ = app.emit("update-requested", ());
            }
            "quit" => {
                crate::mihomo::shutdown();
                crate::claude::repair_registry_on_exit(app);
                app.exit(0)
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// Menu labels and tooltip in the current language, with the found update (if any).
pub fn relabel(app: &tauri::AppHandle) {
    if let (Some(tray), Ok(menu)) = (app.tray_by_id(TRAY), menu(app)) {
        let _ = tray.set_menu(Some(menu));
        let _ = tray.set_tooltip(Some(tooltip(app)));
    }
}
