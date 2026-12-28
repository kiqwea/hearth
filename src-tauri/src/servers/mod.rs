//! Серверы на диске: `servers/<id>/server.json` (метаданные) и `servers/<id>/server/`
//! (файлы самого Minecraft).

pub mod properties;

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::error::{Error, Result};
use crate::fsx;
use crate::providers::Loader;
pub use properties::Properties;

const META_FILE: &str = "server.json";
/// Порядок серверов в списке слева: id по порядку. Лежит в папке серверов.
const ORDER_FILE: &str = "order.json";
const GAME_DIR: &str = "server";
const SCHEMA: u32 = 1;
pub const DEFAULT_PORT: u16 = 25565;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum Edition {
    #[default]
    Java,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum GameMode {
    Survival,
    Creative,
    Adventure,
    Spectator,
}

impl GameMode {
    pub fn as_property(self) -> &'static str {
        match self {
            GameMode::Survival => "survival",
            GameMode::Creative => "creative",
            GameMode::Adventure => "adventure",
            GameMode::Spectator => "spectator",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum Difficulty {
    Peaceful,
    Easy,
    Normal,
    Hard,
}

impl Difficulty {
    pub fn as_property(self) -> &'static str {
        match self {
            Difficulty::Peaceful => "peaceful",
            Difficulty::Easy => "easy",
            Difficulty::Normal => "normal",
            Difficulty::Hard => "hard",
        }
    }
}

fn schema_v1() -> u32 {
    SCHEMA
}

/// Содержимое `server.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ServerMeta {
    #[serde(default = "schema_v1")]
    pub schema: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub edition: Edition,
    pub loader: Loader,
    pub game_version: String,
    /// Сборка Paper или версия загрузчика Fabric. Заполняется при установке.
    #[serde(default)]
    pub loader_version: Option<String>,
    /// Имя jar в папке сервера. Заполняется при установке.
    #[serde(default)]
    pub jar: Option<String>,
    #[serde(default)]
    pub java_major: Option<u32>,
    pub memory_mb: u32,
    pub port: u16,
    #[serde(default)]
    pub jvm_flags: Vec<String>,
    #[serde(default)]
    pub installed: bool,
    pub eula_accepted_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// Постоянный адрес для друзей через playit.gg. `null`: доступ не включён.
    #[serde(default)]
    pub playit: Option<PlayitTunnel>,
    /// Доступ для друзей напрямую: Hearth открывает порт на роутере (UPnP).
    #[serde(default)]
    pub direct_access: bool,
    /// Пиратский режим: вход с нелицензионных клиентов (`online-mode=false`).
    #[serde(default)]
    pub pirate_mode: bool,
    /// Файл плагина/мода авторизации, который поставил Hearth (чтобы убрать его
    /// при выключении режима). `null` — авторизации нет.
    #[serde(default)]
    pub auth_plugin: Option<String>,
    /// AuthMe уже переключён на русский язык.
    #[serde(default)]
    pub auth_lang_set: bool,
    /// Пользователь хочет защиту ников паролем. Если плагин ещё не стоит
    /// (`auth_plugin` пуст), Hearth поставит его при установке сервера.
    #[serde(default)]
    pub nick_protection: bool,
    /// Файл плагина или мода скинов Ely.by, который поставил Hearth. `null` — не стоит.
    #[serde(default)]
    pub skin_plugin: Option<String>,
    /// Пользователь хочет скины Ely.by. Если плагин ещё не стоит, Hearth
    /// поставит его при установке сервера.
    #[serde(default)]
    pub ely_skins: bool,
    /// Резервные копии мира по расписанию.
    #[serde(default)]
    pub auto_backup: AutoBackup,
    /// Выключать сервер, если на нём никого нет столько минут. 0 — не выключать.
    #[serde(default)]
    pub auto_stop_minutes: u32,
    /// Запускать этот сервер, когда запускается Hearth (удобно вместе с автозапуском Hearth).
    #[serde(default)]
    pub start_with_app: bool,
    /// Ставить загрузчик именно этой версии (сервер из сборки лаунчера: как у
    /// игроков). `null` — последняя. Сбрасывается, когда сервер обновляют.
    #[serde(default)]
    pub pinned_loader_version: Option<String>,
    /// Id сборки Hearth Launcher, из которой сделан сервер. `null` — обычный сервер.
    #[serde(default)]
    pub launcher_instance: Option<String>,
}

/// Автобэкап: пока сервер работает и на нём кто-то играл, раз в `every_minutes`
/// Hearth делает копию мира и хранит `keep` последних автоматических копий.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, TS)]
#[serde(rename_all = "camelCase", default)]
#[ts(export)]
pub struct AutoBackup {
    pub enabled: bool,
    pub every_minutes: u32,
    pub keep: u32,
}

impl Default for AutoBackup {
    fn default() -> Self {
        Self { enabled: true, every_minutes: 60, keep: 10 }
    }
}

impl AutoBackup {
    pub fn validate(self) -> Result<Self> {
        if !(15..=7 * 24 * 60).contains(&self.every_minutes) {
            return Err(Error::invalid("Бэкап можно делать не чаще раза в 15 минут и не реже раза в неделю"));
        }
        if !(1..=100).contains(&self.keep) {
            return Err(Error::invalid("Хранить можно от 1 до 100 копий"));
        }
        Ok(self)
    }
}

pub fn validate_auto_stop(minutes: u32) -> Result<u32> {
    if minutes != 0 && !(5..=24 * 60).contains(&minutes) {
        return Err(Error::invalid("Автовыключение: от 5 минут до суток"));
    }
    Ok(minutes)
}

/// Туннель playit этого сервера. Создаётся один раз и не меняется между запусками.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PlayitTunnel {
    pub tunnel_id: String,
    /// Порт, на который туннель ведёт игроков. Если порт сервера поменяли,
    /// Hearth перенастроит туннель при следующем запуске.
    pub local_port: u16,
    pub created_at: DateTime<Utc>,
}

