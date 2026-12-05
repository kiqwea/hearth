//! Раскладка модов игрока: что ставить на сервер, а что оставить только у игрока.
//!
//! Источники, по порядку доверия:
//! 1. встроенный список известных клиентских модов (на Modrinth их иногда помечают неверно);
//! 2. Modrinth: стороны проекта (`client_side`/`server_side` = `unsupported`) и
//!    `environment` версии файла (находится по sha1);
//! 3. метаданные самого jar ([`crate::jarmeta`]);
//! 4. ничего не известно — мод идёт на сервер «не уверен»: его проверит пробный запуск.
//!
//! Потом учитываются зависимости: всё, что нужно моду на сервере, тоже идёт на сервер,
//! а неопознанный мод, которому нужен клиентский мод, сам считается клиентским.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::Result;
use crate::jarmeta::{self, DepSide, JarMeta};
use crate::launcher::IndexEntry;
use crate::modrinth;
use crate::net::Http;

/// Куда мод.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Place {
    /// На сервер и игрокам: без него к серверу не подключиться.
    Everyone,
    /// Только на сервер: игрокам не нужен (но и не мешает).
    ServerOnly,
    /// Только у игрока: на сервере не нужен или ломает его.
    PlayerOnly,
}

impl Place {
    pub fn on_server(self) -> bool {
        self != Place::PlayerOnly
    }
}

/// Почему мод попал туда, куда попал (для подписи в интерфейсе).
#[derive(Serialize, Clone, Debug, PartialEq, Eq, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export)]
pub enum Reason {
    /// Так помечен на Modrinth.
    Modrinth,
    /// Так написано в самом моде.
    ModFile,
    /// Известный клиентский мод.
    KnownClientMod,
    /// Нужен другому моду, который идёт на сервер.
    RequiredBy { title: String },
    /// Требует клиентский мод.
    NeedsClientMod { title: String },
    /// Данных нет.
    Unknown,
}

#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SortedMod {
    /// Имя файла в `mods`.
    pub file: String,
    pub title: String,
    pub icon_url: Option<String>,
    /// Проект Modrinth, если файл оттуда.
    pub project_id: Option<String>,
    /// Id модов из метаданных jar (по ним пробный запуск находит виноватого).
    pub mod_ids: Vec<String>,
    pub place: Place,
    /// `false` — догадка: стоит проверить глазами или пробным запуском.
    pub sure: bool,
    pub reason: Reason,
    #[ts(type = "number")]
    pub size_bytes: u64,
}

#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ModSort {
    pub mods: Vec<SortedMod>,
    /// Удалось ли спросить Modrinth (без него раскладка только по самим файлам).
    pub online: bool,
}

/// Известные клиентские моды (id из метаданных jar). Сюда — только моды, которым
/// на сервере точно нечего делать; библиотеки и «работает везде» сюда не кладём.
const KNOWN_CLIENT: &[&str] = &[
    // графика и производительность клиента
    "sodium", "iris", "embeddium", "oculus", "rubidium", "immediatelyfast", "entityculling",
    "continuity", "dynamic_fps", "dynamicfps", "fpsreducer", "gpumemleakfix", "betterbiomeblend",
    // карты
    "xaerominimap", "xaeroworldmap", "xaeroplus",
    // интерфейс
    "modmenu", "catalogue", "configured", "controlling", "mousetweaks", "betterf3", "zoomify",
    "toastcontrol", "bettermodsbutton", "chat_heads", "darktitlebar", "clientsort", "clientcrafting",
    // звук и анимации
    "ambientsounds", "sound_physics_remastered", "biomemusic", "melody", "notenoughanimations",
    "skinlayers3d", "farsight_view",
];

