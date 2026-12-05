//! Пробный запуск сервера из сборки: по логу и отчёту о падении находим мод,
//! который мешает серверу. Здесь только разбор текста, типы итога и работа с
//! файлами; сами запуски — в `manager::trial_run`.
//!
//! Что ищем (от точного к догадкам):
//! - загрузчик сам назвал мод: «Mod loading issue for: x» и `Mod File:` у
//!   NeoForge/Forge, `Failed to create mod instance. ModID: x` у Forge,
//!   `provided by 'x'` у Fabric (ошибка точки входа);
//! - не хватает зависимости: `Mod ID: 'b', Requested by: 'a', … Actual version:
//!   '[MISSING]'` у NeoForge/Forge, `- Mod 'A' (a) … requires … b, which is
//!   missing!` у Fabric;
//! - не применился mixin мода (`Mixin apply for mod x`, `… from mod x`);
//! - мод полез в клиентский код игры: `NoClassDefFoundError: net/minecraft/client/…`,
//!   `invalid dist DEDICATED_SERVER`, `in environment type SERVER`. Это ищется и
//!   после удачного запуска: так ScalableLux не роняет сервер, а тихо ломает свет;
//! - догадка: первый мод в стеке отчёта о падении (или последнего исключения в логе).
//!
//! Мод узнаётся по id (`TRANSFORMER/x@…`, метаданные jar), по имени файла в стеке
//! (`~[x.jar:?]`) и по имени mixin-метода (`handler$abc000$x$…`). Виноватым может
//! быть только мод, который лежит в папке модов сервера.

use std::collections::HashSet;
use std::path::Path;
use std::time::SystemTime;

use serde::Serialize;
use ts_rs::TS;

use crate::jarmeta;

/// Куда убираются моды, мешающие серверу (их не удаляем). Та же папка, что при
/// обновлении сервера.
pub const DISABLED_DIR: &str = "mods-disabled";

/// Мод в папке модов (сервера или сборки).
#[derive(Clone, Debug, PartialEq)]
pub struct ModFile {
    pub file: String,
    pub title: String,
    pub mod_ids: Vec<String>,
}

/// Все `.jar` папки с id модов из метаданных. Читает файлы: звать из `spawn_blocking`.
pub fn scan_mods(dir: &Path) -> Vec<ModFile> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut mods: Vec<ModFile> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            if !file.to_ascii_lowercase().ends_with(".jar") {
                return None;
            }
            let meta = jarmeta::read(&e.path());
            let title = meta.name.clone().unwrap_or_else(|| file.trim_end_matches(".jar").to_string());
            Some(ModFile { file, title, mod_ids: meta.mod_ids })
        })
        .collect();
    mods.sort_by(|a, b| a.file.cmp(&b.file));
    mods
}

/// Почему мод убран с сервера (или добавлен на него).
#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export)]
pub enum TrialReason {
    /// Мод обращается к клиентскому коду игры: на сервере ему не место.
    ClientOnly,
    /// Моду нужен мод, которого нет на сервере и нет в сборке (или он сам мешает серверу).
    MissingDependency { dependency: String },
    /// Моду нужна другая версия зависимости или он несовместим с другим модом.
    Incompatible { dependency: String },
    /// Загрузчик сообщил, что мод не загрузился.
    FailedToLoad,
    /// Не применились изменения кода игры (mixin) из этого мода.
    MixinFailed,
    /// Мод первым встречается в отчёте о падении: скорее всего, он.
    Crashed,
    /// Добавлен на сервер из сборки: без него не запускается другой мод.
    NeededBy { title: String },
}

impl TrialReason {
    /// Для консоли сервера: «… (клиентский мод)».
    pub fn describe(&self) -> String {
        match self {
            TrialReason::ClientOnly => "мод только для игроков: на сервере обращается к клиентскому коду игры".into(),
            TrialReason::MissingDependency { dependency } => format!("ему нужен мод «{dependency}», а поставить его на сервер нельзя"),
            TrialReason::Incompatible { dependency } => format!("не сочетается с модом «{dependency}» (не та версия)"),
            TrialReason::FailedToLoad => "загрузчик сообщил, что мод не загрузился".into(),
            TrialReason::MixinFailed => "мод не смог встроиться в код сервера (mixin)".into(),
            TrialReason::Crashed => "сервер упал в коде этого мода".into(),
            TrialReason::NeededBy { title } => format!("без него не запускается «{title}»"),
        }
    }
}