#[derive(Deserialize, Clone, Debug, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct CreateServerRequest {
    pub name: String,
    pub loader: Loader,
    pub game_version: String,
    pub memory_mb: u32,
    pub port: Option<u16>,
    pub game_mode: GameMode,
    pub difficulty: Difficulty,
    pub max_players: u32,
    pub seed: Option<String>,
    /// Пользователь прочитал и принял EULA Mojang в мастере.
    pub eula_accepted: bool,
    /// Сразу разрешить вход с пиратских клиентов.
    #[serde(default)]
    pub pirate_mode: bool,
    /// В пиратском режиме: защитить ники паролем (AuthMe/EasyAuth).
    #[serde(default)]
    pub nick_protection: bool,
    /// В пиратском режиме: скины игроков с Ely.by (SkinsRestorer/SkinRestorer).
    #[serde(default)]
    pub ely_skins: bool,
}

/// Изменение метаданных из настроек сервера. `None` = не менять.
#[derive(Deserialize, Clone, Debug, Default, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ServerPatch {
    #[ts(optional)]
    pub name: Option<String>,
    #[ts(optional)]
    pub memory_mb: Option<u32>,
    #[ts(optional)]
    pub auto_backup: Option<AutoBackup>,
    #[ts(optional)]
    pub auto_stop_minutes: Option<u32>,
    #[ts(optional)]
    pub start_with_app: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export)]
pub struct PropertyEntry {
    pub key: String,
    pub value: String,
}

pub fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::invalid("Введите название сервера"));
    }
    if name.chars().count() > 64 {
        return Err(Error::invalid("Название слишком длинное (до 64 символов)"));
    }
    Ok(name.to_string())
}

pub fn validate_memory(mb: u32) -> Result<u32> {
    if !(512..=65536).contains(&mb) {
        return Err(Error::invalid("Память для сервера должна быть от 512 МБ до 64 ГБ"));
    }
    Ok(mb)
}

/// id сервера идёт в путь к папке, поэтому разрешаем только безопасные символы.
pub fn validate_id(id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(Error::ServerNotFound(id.to_string()))
    }
}

/// Читаемое имя папки: латиница из названия плюс случайный хвост.
pub fn make_id(name: &str) -> String {
    let mut slug = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 24 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "server" } else { slug };
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..6];
    format!("{slug}-{suffix}")
}

#[derive(Clone, Debug)]
pub struct ServerStore {
    root: PathBuf,
    /// Чтение, правка и запись `server.json` идут по одной (см. `modify`).
    meta_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
}

/// Имя папки мира (`level-name`): одна обычная папка внутри папки сервера.
/// Иначе замена мира удалила бы не то (`.` — это вся папка сервера).
pub fn validate_level_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c));
    if ok { Ok(()) } else { Err(Error::invalid(format!("Имя папки мира «{name}» не подходит: нужно простое имя папки, без путей"))) }
}

