//! Сервер из сборки Hearth Launcher: та же версия игры и загрузчик (точной
//! версии), выбранные моды и настройки модов копируются из сборки.
//!
//! Какие моды ставить, решает вызывающий (раскладка `modsort` с ручной правкой
//! в мастере); здесь только проверка и копирование. Сборка лаунчера не
//! меняется: всё только читается.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{Error, Result};
use crate::launcher::{self, LauncherInstance};
use crate::servers::{CreateServerRequest, Difficulty, GameMode, ServerMeta, ServerStore};

/// Папки сборки с настройками и скриптами модов, которые нужны и серверу.
/// Клиентские настройки серверу не мешают, поэтому `config` копируется целиком.
const SETTINGS_DIRS: &[&str] = &[
    "config",
    // NeoForge/Forge: настройки по умолчанию для новых миров (`*-server.toml`).
    "defaultconfigs",
    "kubejs",
    // CraftTweaker.
    "scripts",
    // Датапаки и ресурсы для всех миров: Global Packs, Open Loader, Paxi.
    "global_packs",
    "openloader",
    "paxi",
];

/// Создание сервера из сборки. Версия игры и загрузчик берутся из сборки.
#[derive(Deserialize, Clone, Debug, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CreateFromInstanceRequest {
    /// Id сборки (`LauncherInstance.id`).
    pub instance_id: String,
    /// Файлы из `mods` сборки, которые ставить на сервер.
    pub server_mods: Vec<String>,
    pub name: String,
    pub memory_mb: u32,
    pub port: Option<u16>,
    pub game_mode: GameMode,
    pub difficulty: Difficulty,
    pub max_players: u32,
    pub seed: Option<String>,
    pub eula_accepted: bool,
    #[serde(default)]
    pub pirate_mode: bool,
    #[serde(default)]
    pub nick_protection: bool,
    #[serde(default)]
    pub ely_skins: bool,
}

impl CreateFromInstanceRequest {
    fn to_create(&self, instance: &LauncherInstance) -> CreateServerRequest {
        CreateServerRequest {
            name: self.name.clone(),
            loader: instance.loader,
            game_version: instance.game_version.clone(),
            memory_mb: self.memory_mb,
            port: self.port,
            game_mode: self.game_mode,
            difficulty: self.difficulty,
            max_players: self.max_players,
            seed: self.seed.clone(),
            eula_accepted: self.eula_accepted,
            pirate_mode: self.pirate_mode,
            nick_protection: self.nick_protection,
            ely_skins: self.ely_skins,
        }
    }
}

/// Что скопировано из сборки.
#[derive(Serialize, Clone, Debug, Default, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CopyReport {
    pub mods: u32,
    /// Файлы настроек из `config`, `defaultconfigs` и т. п.
    pub settings_files: u32,
    #[ts(type = "number")]
    pub bytes: u64,
}

/// Имя файла мода без путей: иначе можно было бы скопировать что угодно с диска.
fn check_mod_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && !name.contains(['/', '\\', ':'])
        && name != "."
        && name != ".."
        && name.to_ascii_lowercase().ends_with(".jar");
    if ok { Ok(()) } else { Err(Error::invalid(format!("Странное имя мода: {name}"))) }
}

/// Копирует папку целиком (без ссылок). Возвращает (файлов, байт).
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<(u32, u64)> {
    std::fs::create_dir_all(to)?;
    let (mut files, mut bytes) = (0, 0);
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            let (f, b) = copy_tree(&entry.path(), &target)?;
            files += f;
            bytes += b;
        } else if kind.is_file() {
            bytes += std::fs::copy(entry.path(), &target)?;
            files += 1;
        }
    }
    Ok((files, bytes))
}

/// Копирует выбранные моды и настройки модов из сборки в папку сервера.
pub fn copy_from_instance(instance_dir: &Path, game_dir: &Path, server_mods: &[String]) -> Result<CopyReport> {
    let mods: BTreeSet<&str> = server_mods.iter().map(|m| m.as_str()).collect();
    let source_mods = instance_dir.join("mods");
    for name in &mods {
        check_mod_name(name)?;
        if !source_mods.join(name).is_file() {
            return Err(Error::invalid(format!("В сборке больше нет мода {name}: откройте список модов заново")));
        }
    }

    let mut report = CopyReport::default();
    if !mods.is_empty() {
        let target_mods = game_dir.join("mods");
        std::fs::create_dir_all(&target_mods)?;
        for name in &mods {
            report.bytes += std::fs::copy(source_mods.join(name), target_mods.join(name))?;
            report.mods += 1;
        }
    }
    for dir in SETTINGS_DIRS {
        let from = instance_dir.join(dir);
        if from.is_dir() {
            let (files, bytes) = copy_tree(&from, &game_dir.join(dir))?;
            report.settings_files += files;
            report.bytes += bytes;
        }
    }
    Ok(report)
}

