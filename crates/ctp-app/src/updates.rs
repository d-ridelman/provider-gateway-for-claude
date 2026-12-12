//! Updates from GitHub Releases (tauri-plugin-updater).
//!
//! The release carries `latest.json`, the NSIS installer and the portable exe, both signed with
//! the project's updater key; the app takes only a file whose signature matches the public key
//! built into it (`plugins.updater.pubkey` in tauri.conf.json). A found version is announced in
//! the tray, by one Windows notification and in the window; it installs on a click (ADR-034).

use crate::tr;
use serde::Serialize;
use std::path::Path;
use std::time::Duration;
use tauri::Manager;
use tauri_plugin_updater::UpdaterExt;

/// While the app lives in the tray it checks again this often after a successful check.
const PERIOD: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the loop wakes up: retries after a failed check (no network) and picks up
/// auto-update being turned on without waiting a whole day.
const TICK: Duration = Duration::from_secs(60 * 60);
/// First check a little after start, not during it.
const FIRST_DELAY: Duration = Duration::from_secs(15);
/// Запись `latest.json` с портативным exe (ADR-034).
const PORTABLE_TARGET: &str = "windows-x86_64-portable";
/// Портативному без своей записи в релизе — скачать вручную.
const RELEASES_PAGE: &str =
    "https://github.com/d-ridelman/provider-gateway-for-claude/releases/latest";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub version: String,
    pub notes: Option<String>,
    /// Портативный PGC, а в релизе нет его exe с подписью: скачать со страницы релиза.
    pub manual: bool,
}

/// PGC поставлен установщиком: NSIS кладёт `uninstall.exe` рядом с exe. Иначе это портативный
/// exe, и установщик поставил бы вторую копию, а перезапуск открыл бы старую (ADR-034).
fn installed_app(exe: &Path) -> bool {
    exe.parent()
        .is_some_and(|dir| dir.join("uninstall.exe").is_file())
}

fn portable() -> bool {
    std::env::current_exe().is_ok_and(|exe| !installed_app(&exe))
}

/// Проверка и скачивание идут через прокси приложения (VPN), если он включён; портативному —
/// его запись в `latest.json`.
fn builder(app: &tauri::AppHandle, portable: bool) -> tauri_plugin_updater::UpdaterBuilder {
    let mut builder = app.updater_builder();
    if let Some(proxy) = ctp_gateway::proxy::current().and_then(|url| url.parse().ok()) {
        builder = builder.proxy(proxy);
    }
    if portable {
        builder = builder.target(PORTABLE_TARGET);
    }
    builder
}

/// The newer release, if there is one. `Err` — the check itself failed (no network,
/// no release yet, bad signature data).
pub async fn check(app: &tauri::AppHandle) -> Result<Option<UpdateInfo>, String> {
    let failed = |exc: tauri_plugin_updater::Error| {
        tr!(
            "Не удалось проверить обновления: {exc}",
            "Could not check for updates: {exc}"
        )
    };
    crate::download::vpn_ready(
        ctp_gateway::proxy::current().as_deref(),
        crate::mihomo::running(),
    )
    .map_err(|exc| format!("{exc:#}"))?;
    let portable = portable();
    let checked = builder(app, portable)
        .build()
        .map_err(|exc| exc.to_string())?
        .check()
        .await;
    let (update, manual) = match checked {
        // Релиз без портативного exe с подписью: версию узнаём по записи установщика.
        Err(tauri_plugin_updater::Error::TargetNotFound(_)) if portable => {
            let update = builder(app, false)
                .build()
                .map_err(|exc| exc.to_string())?
                .check()
                .await
                .map_err(failed)?;
            (update, true)
        }
        other => (other.map_err(failed)?, false),
    };
    Ok(update.map(|update| UpdateInfo {
        version: update.version.clone(),
        notes: update.body.clone(),
        manual,
    }))
}

/// Найденная версия — в состояние окна и меню трея; версия, о которой ещё не говорили, —
/// одним уведомлением Windows.
pub fn found(app: &tauri::AppHandle, update: Option<UpdateInfo>) {
    let shared = app.state::<crate::state::AppShared>();
    let previous = std::mem::replace(
        &mut *shared.update.lock().unwrap_or_else(|p| p.into_inner()),
        update.clone(),
    );
    crate::tray::relabel(app);
    if let Some(update) = update
        && previous.is_none_or(|p| p.version != update.version)
    {
        notify(app, &update.version);
    }
}