impl ServerStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root, meta_lock: Default::default() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Резервные копии мира: `servers/<id>/backups/`.
    pub fn backups_dir(&self, id: &str) -> PathBuf {
        self.server_root(id).join("backups")
    }

    /// Временная папка для распаковки мира при восстановлении и импорте.
    pub fn staging_dir(&self, id: &str) -> PathBuf {
        self.server_root(id).join("world-import.tmp")
    }

    pub fn server_root(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    /// Папка с файлами Minecraft (рабочая директория процесса).
    pub fn game_dir(&self, id: &str) -> PathBuf {
        self.server_root(id).join(GAME_DIR)
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.server_root(id).join(META_FILE)
    }

    fn properties_path(&self, id: &str) -> PathBuf {
        self.game_dir(id).join("server.properties")
    }

    pub fn list(&self) -> Vec<ServerMeta> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut list: Vec<ServerMeta> = entries
            .flatten()
            .filter(|e| e.path().join(META_FILE).is_file())
            .filter_map(|e| {
                let id = e.file_name().to_string_lossy().into_owned();
                match self.load(&id) {
                    Ok(meta) => Some(meta),
                    Err(err) => {
                        tracing::warn!("Пропускаю сервер {id}: {err}");
                        None
                    }
                }
            })
            .collect();
        // Сначала в порядке, который выбрал пользователь; новые (ещё не в списке) — в конце по дате создания.
        let order = self.order();
        let position = |id: &str| order.iter().position(|o| o == id).unwrap_or(usize::MAX);
        list.sort_by(|a, b| position(&a.id).cmp(&position(&b.id)).then(a.created_at.cmp(&b.created_at)));
        list
    }

    fn order(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join(ORDER_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Запоминает порядок серверов в списке. Неизвестные id отбрасываются.
    pub async fn set_order(&self, ids: &[String]) -> Result<()> {
        let mut order: Vec<String> = Vec::new();
        for id in ids {
            validate_id(id)?;
            if self.meta_path(id).is_file() && !order.contains(id) {
                order.push(id.clone());
            }
        }
        tokio::fs::create_dir_all(&self.root).await?;
        let data = serde_json::to_vec_pretty(&order).expect("order serializes");
        fsx::write_atomic(&self.root.join(ORDER_FILE), &data).await?;
        Ok(())
    }

    pub fn load(&self, id: &str) -> Result<ServerMeta> {
        validate_id(id)?;
        let text = match std::fs::read_to_string(self.meta_path(id)) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::ServerNotFound(id.to_string()))
            }
            Err(e) => return Err(e.into()),
        };
        let mut meta: ServerMeta = serde_json::from_str(&text).map_err(|e| Error::Parse {
            service: "server.json".into(),
            message: e.to_string(),
        })?;
        // Папка главнее записанного id: её могли переименовать вручную.
        meta.id = id.to_string();
        Ok(meta)
    }

    /// Меняет в `server.json` только то, что меняет `change`: файл читается прямо
    /// перед записью. Долгие операции (установка, проверка роутера) не должны
    /// записывать метаданные, прочитанные в начале: за это время пользователь мог
    /// поменять настройки.
    pub async fn modify(&self, id: &str, change: impl FnOnce(&mut ServerMeta)) -> Result<ServerMeta> {
        let _lock = self.meta_lock.lock().await;
        let mut meta = self.load(id)?;
        change(&mut meta);
        self.save(&meta).await?;
        Ok(meta)
    }

    /// Записывает метаданные целиком. Для правок существующего сервера — `modify`.
    pub async fn save(&self, meta: &ServerMeta) -> Result<()> {
        validate_id(&meta.id)?;
        // Сервер могли удалить, пока шла долгая операция: папка не должна появиться снова.
        if !self.server_root(&meta.id).is_dir() {
            return Err(Error::ServerNotFound(meta.id.clone()));
        }
        let data = serde_json::to_vec_pretty(meta).expect("meta serializes");
        fsx::write_atomic(&self.meta_path(&meta.id), &data).await?;
        Ok(())
    }

    pub async fn create(&self, req: CreateServerRequest) -> Result<ServerMeta> {
        if !req.eula_accepted {
            return Err(Error::EulaNotAccepted);
        }
        let name = validate_name(&req.name)?;
        let memory_mb = validate_memory(req.memory_mb)?;
        let game_version = req.game_version.trim().to_string();
        if game_version.is_empty() {
            return Err(Error::invalid("Выберите версию игры"));
        }
        if !(1..=1000).contains(&req.max_players) {
            return Err(Error::invalid("Количество слотов должно быть от 1 до 1000"));
        }
        let port = req.port.unwrap_or(DEFAULT_PORT);
        if port < 1024 {
            return Err(Error::invalid("Порт должен быть от 1024 до 65535"));
        }

        let id = make_id(&name);
        let now = Utc::now();
        let meta = ServerMeta {
            schema: SCHEMA,
            id: id.clone(),
            name: name.clone(),
            edition: Edition::Java,
            loader: req.loader,
            game_version,
            loader_version: None,
            jar: None,
            java_major: None,
            memory_mb,
            port,
            jvm_flags: Vec::new(),
            installed: false,
            eula_accepted_at: Some(now),
            created_at: now,
            playit: None,
            direct_access: false,
            pirate_mode: req.pirate_mode,
            auth_plugin: None,
            auth_lang_set: false,
            // Для Vanilla, NeoForge и Forge Hearth защиту ников не ставит.
            nick_protection: req.pirate_mode && req.nick_protection && crate::pirate::auth_plugin_for(req.loader).is_some(),
            skin_plugin: None,
            ely_skins: req.pirate_mode && req.ely_skins && crate::skins::skin_plugin_for(req.loader).is_some(),
            auto_backup: AutoBackup::default(),
            auto_stop_minutes: 0,
            start_with_app: false,
            pinned_loader_version: None,
            launcher_instance: None,
        };

        let game_dir = self.game_dir(&id);
        tokio::fs::create_dir_all(&game_dir).await?;

        let mut props = Properties::default();
        props.set("motd", &name);
        props.set("server-port", &port.to_string());
        props.set("gamemode", req.game_mode.as_property());
        props.set("difficulty", req.difficulty.as_property());
        props.set("max-players", &req.max_players.to_string());
        props.set("level-seed", req.seed.as_deref().unwrap_or("").trim());
        props.set("online-mode", if req.pirate_mode { "false" } else { "true" });
        if req.pirate_mode {
            // Пиратские клиенты не подписывают чат: без этого им нельзя писать сообщения.
            props.set("enforce-secure-profile", "false");
        }
        // Новые версии Minecraft (26.x) по умолчанию включают белый список,
        // и друзья не могут зайти. Hearth рассчитан на игру с друзьями,
        // поэтому выключаем его явно; включить можно в настройках сервера.
        props.set("white-list", "false");
        props.set("enable-rcon", "false");
        fsx::write_atomic(&self.properties_path(&id), props.to_text().as_bytes()).await?;
        write_eula(&game_dir, now).await?;

        self.save(&meta).await?;
        Ok(meta)
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        let dir = self.server_root(id);
        if !dir.join(META_FILE).is_file() {
            return Err(Error::ServerNotFound(id.to_string()));
        }
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    pub fn read_properties(&self, id: &str) -> Result<Properties> {
        validate_id(id)?;
        match std::fs::read(self.properties_path(id)) {
            Ok(bytes) => Ok(Properties::parse_bytes(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Properties::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn write_properties(&self, id: &str, props: &Properties) -> Result<()> {
        validate_id(id)?;
        fsx::write_atomic(&self.properties_path(id), props.to_text().as_bytes()).await?;
        Ok(())
    }
}

/// eula.txt пишем только после того, как пользователь принял EULA в мастере.
pub async fn write_eula(game_dir: &Path, accepted_at: DateTime<Utc>) -> Result<()> {
    let text = format!(
        "#By changing the setting below to TRUE you are indicating your agreement to our EULA (https://aka.ms/MinecraftEULA).\n#Accepted by the user in Hearth at {}\neula=true\n",
        accepted_at.to_rfc3339()
    );
    fsx::write_atomic(&game_dir.join("eula.txt"), text.as_bytes()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str) -> CreateServerRequest {
        CreateServerRequest {
            name: name.into(),
            loader: Loader::Paper,
            game_version: "26.3".into(),
            memory_mb: 4096,
            port: None,
            game_mode: GameMode::Survival,
            difficulty: Difficulty::Normal,
            max_players: 10,
            seed: Some("12345".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        }
    }

    #[test]
    fn id_is_safe_for_paths() {
        let id = make_id("Сервер с друзьями!");
        assert!(id.starts_with("server-"));
        validate_id(&id).unwrap();
        assert!(make_id("My Cool SMP").starts_with("my-cool-smp-"));
        assert!(validate_id("..\\evil").is_err());
        assert!(validate_id("a/b").is_err());
    }

    #[tokio::test]
    async fn create_writes_meta_properties_and_eula() {
        let dir = tempfile::tempdir().unwrap();
        let store = ServerStore::new(dir.path().to_path_buf());
        let meta = store.create(request("Тест")).await.unwrap();

        assert_eq!(store.list(), vec![meta.clone()]);
        let props = store.read_properties(&meta.id).unwrap();
        assert_eq!(props.get("motd"), Some("Тест"));
        assert_eq!(props.get("server-port"), Some("25565"));
        assert_eq!(props.get("level-seed"), Some("12345"));
        assert_eq!(props.get("white-list"), Some("false"));
        let eula = std::fs::read_to_string(store.game_dir(&meta.id).join("eula.txt")).unwrap();
        assert!(eula.contains("eula=true"));

        store.delete(&meta.id).await.unwrap();
        assert!(store.list().is_empty());
    }

    #[tokio::test]
    async fn modify_keeps_other_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = ServerStore::new(dir.path().to_path_buf());
        let id = store.create(request("Старое")).await.unwrap().id;
        store.modify(&id, |m| m.name = "Новое".into()).await.unwrap();
        let meta = store.modify(&id, |m| m.installed = true).await.unwrap();
        assert_eq!((meta.name.as_str(), meta.installed), ("Новое", true));
        assert_eq!(store.load(&id).unwrap(), meta);

        // Удалённый сервер не воскресает от запоздалой записи.
        store.delete(&id).await.unwrap();
        assert!(matches!(store.save(&meta).await, Err(Error::ServerNotFound(_))));
        assert!(!store.server_root(&id).exists());
    }

    #[test]
    fn level_names() {
        for ok in ["world", "Мой мир", "world-2"] {
            validate_level_name(ok).unwrap();
        }
        for bad in ["", ".", "..", "a/b", "a\\b", "C:", "мир."] {
            assert!(validate_level_name(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn list_follows_chosen_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = ServerStore::new(dir.path().to_path_buf());
        let a = store.create(request("А")).await.unwrap();
        let b = store.create(CreateServerRequest { port: Some(25570), ..request("Б") }).await.unwrap();
        let c = store.create(CreateServerRequest { port: Some(25571), ..request("В") }).await.unwrap();
        let ids = |list: Vec<ServerMeta>| list.into_iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(ids(store.list()), [a.id.clone(), b.id.clone(), c.id.clone()]);

        // Чужие и повторные id отбрасываются, не упомянутый сервер идёт в конец.
        store.set_order(&[c.id.clone(), "ghost".into(), a.id.clone(), c.id.clone()]).await.unwrap();
        assert_eq!(ids(store.list()), [c.id.clone(), a.id.clone(), b.id.clone()]);
        assert!(store.set_order(&["../evil".into()]).await.is_err());

        store.delete(&c.id).await.unwrap();
        assert_eq!(ids(store.list()), [a.id, b.id]);
    }

    #[tokio::test]
    async fn create_in_pirate_mode() {
        let dir = tempfile::tempdir().unwrap();
        let store = ServerStore::new(dir.path().to_path_buf());
        let meta = store
            .create(CreateServerRequest { pirate_mode: true, nick_protection: true, ..request("Пираты") })
            .await
            .unwrap();
        assert!(meta.pirate_mode && meta.nick_protection && meta.auth_plugin.is_none());
        let props = store.read_properties(&meta.id).unwrap();
        assert_eq!(props.get("online-mode"), Some("false"));
        assert_eq!(props.get("enforce-secure-profile"), Some("false"));

        // Vanilla: защиты ников не бывает, даже если её попросили.
        let vanilla = store
            .create(CreateServerRequest { pirate_mode: true, nick_protection: true, loader: Loader::Vanilla, ..request("Ваниль") })
            .await
            .unwrap();
        assert!(vanilla.pirate_mode && !vanilla.nick_protection);

        // Без пиратского режима защита не включается.
        let normal = store.create(CreateServerRequest { nick_protection: true, ..request("Обычный") }).await.unwrap();
        assert!(!normal.pirate_mode && !normal.nick_protection);
        assert_eq!(store.read_properties(&normal.id).unwrap().get("online-mode"), Some("true"));
    }

    #[tokio::test]
    async fn create_requires_eula() {
        let dir = tempfile::tempdir().unwrap();
        let store = ServerStore::new(dir.path().to_path_buf());
        let mut req = request("x");
        req.eula_accepted = false;
        assert!(matches!(store.create(req).await, Err(Error::EulaNotAccepted)));
        assert!(store.list().is_empty());
    }
}
