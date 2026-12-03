//! Окно сжатия разговора (ADR-019, ADR-025): одно поле PGC для Desktop и консоли.
//!
//! Консоль получает `CLAUDE_CODE_AUTO_COMPACT_WINDOW`. Сессии Desktop читают
//! `modelSettings` общего `settings.json`; Claude Code (2.1.330–2.1.334) для модели с `[1m]`
//! читает только ключ с `[1m]`, а `/autocompact` пишет без него, поэтому PGC пишет оба ключа.
//! Процент и потолок считаются от окна модели, если оно известно (ADR-025).

use crate::model::{AliasRow, Config, ProviderRow};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Меньше Claude Code окно сжатия не принимает.
pub const MIN: u64 = 100_000;
pub const MAX: u64 = 1_000_000;
/// Окно сессии Desktop у Claude под чужим ID без уровней и без `[1m]`; у остальных — `MAX`.
const PLAIN_WINDOW: u64 = 200_000;
/// Что PGC записал в `settings.json`: ключ → значение (ADR-025).
const LEDGER: &str = "compact-keys.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spec {
    Tokens(u64),
    Percent(u64),
}

/// `400k`, `0.5m`, `400000` или `40%`; токены от `MIN`, процент 1–100. Иначе `None`.
pub fn parse(text: &str) -> Option<Spec> {
    let text = text.trim().to_ascii_lowercase();
    if let Some(percent) = text.strip_suffix('%') {
        let percent: u64 = percent.trim().parse().ok()?;
        return (1..=100)
            .contains(&percent)
            .then_some(Spec::Percent(percent));
    }
    let (number, scale) = match text.chars().last()? {
        'k' => (&text[..text.len() - 1], 1_000.0),
        'm' => (&text[..text.len() - 1], 1_000_000.0),
        _ => (text.as_str(), 1.0),
    };
    let value: f64 = number.trim().parse().ok()?;
    let tokens = (value * scale).round();
    (tokens.is_finite() && tokens >= MIN as f64).then(|| Spec::Tokens((tokens as u64).min(MAX)))
}

/// Окно сжатия в токенах для модели с окном `window`.
pub fn tokens(spec: Spec, window: u64) -> u64 {
    match spec {
        Spec::Tokens(tokens) => tokens,
        Spec::Percent(percent) => window * percent / 100,
    }
    .clamp(MIN, MAX)
}

/// Значение для консоли PGC; `window` — окно, которое PGC задаёт этой консоли.
pub fn console_tokens(config: &Config, window: u64) -> Option<u64> {
    let spec = parse(config.compact_window.as_deref()?)?;
    Some(tokens(spec, window))
}

/// Окно основной модели для консоли: из строки провайдера, нет его — из каталога.
pub fn console_window(provider: &ProviderRow, model: &str, catalog: Option<u64>) -> Option<u64> {
    let id = ctp_core::alias::strip_1m(model).trim();
    provider.windows.get(id).copied().or(catalog)
}

/// Окно модели у провайдера (R): из строки провайдера, у `[1m]` — 1M; иначе неизвестно.
fn model_window(provider: &ProviderRow, row: &AliasRow) -> Option<u64> {
    let id = ctp_core::alias::strip_1m(&row.model).trim();
    provider
        .windows
        .get(id)
        .copied()
        .or(row.supports_1m.then_some(MAX))
}

/// Окно сессии Desktop этой строки (S), по правилу строк меню (`inference_models`): 1M у
/// строк `prefer1m` и с образцом `behavesAs` (у Claude со своим ID — таблица Claude Code,
/// её PGC не знает, а C выше S Claude Code всё равно не поднимет), иначе 200K.
fn session_window(provider: &ProviderRow, row: &AliasRow) -> u64 {
    let effort = provider.max_effort.is_some();
    let openai = provider.kind != "anthropic";
    if effort || crate::claude::desktop_1m(&row.model, openai, row.supports_1m, effort) {
        MAX
    } else {
        PLAIN_WINDOW
    }
}

