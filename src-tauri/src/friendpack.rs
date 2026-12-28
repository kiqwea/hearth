//! Сборка модов для друзей: те моды сервера, которые нужны игрокам, их
//! зависимости и, по желанию, «Замена OptiFine». Если сервер сделан из сборки
//! Hearth Launcher, друзьям идут все моды этой сборки (и клиентские тоже: у
//! владельца с ними всё работает), плюс то, что потом поставили на сервер.
//!
//! Два формата:
//! - `.mrpack` для Prism Launcher и Modrinth App: моды с Modrinth — ссылками с
//!   хэшами (лаунчер сам скачает их и загрузчик), остальные — файлами в
//!   `overrides/mods`. Внутри ещё `servers.dat`, чтобы сервер сразу был в списке.
//! - zip для TLauncher и других: папка `mods` с самими jar и инструкция.
//!
//! Мод не с Modrinth идёт игрокам, если в самом jar не написано, что он только
//! для сервера (`environment: server` у Fabric, `IGNORE_SERVER_VERSION` у Forge).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use ts_rs::TS;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::error::{Error, Result};
use crate::jarmeta::{self, JarMeta};
use crate::launcher::IndexEntry;
use crate::modrinth::{self, Version};
use crate::mods::{self, ClientSide};
use crate::net::{Checksum, Http};
use crate::providers::Loader;
use crate::servers::ServerMeta;

/// «Замена OptiFine»: производительность и шейдеры. Id на Modrinth и название.
pub const OPTIFINE_PACK: &[(&str, &str)] = &[
    ("AANobbMI", "Sodium"),
    ("YL57xq9U", "Iris Shaders"),
    ("NNAgCjsB", "Entity Culling"),
    ("5ZwdcRci", "ImmediatelyFast"),
    ("uXXizFIs", "FerriteCore"),
];

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum PackFormat {
    /// Prism Launcher, Modrinth App.
    Mrpack,
    /// TLauncher и любые другие: папка mods.
    Zip,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PackOptions {
    /// Добавить моды «игрокам по желанию».
    pub optional: bool,
    /// Добавить «Замену OptiFine».
    pub optifine: bool,
}

/// Что попало в сборку.
#[derive(Serialize, Clone, Debug, Default, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PackSummary {
    /// Названия модов в сборке.
    pub mods: Vec<String>,
    /// Что не попало и почему.
    pub skipped: Vec<String>,
    /// Сколько модов сервера «по желанию» (для подписи к галочке).
    pub optional_available: u32,
    /// Адрес сервера, который попадёт в список серверов (.mrpack).
    pub address: Option<String>,
    /// Моды не с Modrinth: лягут в сборку самими файлами.
    pub files: Vec<String>,
    /// Сборка Hearth Launcher, из которой сделан сервер: её моды идут друзьям целиком.
    pub instance: Option<String>,
}

/// Сборка лаунчера, из которой сделан сервер: друзьям — её моды.
#[derive(Debug, Clone)]
pub struct FromInstance {
    /// Название сборки (для подписи в интерфейсе).
    pub name: String,
    /// Папка `mods` сборки.
    pub mods_dir: PathBuf,
    /// `hearth-mods.json`: названия модов.
    pub index: HashMap<String, IndexEntry>,
}

/// Откуда берётся файл мода.
#[derive(Debug, Clone)]
enum Source {
    /// Скачивается с Modrinth. `local` — тот же файл на диске: в zip копируем его, а не качаем.
    Modrinth { url: String, sha1: String, sha512: Option<String>, size: u64, local: Option<PathBuf> },
    /// Файла нет на Modrinth: кладём его в сборку целиком.
    File(PathBuf),
}

/// Файл мода в сборке.
#[derive(Debug, Clone)]
struct PackFile {
    title: String,
    filename: String,
    source: Source,
}