/// Мод, который пробный запуск убрал или добавил.
#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TrialMod {
    pub file: String,
    pub title: String,
    pub reason: TrialReason,
    /// `false` — догадка по стеку: если мод нужен, его стоит вернуть и проверить.
    pub sure: bool,
}

/// Итог пробного запуска.
#[derive(Serialize, Clone, Debug, Default, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TrialReport {
    /// Сервер запустился и работает.
    pub ok: bool,
    /// Сколько было запусков.
    pub attempts: u32,
    /// Убраны в `mods-disabled`.
    pub removed: Vec<TrialMod>,
    /// Добавлены из сборки (зависимости серверных модов).
    pub added: Vec<TrialMod>,
    /// Почему сервер так и не запустился: строка ошибки из лога.
    pub problem: Option<String>,
    /// Пробный запуск прервал пользователь (остановил сервер).
    pub cancelled: bool,
}

/// Подозреваемый мод (по имени файла в папке модов сервера).
#[derive(Clone, Debug, PartialEq)]
pub struct Suspect {
    pub file: String,
    pub reason: TrialReason,
    pub sure: bool,
}

/// Моду `required_by` (файл) не хватает мода с id `dependency`.
#[derive(Clone, Debug, PartialEq)]
pub struct Missing {
    pub dependency: String,
    pub required_by: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diagnosis {
    pub suspects: Vec<Suspect>,
    pub missing: Vec<Missing>,
    /// Главная ошибка из лога, если сервер не запустился (для человека).
    pub problem: Option<String>,
}

/// Разбор лога, вывода и отчёта о падении. `started` — сервер дошёл до «Done»:
/// тогда ищутся только обращения модов к клиентскому коду.
pub fn diagnose(texts: &[&str], mods: &[ModFile], started: bool) -> Diagnosis {
    let idx = Index { mods };
    let lines: Vec<&str> = texts.iter().flat_map(|t| t.lines()).collect();
    let mut found = Found::default();

    client_code(&lines, &idx, &mut found);
    if !started {
        loading_issues(&lines, &idx, &mut found);
        forge_dependencies(&lines, &idx, &mut found);
        fabric_resolution(&lines, &idx, &mut found);
        named_failures(&lines, &idx, &mut found);
        mixin_failures(&lines, &idx, &mut found);
        if found.suspects.is_empty() && found.missing.is_empty() {
            guess_from_stack(texts, &idx, &mut found);
        }
    }

    // Нехватка, которую уже не исправить добавлением (мод-требователь сам виноват), не нужна.
    let suspects = found.suspects;
    let missing = found
        .missing
        .into_iter()
        .filter(|m| !suspects.iter().any(|s| s.file == m.required_by))
        .filter(|m| idx.by_id(&m.dependency).is_none())
        .collect();
    Diagnosis { suspects, missing, problem: if started { None } else { problem(texts) } }
}

#[derive(Default)]
struct Found {
    suspects: Vec<Suspect>,
    missing: Vec<Missing>,
}

impl Found {
    fn suspect(&mut self, m: &ModFile, reason: TrialReason, sure: bool) {
        if let Some(old) = self.suspects.iter_mut().find(|s| s.file == m.file) {
            // Точная причина важнее догадки; первая точная — остаётся.
            if sure && !old.sure {
                *old = Suspect { file: m.file.clone(), reason, sure };
            }
            return;
        }
        self.suspects.push(Suspect { file: m.file.clone(), reason, sure });
    }

    fn missing(&mut self, dependency: &str, required_by: &ModFile) {
        let item = Missing { dependency: dependency.to_string(), required_by: required_by.file.clone() };
        if !self.missing.contains(&item) {
            self.missing.push(item);
        }
    }
}

struct Index<'a> {
    mods: &'a [ModFile],
}

impl<'a> Index<'a> {
    fn by_id(&self, id: &str) -> Option<&'a ModFile> {
        let id = id.trim();
        if id.is_empty() {
            return None;
        }
        self.mods.iter().find(|m| m.mod_ids.iter().any(|x| x.eq_ignore_ascii_case(id)))
    }

    fn by_file(&self, name: &str) -> Option<&'a ModFile> {
        let name = percent_decode(name.trim());
        self.mods.iter().find(|m| m.file.eq_ignore_ascii_case(&name))
    }
}

