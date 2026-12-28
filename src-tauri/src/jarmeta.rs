//! Что мод сам пишет о себе внутри jar: id, обязательные зависимости и
//! признаки «только для клиента» или «только для сервера».
//!
//! Читаются `META-INF/neoforge.mods.toml` (NeoForge), `META-INF/mods.toml` (Forge
//! и старый NeoForge), `fabric.mod.json` и конфиги mixin в корне jar. Битые или
//! незнакомые файлы просто пропускаются: метаданные — подсказка, а не истина.

use std::io::Read;
use std::path::Path;

/// На какой стороне нужна зависимость (поле `side` в mods.toml).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepSide {
    Both,
    Client,
    Server,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JarDep {
    pub mod_id: String,
    pub side: DepSide,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JarMeta {
    /// Id модов в файле (у некоторых jar их несколько).
    pub mod_ids: Vec<String>,
    /// Название из метаданных, если есть.
    pub name: Option<String>,
    /// Версия мода, если она указана.
    pub version: Option<String>,
    /// Обязательные зависимости (без самой игры, загрузчика и Java).
    pub deps: Vec<JarDep>,
    /// `environment` из fabric.mod.json: `client`, `server` или `*`.
    pub fabric_environment: Option<String>,
    /// `displayTest` из mods.toml: `IGNORE_ALL_VERSION`, `IGNORE_SERVER_VERSION`, `MATCH_VERSION`, `NONE`.
    pub display_test: Option<String>,
    /// Все зависимости от игры и загрузчика помечены `side = "CLIENT"`.
    pub client_side_deps: bool,
    /// Конфиги mixin есть, и все их mixin — клиентские (нет общих и серверных).
    pub only_client_mixins: bool,
}

/// Зависимости, которых нет среди модов: игра, загрузчики, Java.
fn is_platform(id: &str) -> bool {
    matches!(id, "minecraft" | "neoforge" | "forge" | "fabricloader" | "fabric-loader" | "java" | "quilt_loader")
}

/// Метаданные jar. Не jar или пустой — значения по умолчанию.
pub fn read(path: &Path) -> JarMeta {
    let Ok(file) = std::fs::File::open(path) else { return JarMeta::default() };
    let Ok(mut zip) = zip::ZipArchive::new(file) else { return JarMeta::default() };
    let mut meta = JarMeta::default();

    let toml = read_text(&mut zip, "META-INF/neoforge.mods.toml").or_else(|| read_text(&mut zip, "META-INF/mods.toml"));
    if let Some(text) = toml {
        parse_mods_toml(&text, &mut meta);
    }
    if let Some(text) = read_text(&mut zip, "fabric.mod.json") {
        parse_fabric(&text, &mut meta);
    }
    // `${file.jarVersion}` — версия записана в манифесте jar.
    if meta.version.as_ref().is_some_and(|v| v.contains("${")) {
        meta.version = read_text(&mut zip, "META-INF/MANIFEST.MF")
            .and_then(|t| t.lines().find_map(|l| l.strip_prefix("Implementation-Version:").map(|v| v.trim().to_string())))
            .filter(|v| !v.is_empty());
    }

    // Конфиги mixin лежат в корне jar: `xxx.mixins.json`, `mixins.xxx.json`.
    let names: Vec<String> = zip
        .file_names()
        .filter_map(|n| n.ok())
        .filter(|n| !n.contains('/') && n.ends_with(".json") && n.contains("mixins"))
        .map(|n| n.into_owned())
        .collect();
    let configs: Vec<MixinCounts> = names.iter().filter_map(|n| read_text(&mut zip, n)).filter_map(|t| mixin_counts(&t)).collect();
    meta.only_client_mixins =
        !configs.is_empty() && configs.iter().all(|c| c.common == 0 && c.server == 0) && configs.iter().any(|c| c.client > 0);

    meta.mod_ids.sort();
    meta.mod_ids.dedup();
    meta.deps.sort_by(|a, b| a.mod_id.cmp(&b.mod_id));
    meta.deps.dedup_by(|a, b| a.mod_id == b.mod_id);
    let own = meta.mod_ids.clone();
    meta.deps.retain(|d| !own.contains(&d.mod_id));
    meta
}

fn read_text<R: Read + std::io::Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Option<String> {
    let mut entry = zip.by_name(name).ok()?;
    // Метаданные маленькие; огромный «json» — не то, что мы ищем.
    if entry.size() > 1024 * 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.trim_start_matches('\u{feff}').to_string())
}

