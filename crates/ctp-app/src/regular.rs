//! Обычный Claude с аккаунтом Anthropic через VPN PGC (ADR-031): официальный, неизменённый
//! Claude в обычном профиле `%APPDATA%\Claude`; от PGC — только маршрут через ядро.

use crate::model::{Config, LaunchResult};
use crate::tr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// WebRTC ходит по UDP мимо `--proxy-server` и показал бы настоящий адрес; с этим ключом —
/// только через прокси. Claude его принимает (в его списке запрещённых ключей его нет).
const WEBRTC_ARG: &str = "--force-webrtc-ip-handling-policy=disable_non_proxied_udp";

/// С этими ключами Claude отказывается стартовать (`index.pre.js`, 18.19841.1 и 18.35363.2).
#[cfg(test)]
const REFUSED_BY_CLAUDE: [&str; 16] = [
    "remote-debugging-port",
    "remote-debugging-pipe",
    "ignore-certificate-errors",
    "host-resolver-rules",
    "host-rules",
    "disable-web-security",
    "log-net-log",
    "net-log-capture-mode",
    "ssl-key-log-file",
    "renderer-cmd-prefix",
    "utility-cmd-prefix",
    "gpu-launcher",
    "zygote-cmd-prefix",
    "ppapi-plugin-launcher",
    "nacl-loader-cmd-prefix",
    "browser-subprocess-path",
];

/// Что PGC, его консоль и сессия-хозяин могли оставить в окружении: шлюз, переменные сессий
/// 3p и критика, разметку чужой сессии Claude Code. Обычному Claude они не нужны: сессии его
/// вкладки Code ушли бы мимо Anthropic или сочли бы себя частью чужой сессии.
const STRIP_PREFIXES: [&str; 10] = [
    "ANTHROPIC_",
    "CLAUDE_CODE_",
    "CLAUDECODE",
    "CLAUDE_AGENT_SDK",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "AI_AGENT",
    "AGENT_KIT_",
    "ENABLE_CLAUDEAI_MCP_SERVERS",
    "ENABLE_TOOL_SEARCH",
];

/// Переменные PGC, которые никому, кроме него самого, не нужны.
const PGC_ONLY: [&str; 3] = [
    crate::fetch::URL_ENV,
    crate::ruui::REAL_LOCALAPPDATA_VAR,
    "CLAUDE_USER_DATA_DIR",
];

/// Обычный профиль Claude: его держат Squirrel, MSIX (не виртуализован) и портативный.
pub fn profile() -> Option<PathBuf> {
    Some(dirs::data_dir()?.join("Claude"))
}

/// Открыт ли обычный Claude: занят `lockfile` его профиля (только чтение).
pub fn is_open() -> bool {
    profile().is_some_and(|p| crate::claude::profile_in_use(&p))
}

/// Номер запуска кнопкой: уборку реестра делает сторож последнего запуска, а не прежнего.
static LAUNCHES: AtomicU64 = AtomicU64::new(0);

/// Какой Claude запускать.
enum Target {
    Exe { exe: PathBuf, portable: bool },
    Package(crate::msix::Installed),
}

/// exe из каталога пакета MSIX сам по себе не запускается с аргументами: только через пакет.
fn is_packaged(exe: &Path) -> bool {
    exe.components()
        .any(|part| part.as_os_str().eq_ignore_ascii_case("WindowsApps"))
}

fn target(config: &Config) -> Result<Target, String> {
    let exe = crate::claude::detect(config)
        .or_else(crate::installs::portable_desktop)
        .ok_or_else(|| {
            tr!(
                "Claude Desktop не найден: установите его или скачайте портативный в Настройках",
                "Claude Desktop not found: install it or download the portable one in the settings"
            )
        })?;
    if is_packaged(&exe) {
        return crate::msix::detect().map(Target::Package).ok_or_else(|| {
            tr!(
                "Claude из MSIX найден, но пакет не отвечает — откройте Claude из меню «Пуск»",
                "Claude from MSIX was found, but the package does not answer; open Claude from the Start menu"
            )
        });
    }
    let portable = crate::installs::is_portable_desktop(&exe);
    Ok(Target::Exe { exe, portable })
}