/// Окно сжатия строки: по полю от min(R, S); поле пусто — R, если оно меньше S.
fn row_value(spec: Option<Spec>, window: Option<u64>, session: u64) -> Option<u64> {
    let work = window.map_or(session, |window| window.min(session));
    let value = match spec {
        Some(Spec::Tokens(tokens)) => tokens.min(work),
        Some(Spec::Percent(percent)) => work * percent / 100,
        None => window.filter(|window| *window < session)?,
    };
    Some(value.clamp(MIN, MAX))
}

/// Что должно стоять в `modelSettings`: ключ → окно сжатия. Ключи моделей одного провайдера
/// Claude Code сводит в один, поэтому значение одно на провайдера — минимум по его строкам.
fn wanted(config: &Config) -> BTreeMap<String, u64> {
    let spec = config.compact_window.as_deref().and_then(parse);
    let mut keys = BTreeMap::new();
    for provider in &config.providers {
        let rows = crate::store::alias_rows(provider);
        let value = rows
            .iter()
            .filter_map(|row| {
                row_value(
                    spec,
                    model_window(provider, row),
                    session_window(provider, row),
                )
            })
            .min();
        let Some(value) = value else {
            continue;
        };
        for row in rows {
            keys.insert(format!("{}[1m]", row.alias), value);
            keys.insert(row.alias, value);
        }
    }
    keys
}

fn read_ledger(path: &Path) -> Option<BTreeMap<String, u64>> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Привести `modelSettings` в соответствие с полем и окнами моделей. `ledger` — журнал
/// записанного: своё, чего больше не должно быть, снимается, только если значение не
/// трогали. Журнала нет (версия до ADR-025) — снимать нечего: при старте PGC ключи текущих
/// моделей перезаписываются и попадают в журнал. `Ok(true)` — `settings.json` записан.
pub fn sync_at(path: &Path, ledger: &Path, config: &Config) -> Result<bool, String> {
    let want = wanted(config);
    let logged = read_ledger(ledger);
    let written = logged.clone().unwrap_or_default();
    if want.is_empty() && written.is_empty() {
        return Ok(false);
    }
    let settings = crate::codemodel::read_settings(path)?;
    if settings.is_none() && want.is_empty() {
        save_ledger(ledger, logged.as_ref(), &want)?;
        return Ok(false);
    }
    let (mut map, newline) = settings.unwrap_or_else(|| (Map::new(), true));
    let before = map.clone();
    let mut models = match map.get("modelSettings") {
        None => Map::new(),
        Some(Value::Object(models)) => models.clone(),
        // Чужая форма: не трогаем.
        Some(_) => return Ok(false),
    };
    for (key, value) in &written {
        if want.contains_key(key) {
            continue;
        }
        let Some(Value::Object(entry)) = models.get_mut(key) else {
            continue;
        };
        // Поправленное человеком остаётся.
        if entry.get("autoCompactWindow") != Some(&Value::from(*value)) {
            continue;
        }
        entry.shift_remove("autoCompactWindow");
        if entry.is_empty() {
            models.shift_remove(key);
        }
    }
    for (key, value) in &want {
        let entry = models
            .entry(key.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(entry) = entry {
            entry.insert("autoCompactWindow".into(), (*value).into());
        }
    }
    // insert на месте старого ключа: порядок остальных не меняется.
    if models.is_empty() {
        map.shift_remove("modelSettings");
    } else {
        map.insert("modelSettings".into(), Value::Object(models));
    }
    let changed = map != before;
    if changed {
        let mut text =
            serde_json::to_string_pretty(&Value::Object(map)).map_err(|exc| exc.to_string())?;
        if newline {
            text.push('\n');
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|exc| exc.to_string())?;
        }
        crate::store::write_file(path, &text)?;
    }
    save_ledger(ledger, logged.as_ref(), &want)?;
    Ok(changed)
}

/// Журнал — после `settings.json`: сбой записи файла оставляет прежний журнал. Пустой журнал
/// без прежнего файла не создаётся.
fn save_ledger(
    path: &Path,
    logged: Option<&BTreeMap<String, u64>>,
    want: &BTreeMap<String, u64>,
) -> Result<(), String> {
    if logged == Some(want) || (logged.is_none() && want.is_empty()) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|exc| exc.to_string())?;
    }
    let text = serde_json::to_string_pretty(want).map_err(|exc| exc.to_string())?;
    crate::store::write_file(path, &text)
}