/// Что известно о файле до раскладки.
#[derive(Clone, Debug, Default)]
pub(crate) struct Facts {
    pub file: String,
    pub size: u64,
    pub title: String,
    pub icon_url: Option<String>,
    pub project_id: Option<String>,
    pub modrinth: Option<ModrinthFacts>,
    pub jar: JarMeta,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ModrinthFacts {
    /// `environment` версии файла; пусто, если файл не опознан по sha1.
    pub environment: String,
    pub client_side: String,
    pub server_side: String,
    /// Обязательные зависимости версии (id проектов).
    pub deps: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Decision {
    place: Place,
    sure: bool,
    reason: Reason,
}

fn decided(place: Place, sure: bool, reason: Reason) -> Decision {
    Decision { place, sure, reason }
}

/// Решение по самому моду, без учёта зависимостей.
fn own_place(f: &Facts) -> Decision {
    use Place::*;
    if f.jar.mod_ids.iter().any(|id| KNOWN_CLIENT.contains(&id.as_str())) {
        return decided(PlayerOnly, true, Reason::KnownClientMod);
    }
    if let Some(m) = &f.modrinth {
        if m.server_side == "unsupported" {
            return decided(PlayerOnly, true, Reason::Modrinth);
        }
        if m.client_side == "unsupported" {
            return decided(ServerOnly, true, Reason::Modrinth);
        }
        let by_env = match m.environment.as_str() {
            "client_only" | "client_only_server_optional" | "singleplayer_only" => Some(PlayerOnly),
            "server_only" | "dedicated_server_only" => Some(ServerOnly),
            "client_and_server" | "server_only_client_optional" | "client_or_server" | "client_or_server_prefers_both" => {
                Some(Everyone)
            }
            _ => None,
        };
        if let Some(place) = by_env {
            return decided(place, true, Reason::Modrinth);
        }
        let works = |side: &str| side == "required" || side == "optional";
        if works(&m.client_side) && works(&m.server_side) {
            return decided(Everyone, true, Reason::Modrinth);
        }
    }
    let jar = &f.jar;
    match jar.fabric_environment.as_deref() {
        Some("client") => return decided(PlayerOnly, true, Reason::ModFile),
        Some("server") => return decided(ServerOnly, true, Reason::ModFile),
        _ => {}
    }
    if jar.client_side_deps {
        return decided(PlayerOnly, true, Reason::ModFile);
    }
    match jar.display_test.as_deref() {
        Some("IGNORE_ALL_VERSION") => return decided(PlayerOnly, false, Reason::ModFile),
        Some("IGNORE_SERVER_VERSION") => return decided(ServerOnly, false, Reason::ModFile),
        _ => {}
    }
    if jar.only_client_mixins {
        return decided(PlayerOnly, false, Reason::ModFile);
    }
    decided(Everyone, false, Reason::Unknown)
}

/// Зависимость между файлами: `to` нужен файлу; `client` — только на стороне клиента.
#[derive(Clone, Copy, Debug)]
struct Edge {
    to: usize,
    client: bool,
}

fn edges(facts: &[Facts]) -> Vec<Vec<Edge>> {
    let mut by_project: HashMap<&str, usize> = HashMap::new();
    let mut by_mod_id: HashMap<&str, usize> = HashMap::new();
    for (i, f) in facts.iter().enumerate() {
        if let Some(p) = &f.project_id {
            by_project.entry(p.as_str()).or_insert(i);
        }
        for id in &f.jar.mod_ids {
            by_mod_id.entry(id.as_str()).or_insert(i);
        }
    }
    facts
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let mut out: Vec<Edge> = Vec::new();
            let mut add = |to: usize, client: bool| {
                if to == i {
                    return;
                }
                match out.iter_mut().find(|e| e.to == to) {
                    // Нужен где-то ещё, кроме клиента — значит, и на сервере.
                    Some(e) => e.client &= client,
                    None => out.push(Edge { to, client }),
                }
            };
            for p in f.modrinth.iter().flat_map(|m| &m.deps) {
                if let Some(&to) = by_project.get(p.as_str()) {
                    add(to, false);
                }
            }
            for d in &f.jar.deps {
                if let Some(&to) = by_mod_id.get(d.mod_id.as_str()) {
                    add(to, d.side == DepSide::Client);
                }
            }
            out
        })
        .collect()
}