impl PackFile {
    /// Файл версии: тот, что совпал по sha1 с файлом на диске, иначе основной.
    fn from_version(title: &str, v: &Version, sha1: Option<&str>, local: Option<PathBuf>) -> Option<Self> {
        let f = sha1
            .and_then(|h| v.files.iter().find(|f| f.hashes.sha1.as_deref() == Some(h)))
            .or_else(|| v.primary_file())?;
        Some(Self {
            title: title.to_string(),
            filename: f.filename.clone(),
            source: Source::Modrinth {
                url: f.url.clone(),
                sha1: f.hashes.sha1.clone()?,
                sha512: f.hashes.sha512.clone(),
                size: f.size,
                local,
            },
        })
    }

    fn file(title: &str, filename: &str, path: PathBuf) -> Self {
        Self { title: title.to_string(), filename: filename.to_string(), source: Source::File(path) }
    }

    fn is_file(&self) -> bool {
        matches!(self.source, Source::File(_))
    }
}

/// Jar из папки: имя, sha1 и метаданные.
struct Jar {
    file: String,
    sha1: String,
    meta: JarMeta,
}

impl Jar {
    /// Тот же мод (возможно, другой версии): общий id мода или проект Modrinth.
    fn same_mod(&self, other: &Jar, by_hash: &HashMap<String, Version>) -> bool {
        let project = |j: &Jar| by_hash.get(&j.sha1).map(|v| v.project_id.as_str());
        self.meta.mod_ids.iter().any(|id| other.meta.mod_ids.contains(id))
            || project(self).is_some_and(|p| project(other) == Some(p))
    }

    /// В самом jar написано, что он только для сервера.
    fn server_only(&self) -> bool {
        self.meta.fabric_environment.as_deref() == Some("server") || self.meta.display_test.as_deref() == Some("IGNORE_SERVER_VERSION")
    }
}

async fn scan_jars(dir: &Path) -> Result<Vec<Jar>> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<Vec<Jar>> {
        Ok(mods::scan(&dir)?
            .into_iter()
            .map(|(file, sha1, _)| Jar { meta: jarmeta::read(&dir.join(&file)), file, sha1 })
            .collect())
    })
    .await?
}

/// Название по имени файла: `sodium-0.6.jar` → `sodium-0.6`.
fn title_from_file(file: &str) -> String {
    if file.to_ascii_lowercase().ends_with(".jar") { file[..file.len() - 4].to_string() } else { file.to_string() }
}

/// Что уже лежит в сборке: проекты, файлы (sha1) и имена (чтобы два jar не
/// легли в `mods` под одним именем).
#[derive(Default)]
struct Taken {
    projects: HashSet<String>,
    hashes: HashSet<String>,
    names: HashSet<String>,
}

impl Taken {
    /// Кладёт файл в сборку, если такого ещё нет.
    fn push(&mut self, files: &mut Vec<PackFile>, file: PackFile, project: Option<&str>, sha1: Option<&str>) -> bool {
        if project.is_some_and(|p| self.projects.contains(p))
            || sha1.is_some_and(|h| self.hashes.contains(h))
            || self.names.contains(&file.filename.to_lowercase())
        {
            return false;
        }
        self.projects.extend(project.map(str::to_string));
        self.hashes.extend(sha1.map(str::to_string));
        if let Source::Modrinth { sha1, .. } = &file.source {
            self.hashes.insert(sha1.clone());
        }
        self.names.insert(file.filename.to_lowercase());
        files.push(file);
        true
    }
}