fn parse_mods_toml(text: &str, meta: &mut JarMeta) {
    let table: toml::Table = match toml::from_str(text) {
        Ok(t) => t,
        Err(_) => return,
    };
    if let Some(mods) = table.get("mods").and_then(|m| m.as_array()) {
        for m in mods {
            if let Some(id) = m.get("modId").and_then(|v| v.as_str()) {
                meta.mod_ids.push(id.to_string());
            }
            if meta.name.is_none() {
                meta.name = m.get("displayName").and_then(|v| v.as_str()).map(str::to_string);
            }
            if meta.version.is_none() {
                meta.version = m.get("version").and_then(|v| v.as_str()).map(str::to_string);
            }
            if let Some(dt) = m.get("displayTest").and_then(|v| v.as_str()) {
                meta.display_test = Some(dt.to_ascii_uppercase());
            }
        }
    }
    if let Some(dt) = table.get("displayTest").and_then(|v| v.as_str()) {
        meta.display_test = Some(dt.to_ascii_uppercase());
    }

    let mut platform_sides = Vec::new();
    if let Some(deps) = table.get("dependencies").and_then(|d| d.as_table()) {
        for list in deps.values().filter_map(|v| v.as_array()) {
            for dep in list {
                let Some(id) = dep.get("modId").and_then(|v| v.as_str()) else { continue };
                let side = match dep.get("side").and_then(|v| v.as_str()).map(str::to_ascii_uppercase).as_deref() {
                    Some("CLIENT") => DepSide::Client,
                    Some("SERVER") => DepSide::Server,
                    _ => DepSide::Both,
                };
                if is_platform(id) {
                    platform_sides.push(side);
                    continue;
                }
                // NeoForge: `type = "required"` (по умолчанию тоже required); Forge: `mandatory = true`.
                let required = match (dep.get("type").and_then(|v| v.as_str()), dep.get("mandatory").and_then(|v| v.as_bool())) {
                    (Some(t), _) => t.eq_ignore_ascii_case("required"),
                    (None, Some(m)) => m,
                    (None, None) => true,
                };
                if required {
                    meta.deps.push(JarDep { mod_id: id.to_string(), side });
                }
            }
        }
    }
    meta.client_side_deps = !platform_sides.is_empty() && platform_sides.iter().all(|s| *s == DepSide::Client);
}

fn parse_fabric(text: &str, meta: &mut JarMeta) {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else { return };
    if let Some(id) = json.get("id").and_then(|v| v.as_str()) {
        meta.mod_ids.push(id.to_string());
    }
    if meta.name.is_none() {
        meta.name = json.get("name").and_then(|v| v.as_str()).map(str::to_string);
    }
    if meta.version.is_none() {
        meta.version = json.get("version").and_then(|v| v.as_str()).map(str::to_string);
    }
    if let Some(env) = json.get("environment").and_then(|v| v.as_str()) {
        meta.fabric_environment = Some(env.to_ascii_lowercase());
    }
    if let Some(depends) = json.get("depends").and_then(|v| v.as_object()) {
        for id in depends.keys().filter(|id| !is_platform(id)) {
            // `fabric` — старое имя Fabric API.
            let id = if id == "fabric" { "fabric-api" } else { id.as_str() };
            meta.deps.push(JarDep { mod_id: id.to_string(), side: DepSide::Both });
        }
    }
}

struct MixinCounts {
    common: usize,
    client: usize,
    server: usize,
}