/// Уведомление Windows напрямую, без плагина: плагин вставляет свой `window.Notification` во
/// все окна, и окно бот-проверки claude.ai перестало бы выглядеть обычным браузером. AUMID —
/// идентификатор приложения: его несёт ярлык установщика в «Пуске».
#[cfg(windows)]
fn notify(app: &tauri::AppHandle, version: &str) {
    let shown = tauri_winrt_notification::Toast::new(&app.config().identifier)
        .title(&tr!(
            "Вышла Provider Gateway for Claude {version}",
            "Provider Gateway for Claude {version} is out"
        ))
        .text1(&tr!(
            "Обновить: значок в трее → «Обновить до {version}» или кнопка в окне.",
            "To update: the tray icon → “Update to {version}”, or the button in the window."
        ))
        .show();
    if let Err(exc) = shown {
        tracing::info!(error = %exc, "update notification not shown");
    }
}

#[cfg(not(windows))]
fn notify(_app: &tauri::AppHandle, _version: &str) {}

/// Downloads, verifies and runs the installer, then restarts into the new version.
/// The gateway stops with the app; the installer runs in passive mode. The portable exe
/// replaces itself instead (ADR-034).
pub async fn install(app: &tauri::AppHandle) -> Result<(), String> {
    if portable() {
        return install_portable(app).await;
    }
    // Ядро и системный прокси убираются прямо перед запуском установщика — после проверки
    // подписи и распаковки: скачивание может идти через VPN, а сорвавшаяся установка не
    // должна оставить шлюз без прокси.
    // Свой хук заменяет штатный плагина (`cleanup_before_exit`: трей и пр.) — зовём оба.
    // Флаг: прокси остановил именно хук (а не ядро упало раньше само).
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (handle, flag) = (app.clone(), stopped.clone());
    let updater = builder(app, false)
        .on_before_exit(move || {
            // Только живое ядро: упавшее раньше само после сорвавшейся установки не поднимаем.
            let was_running = crate::mihomo::running();
            crate::mihomo::shutdown();
            flag.store(was_running, std::sync::atomic::Ordering::SeqCst);
            handle.cleanup_before_exit();
        })
        .build()
        .map_err(|exc| exc.to_string())?;
    let update = updater
        .check()
        .await
        .map_err(|exc| exc.to_string())?
        .ok_or_else(|| tr!("Обновлений нет", "No update available"))?;
    tracing::info!(version = %update.version, "installing update");
    // До установки: на Windows установщик запускается, и сам плагин завершает процесс, до
    // строки после `download_and_install` дело не доходит. Если русская копия Claude ещё
    // открыта, её след в реестре иначе остался бы до следующего старта.
    crate::claude::repair_registry_on_exit(app);
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|exc| {
            // Хук уже снял ядро, а установщик не запустился (например, отказ в UAC): поднять
            // прокси снова, иначе шлюз остался бы на мёртвом порту. Только после хука: ядро,
            // упавшее раньше само, здесь не трогаем (в TUN это был бы лишний UAC).
            // shortcut: штатный cleanup_before_exit плагина при этом уже спрятал окно и трей
            // (так было и до этой ветки), окно вернёт следующий запуск ярлыка.
            let handle = app.clone();
            if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::spawn(move || crate::commands::start_proxy_in_background(&handle));
            }
            tr!(
                "Обновление не установлено: {exc}",
                "Update not installed: {exc}"
            )
        })?;
    app.restart();
}

/// Портативный exe: скачать свой exe нового релиза (плагин проверяет подпись), поставить на
/// место своего и перезапуститься. Релиз без такой записи — страница релиза в браузере.
async fn install_portable(app: &tauri::AppHandle) -> Result<(), String> {
    let checked = builder(app, true)
        .build()
        .map_err(|exc| exc.to_string())?
        .check()
        .await;
    let update = match checked {
        Ok(Some(update)) => update,
        Ok(None) => return Err(tr!("Обновлений нет", "No update available")),
        Err(tauri_plugin_updater::Error::TargetNotFound(_)) => {
            open_releases_page()?;
            return Ok(());
        }
        Err(exc) => return Err(exc.to_string()),
    };
    tracing::info!(version = %update.version, "updating the portable exe");
    let bytes = update.download(|_, _| {}, || {}).await.map_err(|exc| {
        tr!(
            "Обновление не скачано: {exc}",
            "Update not downloaded: {exc}"
        )
    })?;
    let exe = std::env::current_exe().map_err(|exc| exc.to_string())?;
    replace_exe(&exe, &bytes).map_err(|exc| {
        let shown = exe.display();
        tr!(
            "Не удалось заменить {shown}: {exc}. Скачайте новую версию со страницы релиза.",
            "Could not replace {shown}: {exc}. Download the new version from the release page."
        )
    })?;
    // Как при выходе: ядро и системный прокси снять, реестр копии вернуть.
    crate::mihomo::shutdown();
    crate::claude::repair_registry_on_exit(app);
    crate::codemodel::restore_on_exit(app);
    app.restart();
}