/// Собирает список: моды сборки лаунчера (если сервер из неё), моды сервера
/// для игроков, их зависимости, «Замена OptiFine».
async fn collect(
    http: &Http,
    meta: &ServerMeta,
    game_dir: &Path,
    opts: PackOptions,
    instance: Option<&FromInstance>,
) -> Result<(Vec<PackFile>, PackSummary)> {
    if !meta.loader.is_modded() {
        return Err(Error::invalid("Сборка для друзей нужна только серверам с модами: плагины Paper ставить игрокам не нужно"));
    }
    let folder = game_dir.join("mods");
    let list = mods::list(http, meta.loader, &meta.game_version, game_dir).await?;
    if !list.online {
        return Err(Error::Network("не удалось связаться с Modrinth".into()));
    }
    let server_jars = scan_jars(&folder).await?;
    let instance_jars = match instance {
        Some(inst) => scan_jars(&inst.mods_dir).await?,
        None => Vec::new(),
    };
    // Версии модов по хэшу: ссылки, sha512 и зависимости.
    let hashes: Vec<String> = server_jars.iter().chain(&instance_jars).map(|j| j.sha1.clone()).collect();
    let by_hash = modrinth::versions_by_hash(http, &hashes).await?;
    // Для зависимостей: версия проекта, которая уже лежит на диске (на сервере или в сборке).
    let mut on_disk: HashMap<String, (Version, String, PathBuf)> = HashMap::new();
    for (jars, dir) in [(&server_jars, folder.clone())].into_iter().chain(instance.map(|i| (&instance_jars, i.mods_dir.clone()))) {
        for jar in jars {
            if let Some(v) = by_hash.get(&jar.sha1) {
                on_disk.entry(v.project_id.clone()).or_insert_with(|| (v.clone(), jar.sha1.clone(), dir.join(&jar.file)));
            }
        }
    }

    let mut summary = PackSummary { instance: instance.map(|i| i.name.clone()), ..Default::default() };
    let mut files: Vec<PackFile> = Vec::new();
    let mut taken = Taken::default();
    let mut deps: Vec<String> = Vec::new();

    // Сборка лаунчера: всё, с чем играет владелец. Зависимости там уже есть.
    if let Some(inst) = instance {
        for own in &instance_jars {
            // Версии разошлись: друзья заходят на сервер, поэтому им нужна версия сервера.
            let on_server = server_jars.iter().find(|s| s.same_mod(own, &by_hash)).filter(|s| s.sha1 != own.sha1);
            let (jar, path) = match on_server {
                Some(s) => (s, folder.join(&s.file)),
                None => (own, inst.mods_dir.join(&own.file)),
            };
            // У файлов не с Modrinth лаунчер пишет в название имя файла: тогда лучше имя из jar.
            let entry = inst.index.get(&own.file);
            let index_title = entry.map(|e| e.title.trim().to_string()).filter(|t| !t.is_empty());
            let jar_name = jar.meta.name.as_ref().map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
            let title = if entry.is_some_and(|e| e.project_id.is_some()) { index_title.or(jar_name) } else { jar_name.or(index_title) }
                .unwrap_or_else(|| title_from_file(&jar.file));
            match by_hash.get(&jar.sha1) {
                Some(v) => {
                    if let Some(file) = PackFile::from_version(&title, v, Some(&jar.sha1), Some(path)) {
                        if taken.push(&mut files, file, Some(&v.project_id), Some(&jar.sha1)) && on_server.is_some() {
                            deps.extend(required(v));
                        }
                    }
                }
                None => {
                    taken.push(&mut files, PackFile::file(&title, &jar.file, path), None, Some(&jar.sha1));
                }
            }
        }
    }

    // Моды сервера, которых в сборке нет.
    let jar_of: HashMap<&str, &Jar> = server_jars.iter().map(|j| (j.file.as_str(), j)).collect();
    for item in &list.items {
        let Some(jar) = jar_of.get(item.file.as_str()) else { continue };
        // Защита ников (EasyAuth) и скины Ely.by работают только на сервере.
        if taken.hashes.contains(&jar.sha1) || item.nick_protection || item.ely_skins {
            continue;
        }
        let optional = item.client_side == ClientSide::Optional && !server_side_only(item.project_id.as_deref());
        if optional {
            summary.optional_available += 1;
        }
        let version = by_hash.get(&jar.sha1);
        let wanted = match item.client_side {
            ClientSide::Required => true,
            // Серверные оптимизации из пресета игрокам ни к чему, даже если автор пометил их «по желанию».
            ClientSide::Optional => opts.optional && optional,
            ClientSide::ServerOnly => false,
            // Нет данных Modrinth: решает сам jar.
            ClientSide::Unknown => !jar.server_only(),
        };
        if !wanted {
            continue;
        }
        let path = folder.join(&item.file);
        match version {
            Some(v) => {
                if let Some(file) = PackFile::from_version(&item.title, v, Some(&jar.sha1), Some(path)) {
                    if taken.push(&mut files, file, Some(&v.project_id), Some(&jar.sha1)) {
                        deps.extend(required(v));
                    }
                }
            }
            None => {
                taken.push(&mut files, PackFile::file(&item.title, &item.file, path), None, Some(&jar.sha1));
            }
        }
    }

    if opts.optifine {
        for (project, title) in OPTIFINE_PACK {
            if taken.projects.contains(*project) {
                continue;
            }
            match pick_client_version(http, meta, project).await? {
                Some(v) => {
                    if let Some(file) = PackFile::from_version(title, &v, None, None) {
                        if taken.push(&mut files, file, Some(&v.project_id), None) {
                            deps.extend(required(&v));
                        }
                    }
                }
                None => summary.skipped.push(format!("{title}: нет версии под {}", meta.game_version)),
            }
        }
    }

    // Зависимости (обычно Fabric API): берём версию с диска, если она там есть.
    let mut depth = 0;
    while !deps.is_empty() && depth < 4 {
        let mut next = Vec::new();
        for dep in std::mem::take(&mut deps) {
            if taken.projects.contains(&dep) {
                continue;
            }
            let (version, sha1, local) = match on_disk.get(&dep) {
                Some((v, sha1, path)) => (Some(v.clone()), Some(sha1.clone()), Some(path.clone())),
                None => (pick_client_version(http, meta, &dep).await?, None, None),
            };
            let Some(version) = version else {
                taken.projects.insert(dep.clone());
                summary.skipped.push(format!("Зависимость {dep}: нет версии под {}", meta.game_version));
                continue;
            };
            let title = modrinth::projects(http, &[dep.as_str()]).await?.into_iter().next().map(|p| p.title).unwrap_or(dep.clone());
            if let Some(file) = PackFile::from_version(&title, &version, sha1.as_deref(), local) {
                if taken.push(&mut files, file, Some(&dep), sha1.as_deref()) {
                    next.extend(required(&version));
                }
            }
            taken.projects.insert(dep);
        }
        deps = next;
        depth += 1;
    }

    files.sort_by_key(|f| f.title.to_lowercase());
    summary.mods = files.iter().map(|f| f.title.clone()).collect();
    summary.files = files.iter().filter(|f| f.is_file()).map(|f| f.title.clone()).collect();
    Ok((files, summary))
}