/// Журнал записанного: одно место для release и dev, ведь `settings.json` у них общий.
fn ledger_path() -> Option<PathBuf> {
    Some(
        crate::claude::local_appdata()?
            .join("ClaudeProviderGateway")
            .join(LEDGER),
    )
}

/// Настоящие `settings.json` и журнал. Изолированный запуск и тесты их не трогают: тесты
/// команд сохраняют провайдеров, а `CLAUDE_GATEWAY_HOME` ставят не все и не всегда.
fn targets() -> Option<(PathBuf, PathBuf)> {
    if cfg!(test) || crate::codemodel::isolated() {
        return None;
    }
    Some((crate::codemodel::user_settings()?, ledger_path()?))
}

/// Общий `settings.json` Claude Code.
pub fn sync(config: &Config) {
    let Some((path, ledger)) = targets() else {
        return;
    };
    match sync_at(&path, &ledger, config) {
        Ok(true) => tracing::info!("compact window written to Claude Code settings"),
        Ok(false) => {}
        Err(exc) => tracing::warn!(error = %exc, "compact window not written"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    struct Setup {
        dir: PathBuf,
        path: PathBuf,
        ledger: PathBuf,
        config: Config,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    impl Setup {
        fn sync(&self) -> bool {
            sync_at(&self.path, &self.ledger, &self.config).unwrap()
        }

        fn file(&self) -> Value {
            serde_json::from_str(&fs::read_to_string(&self.path).unwrap()).unwrap()
        }

        fn window(&self, key: &str) -> Option<u64> {
            self.file()["modelSettings"][key]["autoCompactWindow"].as_u64()
        }
    }

    fn provider(id: &str, models: &[&str]) -> ProviderRow {
        ProviderRow {
            id: id.into(),
            kind: "openai".into(),
            base_url: format!("https://{id}.example/v1"),
            models: models.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        }
    }

    fn setup(compact: Option<&str>, providers: Vec<ProviderRow>) -> Setup {
        let dir = std::env::temp_dir()
            .join("agents")
            .join(format!("ctp-compact-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let mut config = crate::store::load_or_create(&dir).unwrap();
        config.providers = providers;
        config.compact_window = compact.map(str::to_string);
        Setup {
            path: dir.join("settings.json"),
            ledger: dir.join(LEDGER),
            dir,
            config,
        }
    }

    fn alias(config: &Config, provider: usize, row: usize) -> String {
        crate::store::alias_rows(&config.providers[provider])[row]
            .alias
            .clone()
    }

    #[test]
    fn tests_never_reach_the_real_settings() {
        // Тесты `commands` сохраняют провайдеров, а это `sync`.
        assert!(targets().is_none());
    }

    #[test]
    fn the_field_takes_tokens_and_percent_and_nothing_else() {
        assert_eq!(parse("400k"), Some(Spec::Tokens(400_000)));
        assert_eq!(parse(" 400000 "), Some(Spec::Tokens(400_000)));
        assert_eq!(parse("0.5M"), Some(Spec::Tokens(500_000)));
        assert_eq!(parse("2m"), Some(Spec::Tokens(MAX)));
        assert_eq!(parse("40%"), Some(Spec::Percent(40)));
        for bad in [
            "", "abc", "99k", "50000", "0%", "101%", "-5%", "k", "%", "NaN",
        ] {
            assert_eq!(parse(bad), None, "{bad:?}");
        }
        assert_eq!(tokens(Spec::Percent(40), MAX), 400_000);
        assert_eq!(
            tokens(Spec::Percent(40), PLAIN_WINDOW),
            MIN,
            "не ниже минимума"
        );
        assert_eq!(tokens(Spec::Percent(100), MAX), MAX);
    }

    #[test]
    fn both_model_keys_are_written_and_the_rest_of_the_file_stays() {
        let s = setup(Some("400k"), vec![provider("opencode", &["glm-5.3[1m]"])]);
        let alias = alias(&s.config, 0, 0);
        fs::write(
            &s.path,
            "{\n  \"theme\": \"dark\",\n  \"modelSettings\": {\n    \"opus\": {\n      \"effortLevel\": \"high\"\n    }\n  },\n  \"language\": \"Russian\"\n}\n",
        )
        .unwrap();
        assert!(s.sync());
        // Ключ с `[1m]` — тот, что Claude Code 2.1.330–2.1.334 читает у модели с `[1m]`.
        assert_eq!(s.window(&format!("{alias}[1m]")), Some(400_000));
        assert_eq!(s.window(&alias), Some(400_000));
        let after = s.file();
        assert_eq!(
            after["modelSettings"]["opus"],
            json!({"effortLevel": "high"})
        );
        assert_eq!(after["theme"], "dark");
        assert!(fs::read_to_string(&s.path).unwrap().ends_with('\n'));
        // Второй раз то же самое — файл не переписывается.
        assert!(!s.sync());
    }

    #[test]
    fn a_row_with_levels_counts_a_percent_from_its_session_window() {
        // Строка без `[1m]` с уровнями: сессия идёт по окну образца (1M), окно модели неизвестно.
        let mut p = provider("opencode", &["glm-5.3"]);
        p.max_effort = Some("high".into());
        let s = setup(Some("40%"), vec![p]);
        let alias = alias(&s.config, 0, 0);
        assert!(s.sync());
        assert_eq!(s.window(&alias), Some(400_000), "было 100K от 200K");
        assert_eq!(s.window(&format!("{alias}[1m]")), Some(400_000));
    }

    #[test]
    fn the_field_is_capped_and_counted_by_the_model_window() {
        let mut p = provider("opencode", &["glm-5.3"]);
        p.windows = [("glm-5.3".to_string(), 200_000)].into();
        let mut s = setup(Some("400k"), vec![p]);
        let alias = alias(&s.config, 0, 0);
        s.sync();
        assert_eq!(s.window(&alias), Some(200_000), "не выше окна модели");
        s.config.compact_window = Some("40%".into());
        s.sync();
        assert_eq!(s.window(&alias), Some(MIN), "80K, поднятые до минимума");
        s.config.compact_window = Some("60%".into());
        s.sync();
        assert_eq!(s.window(&alias), Some(120_000));
    }

    #[test]
    fn an_empty_field_writes_a_known_smaller_window_to_the_whole_provider() {
        let mut small = provider("opencode", &["glm-5.3", "kimi-k3[1m]"]);
        small.windows = [
            ("glm-5.3".to_string(), 128_000),
            ("kimi-k3".to_string(), 256_000),
        ]
        .into();
        let other = provider("deepseek", &["deepseek-v4"]);
        let s = setup(None, vec![small, other]);
        assert!(s.sync());
        // Claude Code свёл бы ключи провайдера в один — значение одно, минимум по строкам.
        for row in 0..2 {
            let alias = alias(&s.config, 0, row);
            assert_eq!(s.window(&alias), Some(128_000), "{alias}");
            assert_eq!(s.window(&format!("{alias}[1m]")), Some(128_000));
        }
        let unknown = alias(&s.config, 1, 0);
        assert_eq!(
            s.window(&unknown),
            None,
            "окно неизвестно — решает Claude Code"
        );
    }

    #[test]
    fn a_window_below_the_minimum_becomes_the_minimum() {
        let mut p = provider("local", &["qwen3:8b"]);
        p.windows = [("qwen3:8b".to_string(), 32_000)].into();
        let s = setup(None, vec![p]);
        let alias = alias(&s.config, 0, 0);
        s.sync();
        assert_eq!(s.window(&alias), Some(MIN));
    }

    #[test]
    fn what_is_no_longer_wanted_goes_only_if_untouched() {
        let mut s = setup(
            Some("400k"),
            vec![provider("opencode", &["glm-5.3[1m]", "kimi-k3[1m]"])],
        );
        fs::write(&s.path, "{\"theme\":\"dark\"}").unwrap();
        s.sync();
        let glm = alias(&s.config, 0, 0);
        let kimi = alias(&s.config, 0, 1);
        // Человек сам поправил значение одной строки.
        let mut file = s.file();
        file["modelSettings"][&kimi]["autoCompactWindow"] = json!(300_000);
        file["modelSettings"][&kimi]["effortLevel"] = json!("high");
        fs::write(&s.path, file.to_string()).unwrap();
        // Обе модели удалены из провайдера: остатки перебивали бы поле (ADR-025).
        s.config.providers[0].models = vec!["new-model".into()];
        assert!(s.sync());
        let after = s.file();
        assert!(after["modelSettings"].get(&glm).is_none());
        assert!(after["modelSettings"].get(format!("{glm}[1m]")).is_none());
        assert!(after["modelSettings"].get(format!("{kimi}[1m]")).is_none());
        assert_eq!(
            after["modelSettings"][&kimi],
            json!({"autoCompactWindow": 300_000, "effortLevel": "high"}),
            "чужое остаётся"
        );
        assert_eq!(s.window(&alias(&s.config, 0, 0)), Some(400_000));
        // Поле очищено: снимается всё своё, файл без modelSettings PGC.
        s.config.compact_window = None;
        assert!(s.sync());
        assert!(
            s.file()["modelSettings"]
                .get(alias(&s.config, 0, 0))
                .is_none()
        );
        assert_eq!(s.file()["theme"], "dark");
        assert_eq!(read_ledger(&s.ledger), Some(BTreeMap::new()));
    }

    #[test]
    fn a_file_of_the_previous_version_is_taken_over_at_start() {
        // Записано прежней версией (ADR-019): 400K у `[1m]`, 100K у обычного ключа.
        let mut s = setup(Some("40%"), vec![provider("opencode", &["glm-5.3[1m]"])]);
        let alias = alias(&s.config, 0, 0);
        let old = json!({"modelSettings": {
            format!("{alias}[1m]"): {"autoCompactWindow": 400_000},
            alias.clone(): {"autoCompactWindow": 100_000},
            "claude-gone-12345678": {"autoCompactWindow": 100_000}
        }});
        fs::write(&s.path, old.to_string()).unwrap();
        // Старт PGC: значения по новому правилу и журнал.
        assert!(s.sync());
        assert_eq!(s.window(&alias), Some(400_000));
        s.config.compact_window = None;
        assert!(s.sync());
        let after = s.file();
        assert!(after["modelSettings"].get(&alias).is_none());
        assert!(after["modelSettings"].get(format!("{alias}[1m]")).is_none());
        // Ключ модели, удалённой до журнала, PGC не опознаёт и не трогает.
        assert_eq!(
            after["modelSettings"]["claude-gone-12345678"]["autoCompactWindow"],
            100_000
        );
    }

    #[test]
    fn an_empty_field_leaves_the_file_and_foreign_forms_alone() {
        let mut s = setup(None, vec![provider("opencode", &["glm-5.3[1m]"])]);
        // Поле не задано и не было: ни файла, ни журнала.
        assert!(!s.sync());
        assert!(!s.path.exists());
        assert!(!s.ledger.exists());
        // Не объект и чужая форма `modelSettings` не трогаются.
        s.config.compact_window = Some("400k".into());
        for text in ["{ broken", "[1]", r#"{"modelSettings":[]}"#] {
            fs::write(&s.path, text).unwrap();
            let _ = sync_at(&s.path, &s.ledger, &s.config);
            assert_eq!(fs::read_to_string(&s.path).unwrap(), text);
        }
    }

    #[test]
    fn the_console_gets_tokens_counted_from_its_own_window() {
        let mut s = setup(Some("40%"), vec![provider("opencode", &["glm-5.3[1m]"])]);
        assert_eq!(console_tokens(&s.config, MAX), Some(400_000));
        assert_eq!(console_tokens(&s.config, 500_000), Some(200_000));
        s.config.compact_window = Some("300k".into());
        assert_eq!(console_tokens(&s.config, MAX), Some(300_000));
        s.config.compact_window = None;
        assert_eq!(console_tokens(&s.config, MAX), None);
    }

    #[test]
    fn the_console_window_comes_from_the_provider_row_first() {
        let mut p = provider("opencode", &["glm-5.3[1m]"]);
        assert_eq!(
            console_window(&p, "glm-5.3[1m]", Some(256_000)),
            Some(256_000)
        );
        assert_eq!(console_window(&p, "glm-5.3[1m]", None), None);
        p.windows = [("glm-5.3".to_string(), 200_000)].into();
        assert_eq!(
            console_window(&p, "glm-5.3[1m]", Some(256_000)),
            Some(200_000)
        );
    }
}
