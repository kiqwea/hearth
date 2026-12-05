//! Сборки Hearth Launcher (соседний проект): только чтение его файлов.
//!
//! Данные лаунчера: `%APPDATA%\.hearth` (на macOS `~/Library/Application Support/hearth`),
//! сборки — `instances\<id>\`:
//! - `hearth.json`: название, версия игры, загрузчик, что установлено (`installed.versionId`);
//! - `mods\` — jar модов;
//! - `hearth-mods.json` — какие файлы поставлены из Modrinth (id проекта, название, иконка).
//!
//! Лаунчер Hearth не меняет и от его кода не зависит: формат читается по-своему,
//! незнакомые поля пропускаются.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{Error, Result};
use crate::providers::Loader;

/// Папка данных Hearth Launcher. `None`, если систему не удалось спросить.
pub fn default_root() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        dirs::data_dir().map(|d| d.join("hearth"))
    } else {
        dirs::config_dir().map(|d| d.join(".hearth"))
    }
}

/// Сборка лаунчера, из которой можно сделать сервер.
#[derive(Serialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct LauncherInstance {
    pub id: String,
    pub name: String,
    pub game_version: String,
    pub loader: Loader,
    /// Точная версия загрузчика, если лаунчер её уже ставил (`26.1.2.130`, `0.20.1`, `47.4.28`).
    pub loader_version: Option<String>,
    /// Сколько jar в `mods` (без выключенных `.disabled`).
    pub mod_count: u32,
    /// Когда играли в последний раз (секунды Unix).
    #[ts(type = "number | null")]
    pub last_played: Option<u64>,
}

/// `hearth.json` сборки: только нужные поля.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstanceFile {
    id: String,
    name: String,
    game_version: String,
    loader: LauncherLoader,
    #[serde(default)]
    loader_version: Option<String>,
    #[serde(default)]
    last_played: Option<u64>,
    #[serde(default)]
    installed: Option<InstalledFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstalledFile {
    game_version: String,
    loader: LauncherLoader,
    version_id: String,
}

/// Загрузчики лаунчера (там `neoForge`, а у Hearth `neoforge`).
#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
enum LauncherLoader {
    Vanilla,
    Fabric,
    Forge,
    NeoForge,
}

impl From<LauncherLoader> for Loader {
    fn from(l: LauncherLoader) -> Self {
        match l {
            LauncherLoader::Vanilla => Loader::Vanilla,
            LauncherLoader::Fabric => Loader::Fabric,
            LauncherLoader::Forge => Loader::Forge,
            LauncherLoader::NeoForge => Loader::NeoForge,
        }
    }
}

/// Версия загрузчика из id установленной версии лаунчера:
/// `fabric-loader-0.20.1-26.3`, `1.20.1-forge-47.4.28`, `neoforge-26.1.2.130`.
fn loader_version_from_id(loader: Loader, game: &str, id: &str) -> Option<String> {
    let v = match loader {
        Loader::Fabric => id.strip_prefix("fabric-loader-")?.strip_suffix(game)?.strip_suffix('-')?,
        Loader::Forge => id.strip_prefix(game)?.strip_prefix("-forge-")?,
        Loader::NeoForge => id.strip_prefix("neoforge-")?,
        _ => return None,
    };
    (!v.is_empty()).then(|| v.to_string())
}

impl InstanceFile {
    fn loader_version(&self) -> Option<String> {
        if let Some(v) = self.loader_version.as_ref().filter(|v| !v.trim().is_empty()) {
            return Some(v.trim().to_string());
        }
        // Установка устарела, если в сборке потом сменили версию игры или загрузчик.
        let installed = self.installed.as_ref()?;
        if installed.game_version != self.game_version || installed.loader != self.loader {
            return None;
        }
        loader_version_from_id(self.loader.into(), &self.game_version, &installed.version_id)
    }
}

/// Id сборки — имя папки: не даём уйти из `instances`.
fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty() && id.len() <= 128 && !id.contains(['/', '\\', ':']) && !id.starts_with('.');
    if ok { Ok(()) } else { Err(Error::invalid("Такой сборки нет в Hearth Launcher")) }
}

pub fn instance_dir(root: &Path, id: &str) -> Result<PathBuf> {
    validate_id(id)?;
    let dir = root.join("instances").join(id);
    if !dir.join("hearth.json").is_file() {
        return Err(Error::invalid("Такой сборки нет в Hearth Launcher"));
    }
    Ok(dir)
}

fn count_jars(dir: &Path) -> u32 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().to_ascii_lowercase().ends_with(".jar"))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .count() as u32
}

fn read_instance(dir: &Path) -> Option<LauncherInstance> {
    let text = std::fs::read_to_string(dir.join("hearth.json")).ok()?;
    let file: InstanceFile = match serde_json::from_str(&text) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("Сборка лаунчера {} не читается: {e}", dir.display());
            return None;
        }
    };
    let loader: Loader = file.loader.into();
    Some(LauncherInstance {
        loader_version: file.loader_version(),
        mod_count: if loader == Loader::Vanilla { 0 } else { count_jars(&dir.join("mods")) },
        last_played: file.last_played,
        loader,
        // id берём из имени папки: по нему сборку потом и открываем.
        id: dir.file_name()?.to_string_lossy().into_owned(),
        name: if file.name.trim().is_empty() { file.id } else { file.name },
        game_version: file.game_version,
    })
}