/// Моды, которые ускоряют сервер, но игрокам не нужны (пресет «Производительность» и C2ME).
fn server_side_only(project: Option<&str>) -> bool {
    project.is_some_and(|p| crate::presets::FABRIC_MODS.iter().any(|(id, _)| *id == p) || p == "VSNURh3q")
}

fn required(v: &Version) -> Vec<String> {
    v.dependencies
        .iter()
        .filter(|d| d.dependency_type == "required")
        .filter_map(|d| d.project_id.clone())
        .collect()
}

/// Клиентская версия проекта под версию игры: релиз или бета (у Sodium под
/// свежие версии часто только беты), но не альфа.
async fn pick_client_version(http: &Http, meta: &ServerMeta, project: &str) -> Result<Option<Version>> {
    let url = format!(
        "https://api.modrinth.com/v2/project/{project}/version?loaders=%5B%22{}%22%5D&game_versions=%5B%22{}%22%5D",
        meta.loader.modrinth_name(),
        meta.game_version
    );
    let versions: Vec<Version> = match http.get_json("Modrinth", &url).await {
        Ok(v) => v,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(versions
        .iter()
        .find(|v| v.version_type == "release")
        .or_else(|| versions.iter().find(|v| v.version_type == "beta"))
        .cloned())
}

/// Только посмотреть, что попадёт в сборку (без скачивания).
pub async fn preview(
    http: &Http,
    meta: &ServerMeta,
    game_dir: &Path,
    opts: PackOptions,
    instance: Option<&FromInstance>,
    address: Option<String>,
) -> Result<PackSummary> {
    let (_, mut summary) = collect(http, meta, game_dir, opts, instance).await?;
    summary.address = address;
    Ok(summary)
}

/// Собирает файл сборки в `dest`.
#[allow(clippy::too_many_arguments)]
pub async fn build(
    http: &Http,
    meta: &ServerMeta,
    game_dir: &Path,
    opts: PackOptions,
    instance: Option<&FromInstance>,
    format: PackFormat,
    dest: &Path,
    address: Option<String>,
) -> Result<PackSummary> {
    let (files, mut summary) = collect(http, meta, game_dir, opts, instance).await?;
    if files.is_empty() {
        return Err(Error::invalid("Игрокам ничего ставить не нужно: в сборку нечего положить"));
    }
    let loader_version = meta
        .loader_version
        .clone()
        .ok_or_else(|| Error::invalid("Сервер ещё не установлен: запустите его хотя бы раз"))?;

    // Файлы, которые лягут в архив целиком: в zip — все (с диска или из кэша
    // скачанных), в .mrpack — только моды не с Modrinth (в `overrides/mods`).
    let mut contents: Vec<(String, PathBuf)> = Vec::new();
    let cache = http.cache_dir().join("pack-mods");
    for f in &files {
        let path = match &f.source {
            Source::File(path) => path.clone(),
            Source::Modrinth { .. } if format == PackFormat::Mrpack => continue,
            Source::Modrinth { local: Some(p), .. } if p.is_file() => p.clone(),
            Source::Modrinth { url, sha1, .. } => {
                let path = cache.join(format!("{}-{}", &sha1[..12.min(sha1.len())], f.filename));
                if !path.is_file() {
                    http.download(url, &path, Some(&Checksum::Sha1(sha1.clone())), |_, _| {}).await?;
                }
                path
            }
        };
        let folder = if format == PackFormat::Mrpack { "overrides/mods" } else { "mods" };
        contents.push((format!("{folder}/{}", f.filename), path));
    }

    let name = format!("{} — моды", meta.name);
    let readme = readme(meta, &loader_version, &files, address.as_deref());
    let index = (format == PackFormat::Mrpack).then(|| mrpack_index(meta, &name, &loader_version, &files));
    let servers_dat = (format == PackFormat::Mrpack).then(|| address.as_deref().map(|a| servers_dat(&meta.name, a))).flatten();
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut part_name = dest.file_name().unwrap_or_default().to_os_string();
        part_name.push(".part");
        let part = dest.with_file_name(part_name);
        let result = (|| -> Result<()> {
            let mut zip = ZipWriter::new(std::io::BufWriter::new(std::fs::File::create(&part)?));
            let o = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            // Jar уже сжаты: второй раз жать — только время терять.
            let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            if let Some(index) = &index {
                zip.start_file("modrinth.index.json", o)?;
                zip.write_all(serde_json::to_string_pretty(index).expect("json").as_bytes())?;
                if let Some(dat) = &servers_dat {
                    zip.start_file("overrides/servers.dat", o)?;
                    zip.write_all(dat)?;
                }
            } else {
                zip.start_file("КАК УСТАНОВИТЬ.txt", o)?;
                zip.write_all(readme.as_bytes())?;
                zip.add_directory("mods/", o)?;
            }
            for (name, path) in &contents {
                zip.start_file(name.as_str(), stored)?;
                std::io::copy(&mut std::fs::File::open(path)?, &mut zip)?;
            }
            zip.finish()?.flush()?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        if let Err(e) = crate::fsx::rename_with_retry_sync(&part, &dest) {
            let _ = std::fs::remove_file(&part);
            return Err(e.into());
        }
        Ok(())
    })
    .await??;
    summary.address = address;
    Ok(summary)
}

/// `modrinth.index.json` по спецификации формата `.mrpack` (formatVersion 1).
/// Моды не с Modrinth сюда не входят: они лежат в `overrides/mods`.
fn mrpack_index(meta: &ServerMeta, name: &str, loader_version: &str, files: &[PackFile]) -> serde_json::Value {
    let files: Vec<serde_json::Value> = files
        .iter()
        .filter_map(|f| {
            let Source::Modrinth { url, sha1, sha512, size, .. } = &f.source else { return None };
            let mut hashes = BTreeMap::new();
            hashes.insert("sha1", sha1.clone());
            if let Some(h) = sha512 {
                hashes.insert("sha512", h.clone());
            }
            Some(json!({
                "path": format!("mods/{}", f.filename),
                "hashes": hashes,
                "env": { "client": "required", "server": "unsupported" },
                "downloads": [url],
                "fileSize": size,
            }))
        })
        .collect();
    json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": chrono::Local::now().format("%Y.%m.%d-%H%M").to_string(),
        "name": name,
        "summary": format!("Моды для сервера «{}». Собрано в Hearth.", meta.name),
        "files": files,
        "dependencies": { "minecraft": meta.game_version, mrpack_loader(meta.loader): loader_version },
    })
}