/// `%2B` → `+`, `%20` → пробел: так NeoForge/Forge пишут пути к файлам.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            // Сначала байты: срез посреди русской буквы упал бы.
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
            && let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Начало строки из символов, допустимых в id мода.
fn ident(s: &str) -> &str {
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'))
        .unwrap_or(s.len());
    s[..end].trim_end_matches('.')
}

fn after<'a>(s: &'a str, pat: &str) -> Option<&'a str> {
    s.find(pat).map(|i| &s[i + pat.len()..])
}

fn after_ci<'a>(s: &'a str, pat: &str) -> Option<&'a str> {
    s.to_ascii_lowercase().find(&pat.to_ascii_lowercase()).map(|i| &s[i + pat.len()..])
}

/// Текст в одинарных кавычках сразу после `pat`: `Mod ID: 'sodium'` → `sodium`.
fn quoted_after<'a>(s: &'a str, pat: &str) -> Option<&'a str> {
    let rest = after(s, pat)?.strip_prefix('\'')?;
    rest.find('\'').map(|end| &rest[..end])
}

/// Текст внутри последних скобок: `Mod 'Sodium' (sodium)` → `sodium`.
fn last_parens(s: &str) -> Option<&str> {
    let close = s.rfind(')')?;
    let open = s[..close].rfind('(')?;
    Some(&s[open + 1..close])
}

/// Сообщение строки лога без префикса `[время] [поток/УРОВЕНЬ] [логгер]: `.
fn message(line: &str) -> &str {
    match line.rfind("]: ") {
        Some(i) => &line[i + 3..],
        None => line,
    }
}

/// Строка стека: текст после `at `, без хвоста ` {mixin …}` (там перечислены
/// все моды, чьи mixin есть в классе, — к ошибке они отношения не имеют).
fn frame(line: &str) -> Option<&str> {
    let text = message(line).trim_start().strip_prefix("at ")?;
    Some(text.split(" {").next().unwrap_or(text))
}

fn is_stack_line(line: &str) -> bool {
    let m = message(line).trim_start();
    m.starts_with("at ") || m.starts_with("Caused by:") || m.starts_with("... ") || m.starts_with("Suppressed:")
}

/// `handler$cpf000$scalablelux$init…` — у mixin-методов в имени есть id мода.
fn mixin_method_mod<'a>(text: &str, idx: &Index<'a>) -> Option<&'a ModFile> {
    let parts: Vec<&str> = text.split('$').collect();
    parts.windows(2).find_map(|w| {
        let tag = w[0].as_bytes();
        let is_tag = tag.len() == 6 && tag[..3].iter().all(u8::is_ascii_lowercase) && tag[3..].iter().all(u8::is_ascii_digit);
        if is_tag { idx.by_id(w[1]) } else { None }
    })
}

/// Мод, которому принадлежит строка стека.
fn frame_mod<'a>(frame: &str, idx: &Index<'a>) -> Option<&'a ModFile> {
    if let Some(m) = after(frame, "TRANSFORMER/").and_then(|rest| idx.by_id(ident(rest.split('@').next().unwrap_or("")))) {
        return Some(m);
    }
    if let Some(m) = mixin_method_mod(frame, idx) {
        return Some(m);
    }
    // `~[e4mc-neoforge-6.2.3.jar:?]`, `[mod.jar%23190!/:?]`.
    let mut rest = frame;
    while let Some(i) = rest.find(".jar") {
        let start = rest[..i].rfind(['[', '/', '\\', ' ', '(']).map_or(0, |s| s + 1);
        if let Some(m) = idx.by_file(&format!("{}.jar", &rest[start..i])) {
            return Some(m);
        }
        rest = &rest[i + 4..];
    }
    None
}

/// Первый мод в стеке, начиная со строки `from` (сама строка ошибки тоже
/// смотрится: в ней бывает имя mixin-метода).
fn stack_mod<'a>(lines: &[&str], from: usize, idx: &Index<'a>) -> Option<&'a ModFile> {
    if let Some(m) = mixin_method_mod(lines[from], idx) {
        return Some(m);
    }
    for line in lines.iter().skip(from + 1).take(80) {
        if !is_stack_line(line) {
            break;
        }
        if let Some(m) = frame(line).and_then(|f| frame_mod(f, idx)) {
            return Some(m);
        }
    }
    None
}