fn open_releases_page() -> Result<(), String> {
    std::process::Command::new("explorer.exe")
        .arg(RELEASES_PAGE)
        .spawn()
        .map(drop)
        .map_err(|exc| exc.to_string())
}

/// Новый exe на место своего. Запущенный exe Windows переименовать даёт, перезаписать — нет:
/// свой уходит в `.old`, новый пишется рядом и встаёт на его место; сбой — прежний назад.
fn replace_exe(exe: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let (fresh, old) = (exe.with_extension("exe.new"), exe.with_extension("exe.old"));
    if let Err(exc) = std::fs::write(&fresh, bytes) {
        let _ = std::fs::remove_file(&fresh);
        return Err(exc);
    }
    let _ = std::fs::remove_file(&old);
    if let Err(exc) = std::fs::rename(exe, &old) {
        let _ = std::fs::remove_file(&fresh);
        return Err(exc);
    }
    if let Err(exc) = std::fs::rename(&fresh, exe) {
        let _ = std::fs::rename(&old, exe);
        let _ = std::fs::remove_file(&fresh);
        return Err(exc);
    }
    Ok(())
}

/// При старте: exe прошлой версии после замены портативного.
pub fn remove_previous_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("exe.old"));
    }
}

/// A check is due if none succeeded yet or the last success is a day old.
fn due(since_ok: Option<Duration>) -> bool {
    since_ok.is_none_or(|elapsed| elapsed >= PERIOD)
}

/// Background checks: shortly after start, then once a day, if the user keeps them on. The
/// same loop looks for a new Claude Desktop and updates the portable one (ADR-033).
pub fn spawn_auto_check(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_DELAY).await;
        let mut last_ok: Option<std::time::Instant> = None;
        let mut desktop_ok: Option<std::time::Instant> = None;
        loop {
            let enabled = {
                let shared = app.state::<crate::state::AppShared>();
                let config = shared.config.lock().unwrap_or_else(|p| p.into_inner());
                config.auto_update
            };
            if enabled && due(last_ok.map(|at| at.elapsed())) {
                match check(&app).await {
                    Ok(update) => {
                        last_ok = Some(std::time::Instant::now());
                        found(&app, update);
                    }
                    Err(exc) => {
                        tracing::info!(error = %exc, "update check failed, retry in an hour")
                    }
                }
            }
            if enabled && due(desktop_ok.map(|at| at.elapsed())) {
                match crate::installs::refresh_desktop(&app, true).await {
                    Ok(()) => desktop_ok = Some(std::time::Instant::now()),
                    Err(exc) => tracing::info!(
                        error = %format!("{exc:#}"),
                        "Claude Desktop check failed, retry in an hour"
                    ),
                }
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_is_due_until_a_day_after_success() {
        assert!(due(None));
        assert!(!due(Some(TICK)));
        assert!(due(Some(PERIOD)));
    }

    #[test]
    fn only_an_exe_with_the_uninstaller_beside_it_is_installed() {
        let dir = crate::download::tests::tempdir();
        let exe = dir.join("provider-gateway.exe");
        std::fs::write(&exe, b"x").unwrap();
        assert!(!installed_app(&exe));
        std::fs::write(dir.join("uninstall.exe"), b"x").unwrap();
        assert!(installed_app(&exe));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_new_exe_takes_the_place_and_a_failure_keeps_the_old_one() {
        let dir = crate::download::tests::tempdir();
        let exe = dir.join("Provider Gateway for Claude.exe");
        std::fs::write(&exe, b"old").unwrap();
        replace_exe(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert_eq!(
            std::fs::read(exe.with_extension("exe.old")).unwrap(),
            b"old"
        );
        assert!(!exe.with_extension("exe.new").exists());

        // Своего exe нет (переименовать нечего): ничего не меняется, `.new` не остаётся.
        let gone = dir.join("gone.exe");
        assert!(replace_exe(&gone, b"new").is_err());
        assert!(!gone.exists() && !gone.with_extension("exe.new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