/// Ключ загрузчика в `dependencies` формата `.mrpack`.
fn mrpack_loader(loader: Loader) -> &'static str {
    match loader {
        Loader::NeoForge => "neoforge",
        Loader::Forge => "forge",
        _ => "fabric-loader",
    }
}

fn readme(meta: &ServerMeta, loader_version: &str, files: &[PackFile], address: Option<&str>) -> String {
    let game = &meta.game_version;
    let name = meta.loader.display_name();
    let (version_word, installer) = match meta.loader {
        Loader::NeoForge => ("версия", "https://neoforged.net/"),
        Loader::Forge => ("версия", "https://files.minecraftforge.net/"),
        _ => ("загрузчик", "https://fabricmc.net/use/installer/"),
    };
    let mut lines = vec![
        format!("Моды для сервера «{}»", meta.name),
        String::new(),
        format!("1. Установите {name} для Minecraft {game} ({version_word} {loader_version} или новее)."),
        format!("   TLauncher: выберите в списке версий «{name} {game}»."),
        format!("   Обычный лаунчер: скачайте установщик с {installer}"),
        "2. Откройте папку игры (.minecraft) и положите все файлы из папки mods этого архива".into(),
        r"   в папку .minecraft\mods (если её нет, создайте).".into(),
        format!("3. Запустите игру с версией {name} {game}."),
    ];
    if let Some(address) = address {
        lines.push(String::new());
        lines.push(format!("Адрес сервера: {address}"));
    }
    lines.push(String::new());
    lines.push("Моды в сборке:".into());
    lines.extend(files.iter().map(|f| format!("  - {}", f.title)));
    lines.push(String::new());
    lines.join("\r\n")
}