fn mentions_client_code(text: &str) -> bool {
    text.contains("invalid dist DEDICATED_SERVER")
        || text.contains("in environment type SERVER")
        || ((text.contains("NoClassDefFoundError") || text.contains("ClassNotFoundException"))
            && (text.contains("net/minecraft/client/") || text.contains("net.minecraft.client.")))
}

/// Мод полез в клиентский код. Предупреждения mixin («цель не найдена»)
/// не считаются: так ведут себя и нормальные серверные моды.
fn client_code(lines: &[&str], idx: &Index, found: &mut Found) {
    for (i, line) in lines.iter().enumerate() {
        if !mentions_client_code(line) || line.contains("[mixin") || line.contains("/WARN]") {
            continue;
        }
        if let Some(m) = stack_mod(lines, i, idx) {
            found.suspect(m, TrialReason::ClientOnly, true);
        }
    }
}

/// NeoForge/Forge: раздел `-- Mod loading issue for: x --` в отчёте о падении.
fn loading_issues(lines: &[&str], idx: &Index, found: &mut Found) {
    for (i, line) in lines.iter().enumerate() {
        let Some(rest) = after(line, "Mod loading issue for: ") else { continue };
        let id = ident(rest.trim());
        let section: Vec<&str> = lines[i + 1..]
            .iter()
            .take(80)
            .take_while(|l| !l.trim_start().starts_with("-- "))
            .copied()
            .collect();
        let by_file = section.iter().find_map(|l| {
            let path = after_ci(l, "mod file:")?.trim();
            idx.by_file(path.rsplit(['/', '\\']).next().unwrap_or(path))
        });
        let Some(m) = by_file.or_else(|| idx.by_id(id)) else { continue };
        let text = section.join("\n");
        let reason = if mentions_client_code(&text) { TrialReason::ClientOnly } else { TrialReason::FailedToLoad };
        found.suspect(m, reason, true);
    }
}

/// NeoForge/Forge: `Mod ID: 'b', Requested by: 'a', Expected range: '…', Actual version: '[MISSING]'`.
fn forge_dependencies(lines: &[&str], idx: &Index, found: &mut Found) {
    for line in lines {
        let (Some(dep), Some(req)) = (quoted_after(line, "Mod ID: "), quoted_after(line, "Requested by: ")) else {
            continue;
        };
        let Some(requester) = idx.by_id(req) else { continue };
        let actual = quoted_after(line, "Actual version: ").unwrap_or("[MISSING]");
        if actual.contains("MISSING") {
            found.missing(dep, requester);
        } else {
            found.suspect(requester, TrialReason::Incompatible { dependency: dep.to_string() }, true);
        }
    }
}

/// Fabric: «Mod resolution encountered an incompatible mod set!» и строки вида
/// `- Mod 'Stack Refill' (stackrefill) 6.2 requires version 8.0 or later of collective, which is missing!`.
fn fabric_resolution(lines: &[&str], idx: &Index, found: &mut Found) {
    for line in lines {
        let text = message(line).trim_start().trim_start_matches(['-', ' ', '\t']);
        let Some(rest) = text.strip_prefix("Mod '") else { continue };
        let Some(requester) = rest
            .find("' (")
            .and_then(|i| rest[i + 3..].split(')').next())
            .and_then(|id| idx.by_id(id))
        else {
            continue;
        };
        if let Some(i) = text.find(", which is missing") {
            let Some(req_at) = text.find(" requires ") else { continue };
            let what = &text[req_at + " requires ".len()..i];
            let dep = match last_parens(what) {
                Some(id) => id,
                None => what.rsplit(' ').next().unwrap_or("").trim_matches('\''),
            };
            if !dep.is_empty() {
                found.missing(dep, requester);
            }
        } else if text.contains("but only the wrong version is present") || text.contains(" is incompatible with ") {
            let head = text.split(", but").next().unwrap_or(text);
            let dep = last_parens(head).unwrap_or("").to_string();
            if dep.is_empty() || idx.by_id(&dep).is_some_and(|m| m.file == requester.file) {
                continue;
            }
            found.suspect(requester, TrialReason::Incompatible { dependency: dep }, true);
        }
    }
}

