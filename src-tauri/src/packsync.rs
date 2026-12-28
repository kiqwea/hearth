//! Сверка модов сервера со сборкой Hearth Launcher, из которой он сделан.
//!
//! Моды обновляют и в лаунчере, и на сервере, и легко сделать это только с одной
//! стороны: версии разойдутся, и сервер никого не пустит. Здесь видно, что
//! разошлось, и файлы сервера приводятся к сборке. Сборка — главная: с ней
//! играет владелец. Она только читается.
//!
//! Один и тот же мод узнаётся по id из метаданных jar, а у библиотек без
//! метаданных — по началу имени файла. Список модов сборки на момент создания
//! сервера (и каждой сверки) лежит в `servers/<id>/launcher-mods.json`: по нему
//! видно, что в сборку добавили и что из неё убрали.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use ts_rs::TS;

use crate::backups::BackupInfo;
use crate::error::{Error, Result};
use crate::fsx;
use crate::jarmeta::{self, DepSide, JarDep};
use crate::servers::ServerMeta;

const BASELINE_FILE: &str = "launcher-mods.json";

/// Мод, версии которого на сервере и в сборке разные.
#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PackChange {
    pub title: String,
    /// Файл на сервере.
    pub server_file: String,
    /// Файл в сборке.
    pub instance_file: String,
    pub server_version: Option<String>,
    pub instance_version: Option<String>,
    /// На сервере версия новее: «как в сборке» её понизит.
    pub server_newer: bool,
}

#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PackMod {
    pub title: String,
    pub file: String,
}

/// Чем сервер отличается от сборки.
#[derive(Serialize, Clone, Debug, Default, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PackDiff {
    /// Название сборки в лаунчере.
    pub instance: String,
    /// Версия игры или загрузчик в сборке другие («Fabric 26.4»): зайти на сервер
    /// с ней нельзя, моды сверять не с чем.
    pub other_game: Option<String>,
    /// Загрузчик в сборке новее серверного: «как в сборке» обновит и его.
    pub loader_version: Option<String>,
    pub changed: Vec<PackChange>,
    /// Добавлены в сборку и нужны серверу.
    pub added: Vec<PackMod>,
    /// Убраны из сборки, а на сервере остались.
    pub removed: Vec<PackMod>,
    /// Есть только на сервере и в сборке не были (файлы): если такой мод нужен
    /// игрокам, его надо поставить и в сборку.
    pub only_server: Vec<String>,
}

impl PackDiff {
    /// Есть ли что приводить к сборке.
    pub fn has_changes(&self) -> bool {
        self.loader_version.is_some() || !self.changed.is_empty() || !self.added.is_empty() || !self.removed.is_empty()
    }

    /// Мешает ли разница зайти на сервер.
    pub fn blocks_players(&self) -> bool {
        self.other_game.is_some() || !self.changed.is_empty() || !self.added.is_empty() || !self.removed.is_empty()
    }
}

/// Что сделано при сверке.
#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PackSyncResult {
    pub meta: ServerMeta,
    /// Копия мира до сверки.
    pub backup: Option<BackupInfo>,
    pub updated: u32,
    pub added: u32,
    pub removed: u32,
}

/// Jar в папке модов.
#[derive(Clone, Debug, PartialEq)]
pub struct PackJar {
    pub file: String,
    pub title: String,
    pub version: Option<String>,
    size: u64,
    /// Id модов в нижнем регистре. Пусто — у библиотек без метаданных.
    ids: Vec<String>,
    deps: Vec<JarDep>,
}

impl PackJar {
    /// По чему узнаём мод: его id, а если их нет — начало имени файла без версии.
    pub fn keys(&self) -> Vec<String> {
        if self.ids.is_empty() { vec![format!("file:{}", name_stem(&self.file))] } else { self.ids.clone() }
    }

    pub fn same_mod(&self, other: &PackJar) -> bool {
        let keys = other.keys();
        self.keys().iter().any(|k| keys.contains(k))
    }
}

/// `kotlinforforge-6.5.0-all.jar` → `kotlinforforge`.
fn name_stem(file: &str) -> String {
    let lower = file.to_lowercase();
    let parts = lower.trim_end_matches(".jar").split(['-', '_', '+', ' ']);
    let is_version = |p: &str| p.trim_start_matches(['v', 'V']).starts_with(|c: char| c.is_ascii_digit());
    let stem: Vec<&str> = parts.take_while(|p| !is_version(p)).collect();
    if stem.is_empty() { lower } else { stem.join("-") }
}