/// `servers.dat` (несжатый NBT) с одним сервером: он появится в списке серверов.
pub fn servers_dat(name: &str, address: &str) -> Vec<u8> {
    fn put_str(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u16).to_be_bytes());
        out.extend_from_slice(s.as_bytes());
    }
    let mut out = vec![0x0A]; // корневой TAG_Compound
    put_str(&mut out, "");
    out.push(0x09); // TAG_List "servers"
    put_str(&mut out, "servers");
    out.push(0x0A); // из TAG_Compound
    out.extend_from_slice(&1i32.to_be_bytes());
    for (key, value) in [("name", name), ("ip", address)] {
        out.push(0x08); // TAG_String
        put_str(&mut out, key);
        put_str(&mut out, value);
    }
    out.push(0x00); // конец сервера
    out.push(0x00); // конец корня
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_dat_layout() {
        let dat = servers_dat("Мой", "play.example.net");
        assert_eq!(&dat[..3], &[0x0A, 0, 0]);
        assert_eq!(dat[3], 0x09);
        assert_eq!(&dat[4..6], &[0, 7]);
        assert_eq!(&dat[6..13], b"servers");
        assert_eq!(dat[13], 0x0A);
        assert_eq!(&dat[14..18], &[0, 0, 0, 1]);
        assert!(dat.windows("Мой".len()).any(|w| w == "Мой".as_bytes()));
        assert!(dat.windows(16).any(|w| w == b"play.example.net"));
        assert_eq!(&dat[dat.len() - 2..], &[0, 0]);
    }

    fn modrinth_file(title: &str, filename: &str, sha1: &str) -> PackFile {
        PackFile {
            title: title.into(),
            filename: filename.into(),
            source: Source::Modrinth { url: format!("https://cdn/{filename}"), sha1: sha1.into(), sha512: None, size: 1, local: None },
        }
    }

    #[test]
    fn taken_skips_duplicates() {
        let mut taken = Taken::default();
        let mut files = Vec::new();
        assert!(taken.push(&mut files, modrinth_file("A", "a.jar", "h1"), Some("pA"), Some("h1")));
        // Тот же проект другой версией, тот же файл по хэшу, то же имя файла.
        assert!(!taken.push(&mut files, modrinth_file("A2", "a2.jar", "h2"), Some("pA"), Some("h2")));
        assert!(!taken.push(&mut files, PackFile::file("копия", "copy.jar", "x".into()), None, Some("h1")));
        assert!(!taken.push(&mut files, PackFile::file("B", "A.JAR", "x".into()), None, Some("h3")));
        assert!(taken.push(&mut files, PackFile::file("C", "c.jar", "x".into()), None, Some("h4")));
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn mrpack_index_leaves_files_to_overrides() {
        let meta: ServerMeta = serde_json::from_value(json!({
            "id": "x", "name": "Тест", "loader": "neoforge", "gameVersion": "26.1.2",
            "memoryMb": 2048, "port": 25565, "eulaAcceptedAt": null, "createdAt": "2026-11-23T00:00:00Z"
        }))
        .unwrap();
        let files = [modrinth_file("A", "a.jar", "h1"), PackFile::file("Свой мод", "own.jar", "own.jar".into())];
        let index = mrpack_index(&meta, "n", "26.1.2.130", &files);
        let listed = index["files"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["path"], "mods/a.jar");
        assert_eq!(index["dependencies"]["neoforge"], "26.1.2.130");
    }

    /// Сборка для друзей из настоящих сборок Hearth Launcher (сервер пустой):
    /// `cargo test --lib live_instance_packs -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn live_instance_packs() {
        let root = crate::launcher::default_root().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let http = Http::new(dir.path().join("cache")).unwrap();
        for (id, format) in [("bmc6", PackFormat::Mrpack), ("test-1.21.4-fabric", PackFormat::Zip)] {
            let Ok(inst_dir) = crate::launcher::instance_dir(&root, id) else {
                println!("{id}: сборки нет");
                continue;
            };
            let inst = crate::launcher::instance(&root, id).unwrap();
            let game = dir.path().join(id);
            std::fs::create_dir_all(game.join("mods")).unwrap();
            let meta: ServerMeta = serde_json::from_value(json!({
                "id": id, "name": inst.name, "loader": inst.loader, "gameVersion": inst.game_version,
                "loaderVersion": inst.loader_version, "memoryMb": 2048, "port": 25565, "eulaAcceptedAt": null,
                "createdAt": "2026-11-23T00:00:00Z"
            }))
            .unwrap();
            let from = FromInstance { name: inst.name.clone(), mods_dir: inst_dir.join("mods"), index: crate::launcher::mod_index(&inst_dir) };
            let opts = PackOptions { optional: true, optifine: false };
            let started = std::time::Instant::now();
            let dest = dir.path().join(format!("{id}.pack"));
            let summary = build(&http, &meta, &game, opts, Some(&from), format, &dest, Some("play.example.net".into())).await.unwrap();
            let size = std::fs::metadata(&dest).unwrap().len();
            println!(
                "{id}: модов {}, из них файлами {}, {} МБ, {:.1} с; пропущено: {:?}\n  файлами: {:?}",
                summary.mods.len(),
                summary.files.len(),
                size / 1_000_000,
                started.elapsed().as_secs_f32(),
                summary.skipped,
                summary.files
            );
            assert_eq!(summary.mods.len() as u32, inst.mod_count, "все моды сборки в сборке для друзей");
            let mut archive = zip::ZipArchive::new(std::fs::File::open(&dest).unwrap()).unwrap();
            let names: Vec<String> = archive.file_names().filter_map(|n| n.ok().map(|n| n.to_string())).collect();
            if format == PackFormat::Mrpack {
                let mut index = String::new();
                std::io::Read::read_to_string(&mut archive.by_name("modrinth.index.json").unwrap(), &mut index).unwrap();
                let index: serde_json::Value = serde_json::from_str(&index).unwrap();
                let linked = index["files"].as_array().unwrap().len();
                let overrides = names.iter().filter(|n| n.starts_with("overrides/mods/")).count();
                assert_eq!(linked + overrides, summary.mods.len());
                assert_eq!(overrides, summary.files.len());
            } else {
                assert_eq!(names.iter().filter(|n| n.starts_with("mods/") && n.ends_with(".jar")).count(), summary.mods.len());
            }
        }
    }

    #[tokio::test]
    #[ignore]
    async fn live_build_packs() {
        let dir = tempfile::tempdir().unwrap();
        let http = Http::new(dir.path().join("cache")).unwrap();
        let game = dir.path().join("server");
        // Simple Voice Chat нужен игрокам и тянет Fabric API? Ставим заведомо клиентский мод и серверный.
        for project in ["9eGKb6K1", "gvQqBUqZ"] {
            mods::install(&http, Loader::Fabric, "26.3", &game, project, true).await.unwrap();
        }
        let meta: ServerMeta = serde_json::from_value(json!({
            "id": "x", "name": "Тест", "loader": "fabric", "gameVersion": "26.3", "loaderVersion": "0.20.1",
            "memoryMb": 2048, "port": 25565, "eulaAcceptedAt": null, "createdAt": "2026-11-23T00:00:00Z"
        }))
        .unwrap();
        let opts = PackOptions { optional: true, optifine: true };
        let summary = preview(&http, &meta, &game, opts, None, None).await.unwrap();
        println!("{summary:#?}");
        assert!(summary.mods.iter().any(|m| m.contains("Voice")), "мод «по желанию» в сборке");
        assert!(summary.mods.iter().any(|m| m == "Sodium"), "замена OptiFine");
        assert!(!summary.mods.iter().any(|m| m == "Lithium"), "серверная оптимизация не попала");

        let mrpack = dir.path().join("pack.mrpack");
        build(&http, &meta, &game, opts, None, PackFormat::Mrpack, &mrpack, Some("play.example.net".into())).await.unwrap();
        let mut archive = zip::ZipArchive::new(std::fs::File::open(&mrpack).unwrap()).unwrap();
        let mut index = String::new();
        std::io::Read::read_to_string(&mut archive.by_name("modrinth.index.json").unwrap(), &mut index).unwrap();
        let index: serde_json::Value = serde_json::from_str(&index).unwrap();
        assert_eq!(index["dependencies"]["fabric-loader"], "0.20.1");
        assert!(index["files"].as_array().unwrap().iter().all(|f| f["hashes"]["sha512"].is_string()));
        assert!(archive.by_name("overrides/servers.dat").is_ok());

        let zip_path = dir.path().join("pack.zip");
        build(&http, &meta, &game, opts, None, PackFormat::Zip, &zip_path, None).await.unwrap();
        let archive = zip::ZipArchive::new(std::fs::File::open(&zip_path).unwrap()).unwrap();
        let names: Vec<String> = archive.file_names().filter_map(|n| n.ok().map(|n| n.to_string())).collect();
        println!("{names:?}");
        assert!(names.iter().any(|n| n.starts_with("mods/sodium")));
        assert!(names.iter().any(|n| n == "КАК УСТАНОВИТЬ.txt"));
    }
}