/// Маршрут: VPN включён — только через живое ядро. Ядро не работает — отказ: обычный Claude с
/// настоящим аккаунтом не должен уйти напрямую.
fn route(
    vpn_on: bool,
    core_running: bool,
    proxy: Option<String>,
) -> Result<Option<String>, String> {
    if !vpn_on {
        return Ok(None);
    }
    match proxy {
        Some(url) if core_running => Ok(Some(url)),
        _ => Err(tr!(
            "VPN в PGC включён, но ядро mihomo не работает — обычный Claude не запущен, чтобы он не пошёл напрямую. Запустите ядро в «Прокси и VPN» или выключите VPN.",
            "VPN is on in PGC, but the mihomo core is not running, so the regular Claude was not started: it would go direct. Start the core in Proxy and VPN or turn the VPN off."
        )),
    }
}

/// Аргументы Claude: только маршрут, ничего из 3p.
fn args(proxy: Option<&str>) -> Vec<String> {
    proxy
        .map(|url| vec![format!("--proxy-server={url}"), WEBRTC_ARG.to_string()])
        .unwrap_or_default()
}

/// Постоянное окружение Windows, которое человек задал сам: имя (заглавными) → значение.
/// Пользовательское поверх машинного, как его собирает Windows.
fn persistent_env() -> HashMap<String, String> {
    #[cfg(windows)]
    {
        use windows_registry::{CURRENT_USER, LOCAL_MACHINE};
        let machine =
            LOCAL_MACHINE.open(r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment");
        let user = CURRENT_USER.open("Environment");
        let mut env = HashMap::new();
        for key in [machine, user].into_iter().flatten() {
            if let Ok(values) = key.values() {
                for (name, value) in values {
                    if let Ok(text) = String::try_from(value) {
                        env.insert(name.to_ascii_uppercase(), text);
                    }
                }
            }
        }
        env
    }
    #[cfg(not(windows))]
    HashMap::new()
}

/// Что убрать из окружения и что задать. Переменная хоста, которую человек задал сам,
/// остаётся с его значением, а не с унаследованным: так её получил бы Claude из меню «Пуск».
fn env_changes(
    current: &[(String, String)],
    persistent: &HashMap<String, String>,
    local_appdata: Option<&Path>,
    proxy_env: Vec<(String, String)>,
) -> crate::claude::CodeEnv {
    let mut remove: Vec<String> = PGC_ONLY.iter().map(|name| name.to_string()).collect();
    let mut set = Vec::new();
    for (name, value) in current {
        let upper = name.to_ascii_uppercase();
        if !STRIP_PREFIXES.iter().any(|p| upper.starts_with(p)) || remove.contains(name) {
            continue;
        }
        match persistent.get(&upper) {
            Some(own) if own == value => {}
            Some(own) => set.push((name.clone(), own.clone())),
            None => remove.push(name.clone()),
        }
    }
    set.extend(proxy_env);
    // Настоящая AppData\Local: PGC могли запустить из процесса с подменённой (ADR-001).
    if let Some(local) = local_appdata {
        set.push(("LOCALAPPDATA".into(), local.display().to_string()));
    }
    (remove, set)
}

/// Командные строки главных процессов Claude Desktop в обычном профиле: `claude.exe` с
/// `resources\app.asar` рядом (не Claude Code CLI с тем же именем), без `--type=` (не
/// дочерний) и без `--user-data-dir` (не профиль PGC). `None` — прочитать не вышло.
/// Так видно и Claude, который перезапустился сам (обновление, автозапуск) — без маршрута.
fn open_main_lines() -> Option<Vec<String>> {
    let script = "Get-CimInstance Win32_Process -Filter \"Name='claude.exe'\" | ForEach-Object { \"$($_.ExecutablePath)`t$($_.CommandLine)\" }";
    let mut command = Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(regular_mains(
        &String::from_utf8_lossy(&output.stdout),
        |exe| {
            exe.parent()
                .is_some_and(|dir| dir.join("resources").join("app.asar").is_file())
        },
    ))
}

/// Строки «путь exe<TAB>командная строка»: главные процессы Claude Desktop в обычном профиле.
fn regular_mains(text: &str, is_desktop: impl Fn(&Path) -> bool) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.trim().split_once('\t'))
        .filter(|(exe, line)| is_regular_main(line) && is_desktop(Path::new(exe.trim())))
        .map(|(_, line)| line.trim().to_string())
        .collect()
}

fn is_regular_main(line: &str) -> bool {
    !line.contains("--type=") && !line.contains("--user-data-dir")
}