/// Всё, что нужно модам на сервере, тоже идёт на сервер (и игрокам: у игрока он уже есть).
fn pull_dependencies(d: &mut [Decision], facts: &[Facts], graph: &[Vec<Edge>]) {
    let mut queue: Vec<usize> = (0..d.len()).filter(|&i| d[i].place.on_server()).collect();
    while let Some(i) = queue.pop() {
        for e in graph[i].iter().filter(|e| !e.client) {
            if d[e.to].place == Place::PlayerOnly {
                d[e.to] = decided(Place::Everyone, d[i].sure, Reason::RequiredBy { title: facts[i].title.clone() });
                queue.push(e.to);
            }
        }
    }
}

/// Неопознанный мод, которому нужен клиентский мод, сам клиентский.
fn follow_client_dependencies(d: &mut [Decision], facts: &[Facts], graph: &[Vec<Edge>]) {
    loop {
        let mut changed = false;
        for i in 0..d.len() {
            if d[i].reason != Reason::Unknown {
                continue;
            }
            if let Some(e) = graph[i].iter().find(|e| d[e.to].place == Place::PlayerOnly) {
                d[i] = decided(Place::PlayerOnly, d[e.to].sure, Reason::NeedsClientMod { title: facts[e.to].title.clone() });
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

fn decide(facts: &[Facts]) -> Vec<Decision> {
    let graph = edges(facts);
    let mut d: Vec<Decision> = facts.iter().map(own_place).collect();
    pull_dependencies(&mut d, facts, &graph);
    follow_client_dependencies(&mut d, facts, &graph);
    // Мод, который только что стал клиентским, может быть нужен серверному.
    pull_dependencies(&mut d, facts, &graph);
    d
}

fn to_sorted(facts: Vec<Facts>, decisions: Vec<Decision>) -> Vec<SortedMod> {
    let mut mods: Vec<SortedMod> = facts
        .into_iter()
        .zip(decisions)
        .map(|(f, d)| SortedMod {
            file: f.file,
            title: f.title,
            icon_url: f.icon_url,
            project_id: f.project_id,
            mod_ids: f.jar.mod_ids,
            place: d.place,
            sure: d.sure,
            reason: d.reason,
            size_bytes: f.size,
        })
        .collect();
    mods.sort_by_key(|m| m.title.to_lowercase());
    mods
}

/// Название по имени файла: `sodium-0.6.jar` → `sodium-0.6`.
fn title_from_file(file: &str) -> String {
    let lower = file.to_ascii_lowercase();
    if lower.ends_with(".jar") { file[..file.len() - 4].to_string() } else { file.to_string() }
}

type Scanned = (String, String, u64, JarMeta);

/// Jar из папки: имя, sha1, размер и метаданные.
async fn scan_folder(mods_dir: &Path) -> Result<Vec<Scanned>> {
    let dir = mods_dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<_> {
        Ok(crate::mods::scan(&dir)?
            .into_iter()
            .map(|(file, sha1, size)| {
                let meta = jarmeta::read(&dir.join(&file));
                (file, sha1, size, meta)
            })
            .collect())
    })
    .await?
}

/// Версии файлов по sha1 и их проекты (вместе с проектами из индекса лаунчера).
async fn lookup(
    http: &Http,
    hashes: &[String],
    index: &HashMap<String, IndexEntry>,
) -> Result<(HashMap<String, modrinth::Version>, HashMap<String, modrinth::Project>)> {
    let versions = modrinth::versions_by_hash(http, hashes).await?;
    let mut ids: Vec<&str> = versions
        .values()
        .map(|v| v.project_id.as_str())
        .chain(index.values().filter_map(|e| e.project_id.as_deref()))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let mut projects = HashMap::new();
    for chunk in ids.chunks(100) {
        for p in modrinth::projects(http, chunk).await? {
            projects.insert(p.id.clone(), p);
        }
    }
    Ok((versions, projects))
}

fn build_facts(
    scanned: Vec<Scanned>,
    index: &HashMap<String, IndexEntry>,
    versions: &HashMap<String, modrinth::Version>,
    projects: &HashMap<String, modrinth::Project>,
) -> Vec<Facts> {
    scanned
        .into_iter()
        .map(|(file, sha1, size, jar)| {
            let entry = index.get(&file);
            let version = versions.get(&sha1);
            let project_id = version.map(|v| v.project_id.clone()).or_else(|| entry.and_then(|e| e.project_id.clone()));
            let project = project_id.as_ref().and_then(|id| projects.get(id));
            let modrinth = project.map(|p| ModrinthFacts {
                environment: version.map(|v| v.environment.clone()).unwrap_or_default(),
                client_side: p.client_side.clone(),
                server_side: p.server_side.clone(),
                deps: version
                    .map(|v| {
                        v.dependencies
                            .iter()
                            .filter(|d| d.dependency_type == "required")
                            .filter_map(|d| d.project_id.clone())
                            .collect()
                    })
                    .unwrap_or_default(),
            });
            let title = project
                .map(|p| p.title.clone())
                .or_else(|| entry.map(|e| e.title.clone()).filter(|t| !t.trim().is_empty()))
                .or_else(|| jar.name.clone().filter(|n| !n.trim().is_empty()))
                .unwrap_or_else(|| title_from_file(&file));
            let icon_url = project.and_then(|p| p.icon_url.clone()).or_else(|| entry.and_then(|e| e.icon_url.clone()));
            Facts { file, size, title, icon_url, project_id, modrinth, jar }
        })
        .collect()
}

fn finish(facts: Vec<Facts>, online: bool) -> ModSort {
    let decisions = decide(&facts);
    ModSort { mods: to_sorted(facts, decisions), online }
}

/// Раскладывает jar из папки `mods`. `index` — что лаунчер знает о файлах
/// (может быть пустым). Без Modrinth раскладка идёт только по самим файлам.
pub async fn sort(http: &Http, mods_dir: &Path, index: &HashMap<String, IndexEntry>) -> Result<ModSort> {
    let scanned = scan_folder(mods_dir).await?;
    let hashes: Vec<String> = scanned.iter().map(|(_, h, _, _)| h.clone()).collect();
    let (versions, projects, online) = match lookup(http, &hashes, index).await {
        Ok((v, p)) => (v, p, true),
        Err(e) => {
            tracing::warn!("Modrinth недоступен, раскладываю моды только по самим файлам: {e}");
            (HashMap::new(), HashMap::new(), false)
        }
    };
    Ok(finish(build_facts(scanned, index, &versions, &projects), online))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jarmeta::JarDep;

    fn modrinth_mod(file: &str, project: &str, env: &str, sides: (&str, &str), deps: &[&str]) -> Facts {
        Facts {
            file: file.into(),
            title: file.into(),
            project_id: Some(project.into()),
            modrinth: Some(ModrinthFacts {
                environment: env.into(),
                client_side: sides.0.into(),
                server_side: sides.1.into(),
                deps: deps.iter().map(|d| d.to_string()).collect(),
            }),
            ..Default::default()
        }
    }

    fn jar_mod(file: &str, ids: &[&str], jar: JarMeta) -> Facts {
        Facts {
            file: file.into(),
            title: file.into(),
            jar: JarMeta { mod_ids: ids.iter().map(|s| s.to_string()).collect(), ..jar },
            ..Default::default()
        }
    }

    fn places(facts: &[Facts]) -> Vec<(Place, bool)> {
        decide(facts).into_iter().map(|d| (d.place, d.sure)).collect()
    }

    #[test]
    fn modrinth_rules() {
        use Place::*;
        let facts = [
            modrinth_mod("sides-client", "a", "client_and_server", ("required", "unsupported"), &[]),
            modrinth_mod("sides-server", "b", "client_or_server_prefers_both", ("unsupported", "required"), &[]),
            modrinth_mod("env-client", "c", "client_only_server_optional", ("required", "optional"), &[]),
            modrinth_mod("e4mc", "d", "singleplayer_only", ("required", "required"), &[]),
            modrinth_mod("worldgen", "e", "server_only", ("optional", "required"), &[]),
            modrinth_mod("content", "f", "client_and_server", ("required", "required"), &[]),
            modrinth_mod("either", "g", "client_or_server", ("optional", "optional"), &[]),
            modrinth_mod("old", "h", "", ("optional", "required"), &[]),
            modrinth_mod("nothing", "i", "unknown", ("unknown", "unknown"), &[]),
        ];
        assert_eq!(
            places(&facts),
            [
                (PlayerOnly, true),
                (ServerOnly, true),
                (PlayerOnly, true),
                (PlayerOnly, true),
                (ServerOnly, true),
                (Everyone, true),
                (Everyone, true),
                (Everyone, true),
                (Everyone, false),
            ]
        );
    }

    #[test]
    fn jar_rules() {
        use Place::*;
        let facts = [
            jar_mod("fabric-client", &["x"], JarMeta { fabric_environment: Some("client".into()), ..Default::default() }),
            jar_mod("fabric-server", &["y"], JarMeta { fabric_environment: Some("server".into()), ..Default::default() }),
            jar_mod("client-deps", &["z"], JarMeta { client_side_deps: true, ..Default::default() }),
            jar_mod("ignore-all", &["w"], JarMeta { display_test: Some("IGNORE_ALL_VERSION".into()), ..Default::default() }),
            jar_mod("mixins", &["v"], JarMeta { only_client_mixins: true, ..Default::default() }),
            jar_mod("known", &["sodium"], JarMeta::default()),
            jar_mod("plain", &["u"], JarMeta::default()),
        ];
        assert_eq!(
            places(&facts),
            [
                (PlayerOnly, true),
                (ServerOnly, true),
                (PlayerOnly, true),
                (PlayerOnly, false),
                (PlayerOnly, false),
                (PlayerOnly, true),
                (Everyone, false),
            ]
        );
        // Известный клиентский мод важнее пометки Modrinth.
        let mut known = modrinth_mod("xaero", "p", "client_and_server", ("required", "required"), &[]);
        known.jar.mod_ids = vec!["xaerominimap".into()];
        assert_eq!(decide(&[known])[0].reason, Reason::KnownClientMod);
    }

    #[test]
    fn libraries_follow_server_mods() {
        // Библиотеку пометили клиентской, но её требует мод с мобами: она нужна и серверу.
        let facts = [
            modrinth_mod("geckolib", "geckolib", "client_only_server_optional", ("required", "optional"), &[]),
            modrinth_mod("mobs", "mobs", "client_and_server", ("required", "required"), &["geckolib"]),
            // Мод без Modrinth требует библиотеку по id из mods.toml.
            jar_mod("framework", &["framework"], JarMeta { only_client_mixins: true, ..Default::default() }),
            jar_mod("traders", &["goblintraders"], JarMeta {
                deps: vec![JarDep { mod_id: "framework".into(), side: DepSide::Both }],
                ..Default::default()
            }),
            // Зависимость только на стороне клиента на сервер не тянем.
            modrinth_mod("minimap", "minimap", "client_only", ("required", "unsupported"), &[]),
            jar_mod("compat", &["compat"], JarMeta {
                deps: vec![JarDep { mod_id: "map".into(), side: DepSide::Client }],
                ..Default::default()
            }),
        ];
        let mut facts = facts.to_vec();
        facts[4].jar.mod_ids = vec!["map".into()];
        let d = decide(&facts);
        assert_eq!(d[0].place, Place::Everyone);
        assert_eq!(d[0].reason, Reason::RequiredBy { title: "mobs".into() });
        assert_eq!(d[2].place, Place::Everyone, "framework нужен goblintraders");
        assert!(!d[2].sure, "goblintraders сам — догадка");
        assert_eq!(d[4].place, Place::PlayerOnly);
        // compat неопознан и требует клиентскую карту — значит, сам клиентский.
        assert_eq!(d[5].place, Place::PlayerOnly);
        assert_eq!(d[5].reason, Reason::NeedsClientMod { title: "minimap".into() });
    }

    #[test]
    fn client_addon_pulled_back_if_server_needs_it() {
        // Неопознанный аддон тянется к клиентской библиотеке, но его требует серверный мод.
        let mut lib = modrinth_mod("lib", "lib", "client_only", ("required", "unsupported"), &[]);
        lib.jar.mod_ids = vec!["lib".into()];
        let addon = jar_mod("addon", &["addon"], JarMeta {
            deps: vec![JarDep { mod_id: "lib".into(), side: DepSide::Client }],
            ..Default::default()
        });
        let mut server = modrinth_mod("big", "big", "client_and_server", ("required", "required"), &[]);
        server.jar.deps = vec![JarDep { mod_id: "addon".into(), side: DepSide::Both }];
        let d = decide(&[lib, addon, server]);
        assert_eq!(d[1].place, Place::Everyone);
        assert_eq!(d[1].reason, Reason::RequiredBy { title: "big".into() });
        assert_eq!(d[0].place, Place::PlayerOnly, "клиентская зависимость аддона остаётся у игрока");
    }

    #[tokio::test]
    async fn sorts_folder_offline() {
        let dir = tempfile::tempdir().unwrap();
        let mods = dir.path().join("mods");
        std::fs::create_dir(&mods).unwrap();
        crate::jarmeta::tests::make_jar(&mods.join("cont.jar"), &[("fabric.mod.json", r#"{"id":"continuity","name":"Continuity","environment":"client"}"#)]);
        crate::jarmeta::tests::make_jar(&mods.join("x.jar"), &[("fabric.mod.json", r#"{"id":"x"}"#)]);
        std::fs::write(mods.join("off.jar.disabled"), b"x").unwrap();
        let index = HashMap::from([("x.jar".to_string(), IndexEntry { project_id: None, title: "Икс".into(), icon_url: None })]);
        let scanned = scan_folder(&mods).await.unwrap();
        let sorted = finish(build_facts(scanned, &index, &HashMap::new(), &HashMap::new()), false);
        assert!(!sorted.online);
        let titles: Vec<(&str, Place)> = sorted.mods.iter().map(|m| (m.title.as_str(), m.place)).collect();
        assert_eq!(titles, [("Continuity", Place::PlayerOnly), ("Икс", Place::Everyone)]);
    }

    /// Сверка с ручной раскладкой BMC6 (файл владельца на рабочем столе).
    /// `cargo test bmc6_reference -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn bmc6_reference() {
        let root = crate::launcher::default_root().unwrap();
        let dir = crate::launcher::instance_dir(&root, "bmc6").unwrap();
        let reference = std::fs::read_to_string(dirs::desktop_dir().unwrap().join("BMC6 - какие моды куда.txt")).unwrap();
        let mut expected: HashMap<String, &str> = HashMap::new();
        let mut section = "";
        for line in reference.lines() {
            if line.starts_with("== НА СЕРВЕРЕ И У") {
                section = "both";
            } else if line.starts_with("== ТОЛЬКО НА СЕРВЕРЕ") {
                section = "server";
            } else if line.starts_with("== ТОЛЬКО У ИГРОКОВ") {
                section = "client";
            } else if line.starts_with("== НЕ СТАВИТЬ") {
                section = "none";
            }
            let t = line.trim();
            if line.starts_with("      ") && t.ends_with(".jar") {
                expected.insert(t.to_string(), section);
            }
        }
        let cache = tempfile::tempdir().unwrap();
        let http = Http::new(cache.path().to_path_buf()).unwrap();
        let sorted = sort(&http, &dir.join("mods"), &crate::launcher::mod_index(&dir)).await.unwrap();
        assert!(sorted.online);

        let mut wrong_server = Vec::new();
        let mut matrix: HashMap<(&str, Place), u32> = HashMap::new();
        for m in &sorted.mods {
            let want = expected.get(&m.file).copied().unwrap_or("?");
            *matrix.entry((want, m.place)).or_default() += 1;
            let want_server = matches!(want, "both" | "server");
            if want_server != m.place.on_server() {
                wrong_server.push(format!("{want:>6} → {:?} sure={} {:?}  {}", m.place, m.sure, m.reason, m.file));
            }
        }
        let mut rows: Vec<_> = matrix.into_iter().collect();
        rows.sort_by_key(|((w, p), _)| (w.to_string(), format!("{p:?}")));
        for ((w, p), n) in rows {
            println!("{n:>4}  {w:>6} → {p:?}");
        }
        println!("\nНе туда (сервер/не сервер): {}", wrong_server.len());
        for w in &wrong_server {
            println!("  {w}");
        }
        let unsure = sorted.mods.iter().filter(|m| !m.sure).count();
        println!("не уверен: {unsure} из {}", sorted.mods.len());
        // Для сервера важна только граница «ставить / не ставить».
        assert!(wrong_server.len() <= 12, "слишком много ошибок: {}", wrong_server.len());
    }

    /// Сверка с настоящим рабочим сервером BMC6 в Hearth: что раскладка поставила бы
    /// на сервер против того, что лежит в его `mods` (по sha1, имена могут отличаться).
    /// `cargo test --lib bmc6_server -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn bmc6_server() {
        let root = crate::launcher::default_root().unwrap();
        let dir = crate::launcher::instance_dir(&root, "bmc6").unwrap();
        let servers = dirs::data_local_dir().unwrap().join("Hearth").join("servers");
        let server_mods = std::fs::read_dir(&servers)
            .unwrap()
            .flatten()
            .map(|e| e.path().join("server").join("mods"))
            .find(|p| p.to_string_lossy().contains("bmc6") && p.is_dir())
            .expect("сервер bmc6 в Hearth");
        let on_server: HashMap<String, String> =
            crate::mods::scan(&server_mods).unwrap().into_iter().map(|(file, sha1, _)| (sha1, file)).collect();
        let instance: HashMap<String, String> =
            crate::mods::scan(&dir.join("mods")).unwrap().into_iter().map(|(file, sha1, _)| (file, sha1)).collect();

        let cache = tempfile::tempdir().unwrap();
        let http = Http::new(cache.path().to_path_buf()).unwrap();
        let sorted = sort(&http, &dir.join("mods"), &crate::launcher::mod_index(&dir)).await.unwrap();
        let mut ok = 0;
        let mut missing = Vec::new();
        let mut extra = Vec::new();
        for m in &sorted.mods {
            let present = on_server.contains_key(&instance[&m.file]);
            match (m.place.on_server(), present) {
                (true, true) | (false, false) => ok += 1,
                (false, true) => missing.push(format!("{:?} sure={} {:?}  {}", m.place, m.sure, m.reason, m.file)),
                (true, false) => extra.push(format!("{:?} sure={} {:?}  {}", m.place, m.sure, m.reason, m.file)),
            }
        }
        let from_instance: std::collections::HashSet<&String> = instance.values().collect();
        let only_server: Vec<&String> = on_server.iter().filter(|(h, _)| !from_instance.contains(h)).map(|(_, f)| f).collect();
        println!("модов в сборке {}, на сервере {}, совпало решений {ok}", sorted.mods.len(), on_server.len());
        println!("\nНа сервере есть, а Hearth оставил бы у игрока ({}):", missing.len());
        missing.iter().for_each(|m| println!("  {m}"));
        println!("\nHearth поставил бы на сервер, а там нет ({}):", extra.len());
        extra.iter().for_each(|m| println!("  {m}"));
        println!("\nНа сервере, но не из сборки (другая версия файла или не из сборки) ({}):", only_server.len());
        only_server.iter().for_each(|f| println!("  {f}"));
    }
}