/// Все jar папки с метаданными. Читает файлы: звать из `spawn_blocking`.
pub fn scan(dir: &Path) -> Vec<PackJar> {
    let mut jars: Vec<PackJar> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            if !file.to_ascii_lowercase().ends_with(".jar") {
                return None;
            }
            let jar = jarmeta::read(&e.path());
            Some(PackJar {
                title: jar.name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| file[..file.len() - 4].to_string()),
                version: jar.version,
                size: meta.len(),
                ids: jar.mod_ids.iter().map(|id| id.to_lowercase()).collect(),
                deps: jar.deps,
                file,
            })
        })
        .collect();
    jars.sort_by_key(|j| j.file.to_lowercase());
    jars
}

/// Одинаковы ли файлы. Содержимое читается, только если совпал размер, а имя — нет.
fn same_file(a: (&Path, &PackJar), b: (&Path, &PackJar)) -> bool {
    if a.1.size != b.1.size {
        return false;
    }
    if a.1.file == b.1.file {
        return true;
    }
    match (std::fs::read(a.0.join(&a.1.file)), std::fs::read(b.0.join(&b.1.file))) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Числа версии по порядку: `26.1.2-1.7.0` → [26, 1, 2, 1, 7, 0].
fn numbers(version: &str) -> Vec<u64> {
    version.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect()
}

fn is_newer(a: &PackJar, b: &PackJar) -> bool {
    match (&a.version, &b.version) {
        (Some(x), Some(y)) if x != y => numbers(x) > numbers(y),
        _ => numbers(&a.file) > numbers(&b.file),
    }
}

/// Что разошлось. Добавленные моды здесь — кандидаты: серверу ли они, решает `modsort`.
pub struct RawDiff {
    pub changed: Vec<PackChange>,
    /// Зависимости обновлённых модов, которых на сервере нет: нужны точно.
    pub required: Vec<PackMod>,
    /// Новые в сборке с прошлой сверки.
    pub new: Vec<PackMod>,
    pub removed: Vec<PackMod>,
    pub only_server: Vec<String>,
}

/// `skip` — файлы сервера, которыми управляет сам Hearth (защита ников, скины).
/// `baseline` — ключи модов сборки при прошлой сверке; `None` — неизвестны.
pub fn compare(
    server: (&Path, &[PackJar]),
    instance: (&Path, &[PackJar]),
    baseline: Option<&BTreeSet<String>>,
    skip: &[&str],
) -> RawDiff {
    let pack_mod = |j: &PackJar| PackMod { title: j.title.clone(), file: j.file.clone() };
    let mut out = RawDiff { changed: vec![], required: vec![], new: vec![], removed: vec![], only_server: vec![] };
    let mut incoming: Vec<&PackJar> = Vec::new();
    for jar in server.1.iter().filter(|j| !skip.contains(&j.file.as_str())) {
        match instance.1.iter().find(|i| i.same_mod(jar)) {
            Some(i) => {
                if !same_file((server.0, jar), (instance.0, i)) {
                    incoming.push(i);
                    out.changed.push(PackChange {
                        title: i.title.clone(),
                        server_file: jar.file.clone(),
                        instance_file: i.file.clone(),
                        server_version: jar.version.clone(),
                        instance_version: i.version.clone(),
                        server_newer: is_newer(jar, i),
                    });
                }
            }
            None if baseline.is_some_and(|b| jar.keys().iter().any(|k| b.contains(k))) => out.removed.push(pack_mod(jar)),
            None => out.only_server.push(jar.file.clone()),
        }
    }

    // Обновлённому моду может понадобиться библиотека, которой на сервере ещё нет.
    let on_server = |j: &PackJar| server.1.iter().any(|s| s.same_mod(j));
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some(jar) = incoming.pop() {
        for dep in jar.deps.iter().filter(|d| d.side != DepSide::Client) {
            let id = dep.mod_id.to_lowercase();
            let Some(source) = instance.1.iter().find(|i| i.ids.contains(&id)) else { continue };
            if !on_server(source) && seen.insert(&source.file) {
                out.required.push(pack_mod(source));
                incoming.push(source);
            }
        }
    }
    if let Some(baseline) = baseline {
        out.new = instance
            .1
            .iter()
            .filter(|i| !on_server(i) && !seen.contains(i.file.as_str()) && !i.keys().iter().any(|k| baseline.contains(k)))
            .map(pack_mod)
            .collect();
    }
    out
}

/// Ключи модов сборки при прошлой сверке.
pub fn read_baseline(server_root: &Path) -> Option<BTreeSet<String>> {
    let text = std::fs::read_to_string(server_root.join(BASELINE_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

pub async fn write_baseline(server_root: &Path, instance: &[PackJar]) -> Result<()> {
    let keys: BTreeSet<String> = instance.iter().flat_map(PackJar::keys).collect();
    let data = serde_json::to_vec_pretty(&keys).expect("keys serialize");
    fsx::write_atomic(&server_root.join(BASELINE_FILE), &data).await?;
    Ok(())
}

/// Меняет файлы в папке модов сервера: `remove` убирает, `add` копирует из
/// `source`. Сначала всё копируется рядом (`staging`), потом меняется разом;
/// если что-то пошло не так, папка модов остаётся прежней.
pub fn swap_mods(mods_dir: &Path, source: &Path, staging: &Path, remove: &[String], add: &[String]) -> Result<()> {
    if staging.exists() {
        std::fs::remove_dir_all(staging)?;
    }
    let (fresh, old) = (staging.join("new"), staging.join("old"));
    let result = (|| -> Result<()> {
        std::fs::create_dir_all(&fresh)?;
        std::fs::create_dir_all(&old)?;
        std::fs::create_dir_all(mods_dir)?;
        for file in add {
            std::fs::copy(source.join(file), fresh.join(file))?;
        }
        let mut plan: Vec<(PathBuf, PathBuf)> = remove.iter().map(|f| (mods_dir.join(f), old.join(f))).collect();
        plan.extend(add.iter().map(|f| (fresh.join(f), mods_dir.join(f))));
        let mut done: Vec<&(PathBuf, PathBuf)> = Vec::new();
        for step in &plan {
            if let Err(e) = fsx::rename_with_retry_sync(&step.0, &step.1) {
                for (from, to) in done.into_iter().rev() {
                    if let Err(e) = fsx::rename_with_retry_sync(to, from) {
                        tracing::error!("Не удалось вернуть мод {}: {e}", from.display());
                    }
                }
                return Err(Error::other(format!("Не удалось заменить моды, всё осталось как было: {e}")));
            }
            done.push(step);
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(staging);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jarmeta::tests::make_jar;

    fn jar(dir: &Path, file: &str, id: &str, version: &str, deps: &[&str]) {
        std::fs::create_dir_all(dir).unwrap();
        let deps: Vec<String> = deps.iter().map(|d| format!("\"{d}\":\"*\"")).collect();
        let json = format!(r#"{{"id":"{id}","name":"{id}","version":"{version}","depends":{{{}}}}}"#, deps.join(","));
        make_jar(&dir.join(file), &[("fabric.mod.json", &json)]);
    }

    fn files(list: &[PackMod]) -> Vec<&str> {
        list.iter().map(|m| m.file.as_str()).collect()
    }

    #[test]
    fn stems() {
        assert_eq!(name_stem("kotlinforforge-6.5.0-all.jar"), "kotlinforforge");
        assert_eq!(name_stem("EnderZoology-v26.1.0-mc26.1.x.jar"), "enderzoology");
        assert_eq!(name_stem("1.2.jar"), "1.2.jar");
    }

    #[test]
    fn finds_every_kind_of_difference() {
        let root = tempfile::tempdir().unwrap();
        let (s, i) = (root.path().join("server"), root.path().join("instance"));
        // Одинаковый; старее на сервере; новее на сервере; убран из сборки; только на сервере; свой мод Hearth.
        for dir in [&s, &i] {
            jar(dir, "same.jar", "same", "1.0", &[]);
        }
        jar(&s, "a-1.9.jar", "a", "1.9", &[]);
        jar(&i, "a-1.10.jar", "a", "1.10", &["newlib", "same"]);
        jar(&s, "b-3.jar", "b", "3", &[]);
        jar(&i, "b-2.jar", "b", "2", &[]);
        jar(&s, "gone.jar", "gone", "1", &[]);
        jar(&s, "chunky.jar", "chunky", "1", &[]);
        jar(&s, "skins-1.jar", "skins", "1", &[]);
        jar(&i, "skins-2.jar", "skins", "2", &[]);
        // Библиотеки без метаданных узнаются по имени.
        make_jar(&s.join("lib-1.0.jar"), &[("x", "1")]);
        make_jar(&i.join("lib-1.1.jar"), &[("x", "22")]);
        // Новое в сборке: библиотека обновлённого мода, её зависимость и просто новый мод.
        jar(&i, "newlib.jar", "newlib", "1", &["deeplib"]);
        jar(&i, "deeplib.jar", "deeplib", "1", &[]);
        jar(&i, "fresh.jar", "fresh", "1", &[]);
        jar(&i, "client.jar", "client", "1", &[]);

        let (sj, ij) = (scan(&s), scan(&i));
        let baseline: BTreeSet<String> = ["same", "a", "b", "gone", "client", "file:lib"].map(String::from).into();
        let d = compare((&s, &sj), (&i, &ij), Some(&baseline), &["skins-1.jar"]);
        let changed: Vec<_> = d.changed.iter().map(|c| (c.server_file.as_str(), c.instance_file.as_str(), c.server_newer)).collect();
        assert_eq!(changed, [("a-1.9.jar", "a-1.10.jar", false), ("b-3.jar", "b-2.jar", true), ("lib-1.0.jar", "lib-1.1.jar", false)]);
        assert_eq!(files(&d.required), ["newlib.jar", "deeplib.jar"]);
        assert_eq!(files(&d.new), ["fresh.jar"], "client был и раньше: его намеренно нет на сервере");
        assert_eq!(files(&d.removed), ["gone.jar"]);
        assert_eq!(d.only_server, ["chunky.jar"]);

        // Прошлый список неизвестен (сервер сделан старой версией Hearth): новое и убранное не угадываем.
        let d = compare((&s, &sj), (&i, &ij), None, &[]);
        assert!(d.new.is_empty() && d.removed.is_empty());
        assert_eq!(d.changed.len(), 4);
    }

    #[test]
    fn same_content_under_other_name_is_not_a_change() {
        let root = tempfile::tempdir().unwrap();
        let (s, i) = (root.path().join("server"), root.path().join("instance"));
        jar(&s, "mod.jar", "m", "1", &[]);
        std::fs::create_dir_all(&i).unwrap();
        std::fs::copy(s.join("mod.jar"), i.join("mod (1).jar")).unwrap();
        assert!(compare((&s, &scan(&s)), (&i, &scan(&i)), None, &[]).changed.is_empty());
    }

    #[test]
    fn swap_replaces_or_leaves_as_is() {
        let root = tempfile::tempdir().unwrap();
        let (mods, src, tmp) = (root.path().join("mods"), root.path().join("src"), root.path().join("tmp"));
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(mods.join("a-1.jar"), "1").unwrap();
        std::fs::write(mods.join("same-name.jar"), "old").unwrap();
        std::fs::write(src.join("a-2.jar"), "2").unwrap();
        std::fs::write(src.join("same-name.jar"), "new").unwrap();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let list = || {
            let mut l: Vec<String> = std::fs::read_dir(&mods).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            l.sort();
            l
        };

        // Одного из файлов в сборке уже нет: ничего не меняется.
        assert!(swap_mods(&mods, &src, &tmp, &s(&["a-1.jar"]), &s(&["a-2.jar", "missing.jar"])).is_err());
        assert_eq!(list(), ["a-1.jar", "same-name.jar"]);
        // Старого файла нет: уже сделанное откатывается.
        assert!(swap_mods(&mods, &src, &tmp, &s(&["a-1.jar", "missing.jar"]), &s(&["a-2.jar"])).is_err());
        assert_eq!(list(), ["a-1.jar", "same-name.jar"]);

        swap_mods(&mods, &src, &tmp, &s(&["a-1.jar", "same-name.jar"]), &s(&["a-2.jar", "same-name.jar"])).unwrap();
        assert_eq!(list(), ["a-2.jar", "same-name.jar"]);
        assert_eq!(std::fs::read_to_string(mods.join("same-name.jar")).unwrap(), "new");
        assert!(!tmp.exists());
    }

    /// Настоящий сервер владельца и его сборка: только чтение.
    /// `HEARTH_SYNC_SERVER=<папка сервера>`, `HEARTH_SYNC_INSTANCE=<папка сборки>`.
    #[test]
    #[ignore]
    fn live_diff() {
        let server = PathBuf::from(std::env::var("HEARTH_SYNC_SERVER").unwrap()).join("server").join("mods");
        let instance = PathBuf::from(std::env::var("HEARTH_SYNC_INSTANCE").unwrap()).join("mods");
        let started = std::time::Instant::now();
        let (sj, ij) = (scan(&server), scan(&instance));
        let d = compare((&server, &sj), (&instance, &ij), None, &[]);
        println!("{} и {} модов за {:?}", sj.len(), ij.len(), started.elapsed());
        for c in &d.changed {
            println!("{}: {:?} → {:?} новее на сервере: {}", c.title, c.server_version, c.instance_version, c.server_newer);
        }
        println!("Разных {}, нужны {:?}, только на сервере {:?}", d.changed.len(), files(&d.required), d.only_server);
    }
}