/// Все сборки лаунчера, недавние первыми. Нет лаунчера — пустой список.
pub fn instances(root: &Path) -> Vec<LauncherInstance> {
    let Ok(entries) = std::fs::read_dir(root.join("instances")) else {
        return Vec::new();
    };
    let mut out: Vec<LauncherInstance> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| read_instance(&e.path()))
        .collect();
    out.sort_by(|a, b| b.last_played.cmp(&a.last_played).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

pub fn instance(root: &Path, id: &str) -> Result<LauncherInstance> {
    read_instance(&instance_dir(root, id)?).ok_or_else(|| Error::invalid("Сборка Hearth Launcher повреждена: не читается hearth.json"))
}

/// Запись `hearth-mods.json`: мод, поставленный из Modrinth.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IndexEntry {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub icon_url: Option<String>,
}

/// Имя файла → запись. Нет файла или он битый — пусто (моды опознаются по sha1).
pub fn mod_index(instance_dir: &Path) -> HashMap<String, IndexEntry> {
    std::fs::read_to_string(instance_dir.join("hearth-mods.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_versions_from_installed_id() {
        assert_eq!(loader_version_from_id(Loader::Fabric, "26.3", "fabric-loader-0.20.1-26.3").as_deref(), Some("0.20.1"));
        assert_eq!(loader_version_from_id(Loader::Forge, "1.20.1", "1.20.1-forge-47.4.28").as_deref(), Some("47.4.28"));
        assert_eq!(loader_version_from_id(Loader::NeoForge, "26.1.2", "neoforge-26.1.2.130").as_deref(), Some("26.1.2.130"));
        assert_eq!(loader_version_from_id(Loader::Fabric, "26.3", "fabric-loader-0.20.1-26.2"), None, "другая версия игры");
        assert_eq!(loader_version_from_id(Loader::Vanilla, "26.3", "26.3"), None);
    }

    fn write_instance(root: &Path, id: &str, json: &str, jars: &[&str]) {
        let dir = root.join("instances").join(id);
        std::fs::create_dir_all(dir.join("mods")).unwrap();
        std::fs::write(dir.join("hearth.json"), json).unwrap();
        for jar in jars {
            std::fs::write(dir.join("mods").join(jar), b"x").unwrap();
        }
    }

    #[test]
    fn reads_instances() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        write_instance(
            root,
            "bmc6",
            r#"{"id":"bmc6","name":"BMC6","gameVersion":"26.1.2","loader":"neoForge","loaderVersion":null,
                "lastPlayed":200,"optimization":true,
                "installed":{"gameVersion":"26.1.2","loader":"neoForge","versionId":"neoforge-26.1.2.130"}}"#,
            &["a.jar", "b.JAR", "c.jar.disabled"],
        );
        write_instance(
            root,
            "old-fabric",
            r#"{"id":"old-fabric","name":"Старая","gameVersion":"26.3","loader":"fabric","lastPlayed":100,
                "installed":{"gameVersion":"26.2","loader":"fabric","versionId":"fabric-loader-0.20.1-26.2"}}"#,
            &[],
        );
        write_instance(root, "pinned", r#"{"id":"pinned","name":"","gameVersion":"1.20.1","loader":"forge","loaderVersion":"47.1.0"}"#, &[]);
        write_instance(root, "broken", "{", &[]);
        std::fs::create_dir_all(root.join("instances/empty")).unwrap();

        let list = instances(root);
        let ids: Vec<&str> = list.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["bmc6", "old-fabric", "pinned"], "недавние первыми, битые пропущены");
        assert_eq!(list[0].loader, Loader::NeoForge);
        assert_eq!(list[0].loader_version.as_deref(), Some("26.1.2.130"));
        assert_eq!(list[0].mod_count, 2);
        assert_eq!(list[1].loader_version, None, "версию игры сменили после установки");
        assert_eq!(list[2].loader_version.as_deref(), Some("47.1.0"));
        assert_eq!(list[2].name, "pinned", "пустое название — id");

        assert_eq!(instance(root, "bmc6").unwrap().name, "BMC6");
        assert!(instance(root, "../bmc6").is_err());
        assert!(instance(root, "nope").is_err());
        assert!(instances(&root.join("missing")).is_empty());
    }

    #[test]
    fn reads_mod_index() {
        let dir = tempfile::tempdir().unwrap();
        assert!(mod_index(dir.path()).is_empty());
        std::fs::write(
            dir.path().join("hearth-mods.json"),
            r#"{"x.jar":{"projectId":"AANobbMI","title":"Sodium","description":"","iconUrl":null,"version":"1","versionId":"v"},
                "y.jar":{"projectId":null,"title":"Свой"}}"#,
        )
        .unwrap();
        let index = mod_index(dir.path());
        assert_eq!(index["x.jar"].project_id.as_deref(), Some("AANobbMI"));
        assert_eq!(index["y.jar"].title, "Свой");
    }
}