/// Создаёт сервер из сборки лаунчера в `store`. Сервер ещё не установлен:
/// установка (с точной версией загрузчика) идёт обычным путём. Если копирование
/// не удалось, сервер удаляется.
pub async fn create(store: &ServerStore, launcher_root: &Path, req: CreateFromInstanceRequest) -> Result<(ServerMeta, CopyReport)> {
    let instance = launcher::instance(launcher_root, &req.instance_id)?;
    let instance_dir = launcher::instance_dir(launcher_root, &req.instance_id)?;
    if !instance.loader.is_modded() && !req.server_mods.is_empty() {
        return Err(Error::invalid("В сборке без загрузчика модов не бывает модов"));
    }

    let mut meta = store.create(req.to_create(&instance)).await?;
    meta.pinned_loader_version = instance.loader_version.clone();
    meta.launcher_instance = Some(instance.id.clone());

    let game_dir = store.game_dir(&meta.id);
    let mods = req.server_mods.clone();
    let copied = async {
        store.save(&meta).await?;
        if !instance.loader.is_modded() {
            return Ok(CopyReport::default());
        }
        tokio::task::spawn_blocking(move || copy_from_instance(&instance_dir, &game_dir, &mods)).await?
    }
    .await;
    match copied {
        Ok(report) => Ok((meta, report)),
        Err(e) => {
            if let Err(cleanup) = store.delete(&meta.id).await {
                tracing::warn!("Не удалось убрать недоделанный сервер {}: {cleanup}", meta.id);
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// Сборка лаунчера: NeoForge 26.1.2.130, три мода, настройки.
    fn fake_launcher(root: &Path) {
        let dir = root.join("instances").join("pack");
        write(
            &dir.join("hearth.json"),
            r#"{"id":"pack","name":"Пак","gameVersion":"26.1.2","loader":"neoForge",
                "installed":{"gameVersion":"26.1.2","loader":"neoForge","versionId":"neoforge-26.1.2.130"}}"#,
        );
        write(&dir.join("mods/create.jar"), "create");
        write(&dir.join("mods/jei.jar"), "jei");
        write(&dir.join("mods/sodium.jar"), "sodium");
        write(&dir.join("config/create-common.toml"), "a=1");
        write(&dir.join("config/sub/deep.json"), "{}");
        write(&dir.join("defaultconfigs/create-server.toml"), "b=2");
        write(&dir.join("options.txt"), "клиентское");
        write(&dir.join("saves/world/level.dat"), "мир");
    }

    fn request(mods: &[&str]) -> CreateFromInstanceRequest {
        CreateFromInstanceRequest {
            instance_id: "pack".into(),
            server_mods: mods.iter().map(|m| m.to_string()).collect(),
            name: "Из сборки".into(),
            memory_mb: 6144,
            port: None,
            game_mode: GameMode::Survival,
            difficulty: Difficulty::Normal,
            max_players: 10,
            seed: None,
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        }
    }

    #[tokio::test]
    async fn creates_server_with_selected_mods_and_settings() {
        let launcher = tempfile::tempdir().unwrap();
        let servers = tempfile::tempdir().unwrap();
        fake_launcher(launcher.path());
        let store = ServerStore::new(servers.path().to_path_buf());

        let (meta, report) = create(&store, launcher.path(), request(&["create.jar", "jei.jar"])).await.unwrap();
        assert_eq!(meta.loader, crate::providers::Loader::NeoForge);
        assert_eq!(meta.game_version, "26.1.2");
        assert_eq!(meta.pinned_loader_version.as_deref(), Some("26.1.2.130"));
        assert_eq!(meta.launcher_instance.as_deref(), Some("pack"));
        assert!(!meta.installed);
        assert_eq!(store.load(&meta.id).unwrap(), meta, "метаданные сохранены");

        let game = store.game_dir(&meta.id);
        assert!(game.join("mods/create.jar").is_file());
        assert!(game.join("mods/jei.jar").is_file());
        assert!(!game.join("mods/sodium.jar").exists(), "клиентский мод не копируется");
        assert!(game.join("config/sub/deep.json").is_file());
        assert!(game.join("defaultconfigs/create-server.toml").is_file());
        assert!(!game.join("options.txt").exists());
        assert!(!game.join("saves").exists());
        assert!(game.join("eula.txt").is_file());
        assert_eq!(report.mods, 2);
        assert_eq!(report.settings_files, 3);
        assert_eq!(report.bytes, ("create".len() + "jei".len() + "a=1".len() + "{}".len() + "b=2".len()) as u64);
    }

    #[tokio::test]
    async fn rejects_bad_or_missing_mods_without_leftovers() {
        let launcher = tempfile::tempdir().unwrap();
        let servers = tempfile::tempdir().unwrap();
        fake_launcher(launcher.path());
        let store = ServerStore::new(servers.path().to_path_buf());

        for mods in [&["gone.jar"][..], &["..\\..\\secret.jar"], &["config"]] {
            assert!(create(&store, launcher.path(), request(mods)).await.is_err(), "{mods:?}");
        }
        assert!(store.list().is_empty(), "недоделанный сервер убран");
        assert!(std::fs::read_dir(servers.path()).unwrap().next().is_none());

        let mut missing = request(&[]);
        missing.instance_id = "nope".into();
        assert!(create(&store, launcher.path(), missing).await.is_err());
    }

    /// Настоящие сборки лаунчера на этом компьютере и интернет:
    /// `cargo test --lib live_launcher_instances -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn live_launcher_instances() {
        use crate::providers::{self, Loader};
        let root = launcher::default_root().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let http = crate::net::Http::new(cache.path().to_path_buf()).unwrap();

        // Точные версии загрузчиков существуют и находятся.
        let neo = providers::resolve_pinned(&http, Loader::NeoForge, "26.1.2", Some("26.1.2.130")).await.unwrap();
        assert_eq!(neo.loader_version.as_deref(), Some("26.1.2.130"));
        assert!(neo.jar.url.ends_with("neoforge-26.1.2.130-installer.jar"), "{}", neo.jar.url);
        let fabric = providers::resolve_pinned(&http, Loader::Fabric, "26.3", Some("0.20.1")).await.unwrap();
        assert_eq!(fabric.loader_version.as_deref(), Some("0.20.1"));
        assert!(fabric.jar.url.contains("/26.3/0.20.1/"), "{}", fabric.jar.url);
        let forge = providers::resolve_pinned(&http, Loader::Forge, "1.20.1", Some("47.4.0")).await.unwrap();
        assert_eq!(forge.loader_version.as_deref(), Some("47.4.0"));
        let fallback = providers::resolve_pinned(&http, Loader::NeoForge, "26.1.2", Some("26.1.2.99999")).await.unwrap();
        assert_ne!(fallback.loader_version.as_deref(), Some("26.1.2.99999"));

        // Сервер из каждой сборки: моды «на сервер» по раскладке этапа 1.
        for instance in launcher::instances(&root) {
            let dir = launcher::instance_dir(&root, &instance.id).unwrap();
            let sorted = crate::modsort::sort(&http, &dir.join("mods"), &launcher::mod_index(&dir)).await.unwrap();
            let server_mods: Vec<String> = sorted.mods.iter().filter(|m| m.place.on_server()).map(|m| m.file.clone()).collect();
            let servers = tempfile::tempdir().unwrap();
            let store = ServerStore::new(servers.path().to_path_buf());
            let req = CreateFromInstanceRequest { instance_id: instance.id.clone(), server_mods: server_mods.clone(), ..request(&[]) };
            let started = std::time::Instant::now();
            let (meta, report) = create(&store, &root, req).await.unwrap();
            println!(
                "{}: {} {} (загрузчик {:?}), модов на сервер {} из {}, файлов настроек {}, {} МБ, {:?}",
                instance.name,
                meta.loader.display_name(),
                meta.game_version,
                meta.pinned_loader_version,
                report.mods,
                sorted.mods.len(),
                report.settings_files,
                report.bytes / (1024 * 1024),
                started.elapsed()
            );
            assert_eq!(meta.pinned_loader_version, instance.loader_version);
            assert_eq!(report.mods as usize, server_mods.len());
            let copied = std::fs::read_dir(store.game_dir(&meta.id).join("mods")).unwrap().count();
            assert_eq!(copied, server_mods.len());
        }
    }
}