fn proxy_of(line: &str) -> Option<&str> {
    let rest = line.split("--proxy-server=").nth(1)?;
    rest.split([' ', '"']).next().filter(|url| !url.is_empty())
}

/// Открытый обычный Claude идёт тем же маршрутом, что нужен сейчас: у каждого его главного
/// процесса тот же `--proxy-server` (или его нет, если VPN выключен).
fn routed(lines: &[String], wanted: Option<&str>) -> bool {
    !lines.is_empty() && lines.iter().all(|line| proxy_of(line) == wanted)
}

pub fn launch(config: &Config) -> Result<LaunchResult, String> {
    // Режим, который сейчас применяется (смена, перезапуск ядра), сначала доприменяется:
    // занятый порт ядро меняет при старте.
    let (core, url) = crate::mihomo::settled_route();
    let proxy = route(config.proxy.is_on(), core, url)?;
    let target = target(config)?;
    let profile = profile().ok_or_else(|| {
        tr!(
            "Не найдена папка AppData\\Roaming",
            "AppData\\Roaming folder not found"
        )
    })?;
    let open = crate::claude::profile_in_use(&profile);
    let args = args(proxy.as_deref());
    let current: Vec<(String, String)> = std::env::vars().collect();
    let (remove, set) = env_changes(
        &current,
        &persistent_env(),
        crate::claude::local_appdata().as_deref(),
        crate::installs::proxy_env(),
    );

    // Второй запуск с тем же профилем только показывает открытый Claude: маршрут к нему не
    // применится, а закрывать его мы не будем.
    if open {
        let ok = open_main_lines().is_some_and(|lines| routed(&lines, proxy.as_deref()));
        start(&target, &args, &remove, &set)?;
        return Ok(LaunchResult {
            message: if ok {
                tr!(
                    "Обычный Claude уже открыт с этим маршрутом — показан.",
                    "The regular Claude is already open with this route; showing it."
                )
            } else {
                tr!(
                    "Обычный Claude уже открыт с другим маршрутом (не этой кнопкой, при другом режиме VPN или он перезапустился сам после обновления) — нынешний к нему не применится. Закройте Claude (и в трее) и нажмите кнопку снова.",
                    "The regular Claude is already open with another route (not from this button, with another VPN mode, or restarted by itself after an update); the current one will not apply. Quit Claude (in the tray too) and press the button again."
                )
            },
            warning: !ok,
        });
    }

    #[cfg(windows)]
    let portable_home = match &target {
        Target::Exe { portable: true, .. } => crate::installs::desktop_home(),
        _ => None,
    };
    // Портативный перепишет `claude://` и «Open in Claude Code» на себя: до закрытия они ему
    // нужны (ответ входа через Google), после — вернуть, как было.
    #[cfg(windows)]
    let before = portable_home.as_ref().map(|home| {
        (
            crate::ruui::registry::snapshot(home),
            crate::ruui::registry::capture_without(&crate::ruui::registry::OWNED, home),
        )
    });
    let pid = start(&target, &args, &remove, &set)?;
    let generation = LAUNCHES.fetch_add(1, Ordering::SeqCst) + 1;
    #[cfg(windows)]
    if let (Some(home), Some((snapshot, owned))) = (portable_home, before) {
        std::thread::spawn(move || {
            // Claude берёт `lockfile` не сразу.
            std::thread::sleep(Duration::from_secs(20));
            crate::claude::wait_until_closed(is_open, Duration::from_secs(5), 2);
            // Кнопку нажали снова (уборка — за новым сторожем) или Claude опять открыт.
            if LAUNCHES.load(Ordering::SeqCst) != generation || is_open() {
                return;
            }
            crate::claude::forget_portable(&home, Some(&snapshot));
            crate::ruui::registry::put_back(&owned);
        });
    }
    #[cfg(not(windows))]
    let _ = (generation, profile);

    let who = match &target {
        Target::Exe { portable: true, .. } => tr!(
            " Установленного Claude нет — открыт портативный.",
            " No installed Claude; the portable one was opened."
        ),
        _ => String::new(),
    };
    let pid = pid.map(|pid| format!(" (PID {pid})")).unwrap_or_default();
    let (message, warning) = match (&proxy, config.proxy.mode.as_str()) {
        (None, _) => (
            tr!(
                "Обычный Claude запущен{pid} напрямую: VPN в PGC выключен.{who}",
                "The regular Claude started{pid} direct: the VPN is off in PGC.{who}"
            ),
            true,
        ),
        (Some(_), "app") => (
            tr!(
                "Обычный Claude запущен{pid} через VPN PGC.{who} Вход по почте идёт в его окне. Вход через Google Claude откроет в браузере Windows: сначала нажмите «Браузер через VPN на 5 минут» в «Прокси и VPN».",
                "The regular Claude started{pid} through PGC's VPN.{who} Email sign-in happens in its window. Claude opens Google sign-in in the Windows browser: press Browser through the VPN for 5 minutes in Proxy and VPN first."
            ),
            false,
        ),
        (Some(_), _) => (
            tr!(
                "Обычный Claude запущен{pid} через VPN PGC.{who}",
                "The regular Claude started{pid} through PGC's VPN.{who}"
            ),
            false,
        ),
    };
    Ok(LaunchResult { message, warning })
}