/// Загрузчик прямо назвал мод: точка входа Fabric, создание мода у Forge.
fn named_failures(lines: &[&str], idx: &Index, found: &mut Found) {
    for line in lines {
        let id = quoted_after(line, "provided by ")
            .or_else(|| after(line, "Failed to create mod instance. ModID: ").map(ident))
            .or_else(|| line.find(" has failed to load correctly").and_then(|i| last_parens(&line[..i])));
        if let Some(m) = id.and_then(|id| idx.by_id(id)) {
            found.suspect(m, TrialReason::FailedToLoad, true);
        }
    }
}

/// Не применился mixin мода. Только ошибки: предупреждения mixin обычны.
fn mixin_failures(lines: &[&str], idx: &Index, found: &mut Found) {
    const MARKERS: &[&str] = &[
        "Mixin apply for mod ",
        "Critical injection failure",
        "InvalidInjectionException",
        "MixinApplyError",
        "MixinTransformerError",
        "FAILED during APPLY",
        "InvalidMixinException",
    ];
    for (i, line) in lines.iter().enumerate() {
        if line.contains("/WARN]") || !MARKERS.iter().any(|m| line.contains(m)) {
            continue;
        }
        let id = after(line, "Mixin apply for mod ").map(ident).or_else(|| {
            lines[i..].iter().take(4).find_map(|l| after(l, " from mod ").map(ident))
        });
        if let Some(m) = id.and_then(|id| idx.by_id(id)) {
            found.suspect(m, TrialReason::MixinFailed, true);
        }
    }
}

/// Догадка: первый мод в стеке первопричины. Отчёт о падении надёжнее лога.
fn guess_from_stack(texts: &[&str], idx: &Index, found: &mut Found) {
    let report = texts.iter().find(|t| t.contains("---- Minecraft Crash Report ----"));
    let block: Vec<&str> = match report {
        Some(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.iter().position(|l| l.starts_with("Description:")).unwrap_or(0);
            lines[start..]
                .iter()
                .take_while(|l| !l.contains("A detailed walkthrough of the error"))
                .take(400)
                .copied()
                .collect()
        }
        None => {
            // Последнее исключение в логе: заголовок, за которым идёт стек.
            let lines: Vec<&str> = texts.iter().flat_map(|t| t.lines()).collect();
            let from = lines.len().saturating_sub(1500);
            let Some(head) = (from..lines.len().saturating_sub(1))
                .rev()
                .find(|&i| !is_stack_line(lines[i]) && frame(lines[i + 1]).is_some())
            else {
                return;
            };
            lines[head..].iter().take_while(|l| !l.is_empty()).take(400).copied().collect()
        }
    };
    // Стек делится на «Caused by»; первопричина — последняя, с неё и начинаем.
    let mut segments: Vec<Vec<&str>> = vec![Vec::new()];
    for line in &block {
        if message(line).trim_start().starts_with("Caused by:") {
            segments.push(Vec::new());
        }
        segments.last_mut().expect("не пусто").push(line);
    }
    for segment in segments.iter().rev() {
        if let Some(m) = segment.iter().find_map(|l| frame(l).and_then(|f| frame_mod(f, idx))) {
            found.suspect(m, TrialReason::Crashed, false);
            return;
        }
    }
}

/// Главная ошибка для человека: описание из отчёта о падении или последняя
/// ошибка в логе.
fn problem(texts: &[&str]) -> Option<String> {
    let short = |s: &str| {
        let s = s.trim();
        if s.chars().count() > 300 { format!("{}…", s.chars().take(300).collect::<String>()) } else { s.to_string() }
    };
    for text in texts {
        let mut lines = text.lines();
        if let Some(desc) = lines.by_ref().find_map(|l| l.strip_prefix("Description: ")) {
            let cause = lines.find(|l| !l.trim().is_empty()).unwrap_or("");
            return Some(short(&format!("{desc}: {cause}")));
        }
    }
    // Последние строки, от важного к общему: фатальная ошибка, ошибка главного
    // потока или потока сервера (а не фоновой проверки обновлений), любая ошибка.
    let lines: Vec<&str> = texts.iter().flat_map(|t| t.lines()).collect();
    let tail: Vec<&str> = lines.iter().rev().take(1500).filter(|l| !is_stack_line(l)).copied().collect();
    let rules: [&dyn Fn(&str) -> bool; 3] = [
        &|l| l.contains("/FATAL]"),
        &|l| l.contains("/ERROR]") && (l.contains("[main/") || l.contains("[Server thread/")),
        &|l| l.contains("/ERROR]") || l.contains("Exception:") || l.contains("Error:"),
    ];
    rules.iter().find_map(|rule| tail.iter().find(|l| rule(l))).map(|l| short(message(l)))
}