/// Сколько mixin каждого вида в конфиге. Не конфиг mixin — `None`.
fn mixin_counts(text: &str) -> Option<MixinCounts> {
    let json: serde_json::Value = serde_json::from_str(text).ok()?;
    json.get("package")?;
    let count = |key: &str| json.get(key).and_then(|v| v.as_array()).map_or(0, Vec::len);
    Some(MixinCounts { common: count("mixins"), client: count("client"), server: count("server") })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    /// Jar с данными файлами (для тестов раскладки).
    pub(crate) fn make_jar(path: &Path, files: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, text) in files {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn version_from_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("a.jar");
        let toml = "[[mods]]\nmodId = \"a\"\nversion = \"${file.jarVersion}\"\n";
        make_jar(&jar, &[("META-INF/mods.toml", toml), ("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\r\nImplementation-Version: 1.2.3\r\n")]);
        assert_eq!(read(&jar).version.as_deref(), Some("1.2.3"));
        make_jar(&jar, &[("META-INF/mods.toml", toml)]);
        assert_eq!(read(&jar).version, None);
    }

    #[test]
    fn neoforge_toml() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("a.jar");
        make_jar(
            &jar,
            &[(
                "META-INF/neoforge.mods.toml",
                r#"
modLoader = "javafml"
loaderVersion = "[4,)"
[[mods]]
modId = "xaeroplus"
displayName = "XaeroPlus"
displayTest = "IGNORE_ALL_VERSION"
[[dependencies.xaeroplus]]
modId = "neoforge"
type = "required"
side = "CLIENT"
[[dependencies.xaeroplus]]
modId = "minecraft"
side = "CLIENT"
[[dependencies.xaeroplus]]
modId = "xaerominimap"
type = "required"
side = "CLIENT"
[[dependencies.xaeroplus]]
modId = "jei"
type = "optional"
[[dependencies.xaeroplus]]
modId = "xaeroplus"
"#,
            )],
        );
        let m = read(&jar);
        assert_eq!(m.mod_ids, ["xaeroplus"]);
        assert_eq!(m.name.as_deref(), Some("XaeroPlus"));
        assert_eq!(m.display_test.as_deref(), Some("IGNORE_ALL_VERSION"));
        assert!(m.client_side_deps);
        assert_eq!(m.deps, [JarDep { mod_id: "xaerominimap".into(), side: DepSide::Client }], "без игры, необязательных и себя");
        assert!(!m.only_client_mixins);
    }

    #[test]
    fn forge_mandatory_and_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("a.jar");
        make_jar(
            &jar,
            &[(
                "META-INF/mods.toml",
                r#"
[[mods]]
modId="alexsmobs"
[[dependencies.alexsmobs]]
    modId="forge"
    mandatory=true
    side="BOTH"
[[dependencies.alexsmobs]]
    modId="citadel"
    mandatory=true
    side="BOTH"
[[dependencies.alexsmobs]]
    modId="jei"
    mandatory=false
"#,
            )],
        );
        let m = read(&jar);
        assert_eq!(m.mod_ids, ["alexsmobs"]);
        assert!(!m.client_side_deps);
        assert_eq!(m.deps, [JarDep { mod_id: "citadel".into(), side: DepSide::Both }]);
    }

    #[test]
    fn fabric_json_and_mixins() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("a.jar");
        make_jar(
            &jar,
            &[
                (
                    "fabric.mod.json",
                    r#"{"id":"continuity","name":"Continuity","environment":"client",
                        "depends":{"fabricloader":">=0.15","minecraft":"*","fabric":"*","indium":"*"}}"#,
                ),
                ("continuity.mixins.json", r#"{"package":"x","client":["A","B"],"mixins":[]}"#),
                ("assets/continuity.mixins.json", r#"{"package":"x","mixins":["C"]}"#),
                ("pack.mcmeta", "{}"),
            ],
        );
        let m = read(&jar);
        assert_eq!(m.mod_ids, ["continuity"]);
        assert_eq!(m.fabric_environment.as_deref(), Some("client"));
        assert_eq!(m.deps.iter().map(|d| d.mod_id.as_str()).collect::<Vec<_>>(), ["fabric-api", "indium"]);
        assert!(m.only_client_mixins, "конфиг не в корне не считается");

        let both = dir.path().join("b.jar");
        make_jar(
            &both,
            &[
                ("a.mixins.json", r#"{"package":"x","client":["A"]}"#),
                ("mixins.b.json", r#"{"package":"x","mixins":["B"],"client":["C"]}"#),
            ],
        );
        assert!(!read(&both).only_client_mixins);
    }

    #[test]
    fn not_a_jar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jar");
        std::fs::write(&path, b"not a zip").unwrap();
        assert_eq!(read(&path), JarMeta::default());
        assert_eq!(read(&dir.path().join("missing.jar")), JarMeta::default());
    }
}