/// Запуск без ожидания; ответ — PID, если он известен (через пакет MSIX — нет).
fn start(
    target: &Target,
    args: &[String],
    remove: &[String],
    set: &[(String, String)],
) -> Result<Option<u32>, String> {
    match target {
        Target::Package(package) => {
            // Пакет окружение вызывающего не наследует; лишнее всё равно снимается явно
            // (`set "ИМЯ="` в cmd.exe убирает переменную).
            let envs: Vec<(String, String)> = remove
                .iter()
                .map(|name| (name.clone(), String::new()))
                .chain(set.iter().cloned())
                .collect();
            crate::msix::launch(package, args, &envs).map_err(|exc| format!("{exc:#}"))?;
            Ok(None)
        }
        Target::Exe { exe, .. } => {
            let mut command = Command::new(exe);
            command
                .args(args)
                .current_dir(exe.parent().unwrap_or_else(|| Path::new(".")));
            for name in remove {
                command.env_remove(name);
            }
            command.envs(set.iter().map(|(n, v)| (n, v)));
            let child = command.spawn().map_err(|exc| {
                let exe = exe.display();
                tr!(
                    "Не удалось запустить {exe}: {exc}",
                    "Could not start {exe}: {exc}"
                )
            })?;
            Ok(Some(child.id()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_core_refuses_instead_of_going_direct() {
        let url = Some("http://127.0.0.1:17990".to_string());
        assert_eq!(route(true, true, url.clone()), Ok(url.clone()));
        assert!(route(true, false, url.clone()).is_err(), "core down");
        assert!(route(true, true, None).is_err(), "no proxy address");
        assert_eq!(route(false, false, url), Ok(None), "VPN off: direct");
    }

    #[test]
    fn the_route_args_are_ones_claude_accepts() {
        let with = args(Some("http://127.0.0.1:17990"));
        assert_eq!(
            with,
            [
                "--proxy-server=http://127.0.0.1:17990",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp"
            ]
        );
        assert!(args(None).is_empty());
        for arg in &with {
            let name = arg.trim_start_matches('-').split('=').next().unwrap();
            assert!(
                !REFUSED_BY_CLAUDE.iter().any(|r| name.starts_with(r)),
                "Claude refuses to start with {arg}"
            );
        }
        // Ничего из 3p: свой профиль и подмена папок — только у Claude PGC.
        assert!(!with.iter().any(|a| a.contains("user-data-dir")));
    }

    #[test]
    fn host_variables_go_unless_the_person_set_them() {
        let current: Vec<(String, String)> = [
            ("ANTHROPIC_BASE_URL", "http://127.0.0.1:17899"),
            ("ANTHROPIC_AUTH_TOKEN", "local"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "own"),
            ("AGENT_KIT_PGC_URL", "http://127.0.0.1:17899"),
            ("CTP_FETCH_URL", "secret"),
            ("Path", r"C:\Windows"),
            ("HTTPS_PROXY", "http://corp:3128"),
        ]
        .iter()
        .map(|(n, v)| (n.to_string(), v.to_string()))
        .collect();
        let persistent: HashMap<String, String> = [
            ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "own".to_string()),
            ("ANTHROPIC_AUTH_TOKEN".to_string(), "mine".to_string()),
        ]
        .into();
        let (remove, set) = env_changes(
            &current,
            &persistent,
            Some(Path::new(r"C:\Users\A\AppData\Local")),
            Vec::new(),
        );
        for gone in [
            "ANTHROPIC_BASE_URL",
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "AGENT_KIT_PGC_URL",
            "CTP_FETCH_URL",
            "CTP_REAL_LOCALAPPDATA",
            "CLAUDE_USER_DATA_DIR",
        ] {
            assert!(remove.iter().any(|r| r == gone), "{gone} stays");
        }
        for kept in [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_AUTH_TOKEN",
            "Path",
            "HTTPS_PROXY",
        ] {
            assert!(!remove.iter().any(|r| r == kept), "{kept} removed");
        }
        // Своя переменная человека, но унаследованное значение — чужое (шлюза): его значение.
        let own = |name: &str, value: &str| (name.to_string(), value.to_string());
        assert_eq!(
            set,
            [
                own("ANTHROPIC_AUTH_TOKEN", "mine"),
                own("LOCALAPPDATA", r"C:\Users\A\AppData\Local")
            ]
        );
        // VPN включён: переменные прокси для сессий вкладки Code.
        let proxy = vec![own("HTTPS_PROXY", "http://127.0.0.1:17990")];
        let (_, set) = env_changes(&current, &persistent, None, proxy.clone());
        assert_eq!(set, [own("ANTHROPIC_AUTH_TOKEN", "mine"), proxy[0].clone()]);
    }

    #[test]
    fn packaged_claude_is_told_by_its_folder() {
        assert!(is_packaged(Path::new(
            r"C:\Program Files\WindowsApps\Claude_18.35363.2.0_x64__pzs8sxrjxfjjc\app\Claude.exe"
        )));
        assert!(!is_packaged(Path::new(
            r"C:\Users\A\AppData\Local\AnthropicClaude\app-18.1.0\claude.exe"
        )));
        assert!(!is_packaged(Path::new(
            r"C:\Tools\WindowsAppsBackup\claude.exe"
        )));
    }

    #[test]
    fn an_open_claude_counts_as_routed_only_with_the_same_proxy() {
        let url = "http://127.0.0.1:17990";
        let ours = format!(
            r#""C:\Users\A\AppData\Local\AnthropicClaude\app-18.1.0\claude.exe" --proxy-server={url} {WEBRTC_ARG}"#
        );
        // Перезапуск после обновления или автозапуск: аргументов нет.
        let restarted = r#""C:\Program Files\WindowsApps\Claude_1\app\Claude.exe""#.to_string();
        let child = format!(r#""C:\x\claude.exe" --type=renderer --proxy-server={url}"#);
        let pgc = r#""C:\x\claude-ru\app-1\claude.exe" "--user-data-dir=C:\x\Claude-3p""#;
        assert!(!is_regular_main(&child) && !is_regular_main(pgc));
        assert!(is_regular_main(&ours) && is_regular_main(&restarted));
        assert_eq!(proxy_of(&ours), Some(url));
        assert_eq!(proxy_of(&restarted), None);
        assert!(routed(std::slice::from_ref(&ours), Some(url)));
        assert!(!routed(
            std::slice::from_ref(&ours),
            Some("http://127.0.0.1:18000")
        ));
        assert!(
            !routed(&[ours.clone(), restarted.clone()], Some(url)),
            "one restarted direct"
        );
        assert!(
            routed(std::slice::from_ref(&restarted), None),
            "VPN off, opened direct"
        );
        assert!(!routed(&[], Some(url)), "nothing read: not known");
    }

    /// Только чтение: открытый обычный Claude находится по командной строке, а Claude Code и
    /// Claude PGC — нет. `cargo test -p ctp-app live_open_regular -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn live_open_regular_claude_is_found_by_its_command_line() {
        let lines = open_main_lines().expect("CIM answered");
        println!("regular Claude main processes: {lines:#?}");
        assert_eq!(
            is_open(),
            !lines.is_empty(),
            "lockfile and processes disagree"
        );
    }

    #[test]
    fn claude_code_processes_named_claude_are_not_the_desktop() {
        let text = [
            r#"C:\Program Files\WindowsApps\Claude_1\app\Claude.exe	"C:\Program Files\WindowsApps\Claude_1\app\Claude.exe" "#,
            r#"C:\Users\A\.local\bin\claude.exe	"C:\Users\A\.local\bin\claude.exe" -p --model opus"#,
            r#"C:\Program Files\WindowsApps\Claude_1\app\Claude.exe	"C:\Program Files\WindowsApps\Claude_1\app\Claude.exe" --type=gpu-process"#,
            "",
        ]
        .join("\r\n");
        let desktop = |exe: &Path| exe.to_string_lossy().contains("WindowsApps");
        assert_eq!(
            regular_mains(&text, desktop),
            [r#""C:\Program Files\WindowsApps\Claude_1\app\Claude.exe""#]
        );
    }

    /// Портативный Claude из `PGC_LIVE_HOME` во временном профиле, как его открыла бы кнопка, с
    /// `--proxy-server` на свой слушатель: у процессов Claude не должно быть ни одного TCP мимо
    /// прокси. Окно Claude откроется на ~30 с; закрываются только процессы из портативной
    /// папки. `cargo test -p ctp-app live_regular -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn live_regular_portable_has_no_direct_connections() {
        use std::io::{BufRead, BufReader};
        use std::sync::Mutex;
        let home = std::env::var("PGC_LIVE_HOME").expect("set PGC_LIVE_HOME");
        // SAFETY: до любых потоков, читающих окружение.
        unsafe { std::env::set_var("CLAUDE_GATEWAY_HOME", &home) };
        let exe = crate::installs::portable_desktop().expect("no portable Claude in PGC_LIVE_HOME");
        let profile = std::env::temp_dir().join("agents").join("pgc-regular-live");
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile).unwrap();

        // Настоящий прокси-пересыльщик: без ответа Claude не дошёл бы до экрана входа.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                    log.lock().unwrap().push(line.trim().to_string());
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                            break;
                        }
                    }
                    let Some(target) = line
                        .strip_prefix("CONNECT ")
                        .and_then(|l| l.split(' ').next())
                    else {
                        return;
                    };
                    let Ok(upstream) = std::net::TcpStream::connect(target) else {
                        return;
                    };
                    let mut client = stream;
                    use std::io::Write;
                    let _ = client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                    let (mut c2, mut u2) =
                        (client.try_clone().unwrap(), upstream.try_clone().unwrap());
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut c2, &mut u2);
                    });
                    let mut upstream = upstream;
                    let _ = std::io::copy(&mut upstream, &mut client);
                });
            }
        });
        ctp_gateway::proxy::set(Some(format!("http://127.0.0.1:{port}")));
        // Ядро здесь не нужно: маршрут задаётся напрямую, как его дал бы route().
        let config = Config {
            claude_path: Some(exe.display().to_string()),
            ..Config::default()
        };
        let target = target(&config).unwrap();
        let mut launch_args = vec![format!("--user-data-dir={}", profile.display())];
        launch_args.extend(args(ctp_gateway::proxy::current().as_deref()));
        let (remove, set) = env_changes(
            &std::env::vars().collect::<Vec<_>>(),
            &persistent_env(),
            crate::claude::local_appdata().as_deref(),
            crate::installs::proxy_env(),
        );
        let before = crate::installs::desktop_home().map(|h| {
            (
                h.clone(),
                crate::ruui::registry::snapshot(&h),
                crate::ruui::registry::capture(&crate::ruui::registry::OWNED),
            )
        });
        start(&target, &launch_args, &remove, &set).unwrap();
        std::thread::sleep(Duration::from_secs(25));

        let folder = exe.parent().unwrap().display().to_string();
        let script = format!(
            "$ids = (Get-Process claude -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -like '{folder}*' }}).Id; \
             Get-NetTCPConnection -ErrorAction SilentlyContinue | Where-Object {{ $ids -contains $_.OwningProcess -and $_.RemoteAddress -notin @('127.0.0.1','::1','0.0.0.0','::') }} | ForEach-Object {{ \"$($_.OwningProcess) $($_.RemoteAddress):$($_.RemotePort)\" }}; \
             Get-Process claude -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -like '{folder}*' }} | Stop-Process -Force"
        );
        let output = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .unwrap();
        let direct = String::from_utf8_lossy(&output.stdout).trim().to_string();
        std::thread::sleep(Duration::from_secs(3));
        if let Some((home, snapshot, owned)) = before {
            crate::claude::forget_portable(&home, Some(&snapshot));
            crate::ruui::registry::put_back(&owned);
        }
        ctp_gateway::proxy::set(None);
        let _ = std::fs::remove_dir_all(&profile);
        let seen = seen.lock().unwrap().clone();
        println!("through the proxy: {seen:?}");
        println!("direct: {direct:?}");
        assert!(
            seen.iter().any(|l| l.starts_with("CONNECT claude.ai")),
            "claude.ai not through the proxy"
        );
        assert!(direct.is_empty(), "connections past the proxy: {direct}");
    }
}