// ---- файлы ----

/// Переносит мод из `mods` в `mods-disabled` (старая копия там заменяется).
pub async fn disable(game_dir: &Path, mods_dir: &Path, file: &str) -> std::io::Result<()> {
    let off = game_dir.join(DISABLED_DIR);
    tokio::fs::create_dir_all(&off).await?;
    let target = off.join(file);
    if target.exists() {
        tokio::fs::remove_file(&target).await?;
    }
    crate::fsx::rename_with_retry(&mods_dir.join(file), &target).await
}

/// Текст файла, если он изменён не раньше `since` (лог именно этого запуска).
pub fn read_since(path: &Path, since: SystemTime) -> Option<String> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    if modified < since {
        return None;
    }
    std::fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Самый свежий отчёт о падении, появившийся не раньше `since`.
pub fn crash_report_since(dir: &Path, since: SystemTime) -> Option<String> {
    let newest = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .filter(|(t, p)| *t >= since && p.extension().is_some_and(|x| x == "txt"))
        .max_by_key(|(t, _)| *t)?;
    read_since(&newest.1, since)
}

/// Id всех модов: чтобы не добавлять то, что уже есть.
pub fn all_ids(mods: &[ModFile]) -> HashSet<String> {
    mods.iter().flat_map(|m| m.mod_ids.iter().map(|id| id.to_ascii_lowercase())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(file: &str, ids: &[&str]) -> ModFile {
        ModFile { file: file.into(), title: file.trim_end_matches(".jar").into(), mod_ids: ids.iter().map(|s| s.to_string()).collect() }
    }

    fn sample_mods() -> Vec<ModFile> {
        vec![
            m("ScalableLux-0.2.0+neoforge.cd0897f-all.jar", &["scalablelux"]),
            m("e4mc-neoforge-6.2.3.jar", &["e4mc"]),
            m("cupboard-26.1-3.0.jar", &["cupboard"]),
            m("openpartiesandclaims-neoforge.jar", &["openpartiesandclaims"]),
            m("neruina-3.0.jar", &["neruina"]),
            m("servercore-1.5.jar", &["servercore"]),
            m("stackrefill-26.3.0-6.2.jar", &["stackrefill"]),
            m("zoomify-2.17.1.jar", &["zoomify"]),
            m("sodium-extra-0.6.jar", &["sodium-extra"]),
            m("examplemod-1.0.jar", &["examplemod"]),
        ]
    }

    /// Настоящий вывод NeoForge 26.1.2 (BMC6 + ScalableLux): сервер запустился,
    /// но ScalableLux полез в клиентский код. Предупреждение mixin про
    /// openpartiesandclaims — обычный шум, его трогать нельзя.
    #[test]
    fn scalablelux_found_after_successful_start() {
        let log = include_str!("../testdata/trial/neoforge-scalablelux-console.log");
        let d = diagnose(&[log], &sample_mods(), true);
        assert_eq!(
            d.suspects,
            vec![Suspect { file: "ScalableLux-0.2.0+neoforge.cd0897f-all.jar".into(), reason: TrialReason::ClientOnly, sure: true }]
        );
        assert!(d.missing.is_empty());
        assert_eq!(d.problem, None);
    }

    /// Настоящий отчёт о падении (BMC6, e4mc на сервере): мод по стеку, догадка.
    #[test]
    fn e4mc_guessed_from_crash_report() {
        let report = include_str!("../testdata/trial/neoforge-e4mc-crash.txt");
        let d = diagnose(&[report], &sample_mods(), false);
        assert_eq!(d.suspects, vec![Suspect { file: "e4mc-neoforge-6.2.3.jar".into(), reason: TrialReason::Crashed, sure: false }]);
        assert!(d.problem.unwrap().starts_with("Exception in server tick loop: java.lang.NoSuchMethodError"));
    }

    /// Формат отчёта NeoForge/Forge о моде, который не загрузился.
    #[test]
    fn forge_loading_issue_by_mod_file() {
        let report = "---- Minecraft Crash Report ----\n\
Description: Mod loading error has occurred\n\
\n\
java.lang.Exception: Mod Loading has failed\n\
\tat net.neoforged.fml.CrashReportCallables.lambda$getHeader$0(CrashReportCallables.java:58) ~[loader.jar:?]\n\
\n\
-- Mod loading issue for: examplemod --\n\
Details:\n\
\tCaused by 0: java.lang.reflect.InvocationTargetException\n\
\tMod File: /C:/Users/x/server/mods/examplemod-1.0.jar\n\
\tFailure message: Example Mod (examplemod) has failed to load correctly\n\
\t\tjava.lang.RuntimeException: Attempted to load class net/minecraft/client/gui/screens/Screen for invalid dist DEDICATED_SERVER\n\
\tMod Version: 1.0\n\
-- System Details --\n";
        let d = diagnose(&[report], &sample_mods(), false);
        assert_eq!(d.suspects, vec![Suspect { file: "examplemod-1.0.jar".into(), reason: TrialReason::ClientOnly, sure: true }]);
    }

    #[test]
    fn forge_missing_and_wrong_dependencies() {
        let log = "[main/ERROR] [net.neoforged.fml.loading.ModSorter/LOADING]: Missing or unsupported mandatory dependencies:\n\
\tMod ID: 'sodium', Requested by: 'sodium-extra', Expected range: '[0.6,)', Actual version: '[MISSING]'\n\
\tMod ID: 'cloth_config', Requested by: 'zoomify', Expected range: '[15,)', Actual version: '13.0.1'\n";
        let d = diagnose(&[log], &sample_mods(), false);
        assert_eq!(d.missing, vec![Missing { dependency: "sodium".into(), required_by: "sodium-extra-0.6.jar".into() }]);
        assert_eq!(
            d.suspects,
            vec![Suspect {
                file: "zoomify-2.17.1.jar".into(),
                reason: TrialReason::Incompatible { dependency: "cloth_config".into() },
                sure: true
            }]
        );
    }

    #[test]
    fn fabric_missing_dependencies() {
        let log = "[main/ERROR]: Incompatible mods found!\n\
net.fabricmc.loader.impl.FormattedException: Mod resolution encountered an incompatible mod set!\n\
A potential solution has been determined, this may resolve your problem:\n\
\t - Install collective, version 8.0 or later.\n\
More details:\n\
\t - Mod 'Stack Refill' (stackrefill) 6.2 requires version 8.0 or later of collective, which is missing!\n\
\t - Mod 'Zoomify' (zoomify) 2.17.1 requires any version of mod 'YetAnotherConfigLib' (yet_another_config_lib_v3), which is missing!\n";
        let d = diagnose(&[log], &sample_mods(), false);
        assert_eq!(
            d.missing,
            vec![
                Missing { dependency: "collective".into(), required_by: "stackrefill-26.3.0-6.2.jar".into() },
                Missing { dependency: "yet_another_config_lib_v3".into(), required_by: "zoomify-2.17.1.jar".into() },
            ]
        );
        assert!(d.suspects.is_empty());
    }

    #[test]
    fn fabric_client_class_and_entrypoint() {
        let log = "[main/ERROR]: Could not execute entrypoint stage 'main' due to errors, provided by 'zoomify' at 'dev.isxander.zoomify.Zoomify'!\n\
java.lang.RuntimeException: Cannot load class net.minecraft.client.Minecraft in environment type SERVER\n\
\tat net.fabricmc.loader.impl.launch.knot.KnotClassDelegate.tryLoadClass(KnotClassDelegate.java:330) ~[fabric-loader-0.20.1.jar:?]\n\
\tat com.example.Thing.init(Thing.java:10) ~[examplemod-1.0.jar:?]\n";
        let d = diagnose(&[log], &sample_mods(), false);
        assert_eq!(
            d.suspects,
            vec![
                Suspect { file: "examplemod-1.0.jar".into(), reason: TrialReason::ClientOnly, sure: true },
                Suspect { file: "zoomify-2.17.1.jar".into(), reason: TrialReason::FailedToLoad, sure: true },
            ]
        );
    }

    #[test]
    fn mixin_failure_names_mod() {
        let log = "[main/ERROR] [mixin/]: Mixin apply for mod cupboard failed cupboard.mixins.json:EntityLoadMixin from mod cupboard -> net.minecraft.world.entity.Entity: org.spongepowered.asm.mixin.injection.throwables.InvalidInjectionException\n\
[main/WARN] [mixin/]: @Mixin target net.minecraft.client.gui.components.AbstractWidget was not found openpartiesandclaims.mixins.json:MixinAbstractWidget from mod openpartiesandclaims\n";
        let d = diagnose(&[log], &sample_mods(), false);
        assert_eq!(d.suspects, vec![Suspect { file: "cupboard-26.1-3.0.jar".into(), reason: TrialReason::MixinFailed, sure: true }]);
    }

    /// Мод из списка mixin в хвосте строки стека (`{… from mod servercore}`) не виноват.
    #[test]
    fn mixin_list_in_frame_is_ignored() {
        let log = "java.lang.IllegalStateException: boom\n\
\tat TRANSFORMER/minecraft@26.1.2/net.minecraft.server.MinecraftServer.runServer(MinecraftServer.java:776) ~[minecraft.jar:?] {neoforge:mixin[APP:servercore.common.mixins.json:MinecraftServerMixin from mod servercore]}\n\
\tat TRANSFORMER/neruina@3.0/com.bawnorton.neruina.Thing.tick(Thing.java:5) ~[neruina-3.0.jar:?] {}\n";
        let d = diagnose(&[log], &sample_mods(), false);
        assert_eq!(d.suspects, vec![Suspect { file: "neruina-3.0.jar".into(), reason: TrialReason::Crashed, sure: false }]);
        assert_eq!(d.problem.as_deref(), Some("java.lang.IllegalStateException: boom"));
    }

    #[test]
    fn nothing_found_in_clean_failure() {
        let log = "[Server thread/ERROR] [minecraft/DedicatedServer]: **** FAILED TO BIND TO PORT!\n";
        let d = diagnose(&[log], &sample_mods(), false);
        assert!(d.suspects.is_empty() && d.missing.is_empty());
        assert_eq!(d.problem.as_deref(), Some("**** FAILED TO BIND TO PORT!"));
    }

    #[test]
    fn decodes_mod_file_paths() {
        assert_eq!(percent_decode("ScalableLux-0.2.0%2Bneoforge.jar"), "ScalableLux-0.2.0+neoforge.jar");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%Жx%4"), "%Жx%4");
    }
}

/// Полные логи настоящих запусков: рабочий сервер BMC6 в Hearth (виноватых быть
/// не должно) и, если задан `HEARTH_TRIAL_LOG`, лог с лишними модами.
/// `cargo test --lib real_logs -- --ignored --nocapture`
#[cfg(test)]
mod live {
    use super::*;

    #[test]
    #[ignore]
    fn real_logs() {
        let local = std::env::var("LOCALAPPDATA").expect("LOCALAPPDATA");
        let server = Path::new(&local).join("Hearth/servers/bmc6-server-e8509b/server");
        let mods = scan_mods(&server.join("mods"));
        println!("модов на сервере: {}", mods.len());
        for name in ["logs/latest.log", "logs/debug.log"] {
            let text = String::from_utf8_lossy(&std::fs::read(server.join(name)).unwrap()).into_owned();
            let d = diagnose(&[&text], &mods, true);
            println!("{name}: {} строк, подозреваемые {:?}", text.lines().count(), d.suspects);
            assert!(d.suspects.is_empty(), "ложные виноватые в {name}");
        }
        if let Ok(path) = std::env::var("HEARTH_TRIAL_LOG") {
            let dir = Path::new(&path).parent().unwrap().join("mods");
            let mods = scan_mods(&dir);
            let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
            let d = diagnose(&[&text], &mods, true);
            println!("{path}: {:?}", d.suspects);
            let d = diagnose(&[&text], &mods, false);
            println!("как будто упал: {:?} / {:?} / {:?}", d.suspects, d.missing, d.problem);
        }
    }
}
