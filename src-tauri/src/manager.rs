//! Управление серверами: установка, запуск, остановка, консоль.
//!
//! Правила, которые здесь соблюдаются:
//! - сервер останавливается только командой `stop` с ожиданием сохранения мира;
//!   принудительное завершение — отдельная операция `kill`;
//! - процесс привязан к Job Object, чтобы не пережить падение Hearth;
//! - перед запуском проверяется, свободен ли порт.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use crate::watchdog::{Guarded, Watchdog};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{oneshot, watch};
use ts_rs::TS;

use crate::error::{Error, Result};
use crate::events::{
    BackupsEvent, ConsoleEvent, Event, EventSink, InstallEvent, InstallProgress, InstallStage, StatusEvent, TrialEvent,
};
use crate::java::{self, JavaManager};
use crate::net::Http;
use crate::paths::Paths;
use crate::process::{self, job::Job, ConsoleBuffer, ConsoleLine, ConsoleStream, ServerStatus};
use crate::providers;
use crate::servers::{
    self, CreateServerRequest, PlayitTunnel, PropertyEntry, ServerMeta, ServerPatch, ServerStore,
};
use uuid::Uuid;

use crate::backups::{self, BackupInfo, BackupKind, SavedWorld, WorldSource};
use crate::direct::{DirectInfo, DirectManager, DirectState};
use crate::friendpack::{self, PackFormat, PackOptions, PackSummary};
use crate::fromlauncher::{self, CreateFromInstanceRequest};
use crate::launcher::{self, LauncherInstance};
use crate::modsort::{self, ModSort};
use crate::mods::{self, ModList, ModSearch};
use crate::packsync::{self, PackDiff, PackJar, PackSyncResult};
use crate::pirate;
use crate::skins;
use crate::trialrun::{self, TrialMod, TrialReason, TrialReport};
use crate::presets::{self, PregenStatus, PresetResult};
use crate::upgrade::{ModCompat, ModCompatStatus, UpdateInfo, UpdatePlan, UpdateResult};
use crate::players::{self, PlayerAction, PlayerInfo, ServerStats, StatsEvent, StatsSample};
use crate::rcon::{self, Rcon};
use crate::tunnel::api::PlayitApi;
use crate::tunnel::secret::SecretStore;
use crate::tunnel::PlayitManager;

/// Сколько ждём сохранения мира после `stop`, прежде чем предложить принудительное завершение.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Serialize, Clone, Debug, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ServerSummary {
    pub meta: ServerMeta,
    pub status: ServerStatus,
    /// Прямое подключение (если включено и Hearth уже что-то о нём знает).
    pub direct: Option<DirectInfo>,
    /// Память, процессор, TPS и игроки онлайн (пока сервер работает).
    pub stats: Option<ServerStats>,
}

/// Итог переключения пиратского режима.
#[derive(Serialize, Clone, Debug, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PirateResult {
    pub meta: ServerMeta,
    /// Путь к бэкапу мира, сделанному перед переключением.
    pub backup: Option<String>,
    /// Скольким игрокам перенесли вещи и права на новые UUID.
    pub migrated: u32,
    /// Какой плагин авторизации поставлен.
    pub auth: Option<String>,
}

/// Итог попытки включить прямое подключение.
#[derive(Serialize, Clone, Debug, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct DirectAttempt {
    pub meta: ServerMeta,
    /// Адрес для друзей, если напрямую получилось.
    pub address: Option<String>,
    /// Почему не получилось (тогда интерфейс предлагает playit).
    pub reason: Option<String>,
}

struct RunningServer {
    stdin: tokio::sync::Mutex<ChildStdin>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    /// Пользователь (или Hearth) попросил остановку: выход процесса не считается падением.
    stop_requested: AtomicBool,
    exited: watch::Receiver<bool>,
    port: u16,
    pid: Option<u32>,
    /// Служебный канал (RCON): порт и пароль этого запуска, соединение создаётся по требованию.
    rcon_port: u16,
    rcon_password: String,
    rcon: tokio::sync::Mutex<Option<Rcon>>,
    /// Разбудить сбор статистики раньше срока (игрок зашёл или вышел, выполнена команда).
    stats_wake: tokio::sync::Notify,
    is_paper: bool,
    /// Выключить, если никого нет столько минут (0 — не выключать). Меняется из настроек на ходу.
    auto_stop_minutes: AtomicU32,
    /// Раз в сколько минут делать автобэкап. Тоже меняется на ходу.
    backup_every_minutes: AtomicU32,
    /// Автобэкап не удался: попробовать ещё раз скоро, а не через весь срок.
    backup_failed: AtomicBool,
    /// Сервер записал отчёт о падении.
    crash_report: AtomicBool,
    /// После падения сервер сохранил мир: ждать от процесса больше нечего.
    saved_after_crash: AtomicBool,
}

impl RunningServer {
    /// Завершает процесс, не дожидаясь его.
    fn terminate(&self) {
        if let Some(tx) = self.kill_tx.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Default)]
struct Inner {
    running: HashMap<String, Arc<RunningServer>>,
    /// Серверы, которые сейчас устанавливаются, запускаются или удаляются.
    busy: HashSet<String>,
    /// Серверы, мир которых сейчас копируется.
    backing_up: HashSet<String>,
    statuses: HashMap<String, ServerStatus>,
    consoles: HashMap<String, ConsoleBuffer>,
    /// Последняя статистика запущенных серверов.
    stats: HashMap<String, ServerStats>,
    /// Замеры для графиков: последний час работы (после остановки остаются до следующего запуска).
    history: HashMap<String, std::collections::VecDeque<StatsSample>>,
    /// Серверы, у которых идёт пробный запуск.
    trials: HashSet<String>,
    /// Пользователь остановил сервер во время пробного запуска: больше не пробовать.
    trial_cancel: HashSet<String>,
    /// Порты серверов, которые сейчас запускаются (в `running` они ещё не попали).
    starting_ports: HashMap<String, u16>,
    /// Операции, которые нельзя обрывать на середине: замена мира, обновление
    /// сервера, перенос игроков. Выход из Hearth их дожидается.
    critical: HashSet<String>,
}

/// Сколько замеров хранить для графиков: час при замере раз в 5 секунд.
const HISTORY_LEN: usize = 720;

/// Дочитывает GC-лог с прошлого места: (занятость после последней сборки,
/// наибольшая занятость перед сборкой) за это время.
fn read_gc_log(path: &std::path::Path, offset: &mut u64) -> (Option<u32>, Option<u32>) {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else { return (None, None) };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len < *offset {
        *offset = 0; // файл пересоздан
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return (None, None);
    }
    let mut buf = String::new();
    if file.read_to_string(&mut buf).is_err() {
        return (None, None);
    }
    // Последняя строка может быть дописана не до конца: оставляем её на потом.
    let complete = buf.rfind('\n').map_or(0, |i| i + 1);
    *offset += complete as u64;
    let mut used = None;
    let mut peak: Option<u32> = None;
    for line in buf[..complete].lines() {
        if let Some((before, after, _)) = players::parse_gc_line(line) {
            used = Some(after);
            peak = Some(peak.map_or(before, |p| p.max(before)));
        }
    }
    (used, peak)
}

/// Как часто обновлять статистику работающего сервера.
const STATS_EVERY: Duration = Duration::from_secs(5);

pub struct ServerManager {
    http: Http,
    java: JavaManager,
    store: RwLock<ServerStore>,
    sink: Arc<dyn EventSink>,
    inner: Mutex<Inner>,
    job: Option<Arc<Job>>,
    playit: Arc<PlayitManager>,
    direct: Arc<DirectManager>,
    /// Включение и отключение доступа для друзей идут по очереди, чтобы не создать два туннеля.
    access_ops: tokio::sync::Mutex<()>,
    /// Длина «минуты» автовыключения в миллисекундах. В живых тестах её сокращают.
    minute_ms: AtomicU64,
    /// Установка и удаление плагинов идут по очереди.
    mod_ops: tokio::sync::Mutex<()>,
    /// Процесс-сторож: сохранит миры, если Hearth упадёт (см. `crate::watchdog`).
    watchdog: std::sync::OnceLock<Watchdog>,
    /// Hearth закрывается: новых операций не начинать.
    closing: AtomicBool,
}

/// Снимает отметку «занят», когда операция закончилась (в том числе с ошибкой).
struct BusyGuard<'a> {
    manager: &'a ServerManager,
    id: String,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.manager.lock();
        inner.busy.remove(&self.id);
        inner.critical.remove(&self.id);
        inner.starting_ports.remove(&self.id);
    }
}

/// Снимает отметку «копируется» и сообщает интерфейсу, что список копий мог измениться.
struct BackupGuard<'a> {
    manager: &'a ServerManager,
    id: String,
}

impl Drop for BackupGuard<'_> {
    fn drop(&mut self) {
        self.manager.lock().backing_up.remove(&self.id);
        self.manager.emit_backups(&self.id, false);
    }
}

/// Пробный запуск: сколько раз запускать сервер, убирая мешающие моды.
pub const TRIAL_ATTEMPTS: u32 = 8;
/// Сколько ждать после «Done»: не упадёт ли сервер сразу.
const TRIAL_SETTLE: Duration = Duration::from_secs(15);
/// Сервер при запуске молчит столько — считаем, что завис.
const TRIAL_SILENCE: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrialOutcome {
    /// Дошёл до «Done» и не упал.
    Ready,
    /// Процесс завершился сам.
    Exited,
    /// Завис, процесс завершён Hearth.
    Hung,
    /// Пользователь остановил сервер.
    Cancelled,
}

/// Снимает отметку «идёт пробный запуск».
struct TrialGuard<'a> {
    manager: &'a ServerManager,
    id: String,
}

impl Drop for TrialGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.manager.lock();
        inner.trials.remove(&self.id);
        inner.trial_cancel.remove(&self.id);
    }
}

/// Сколько ждать `save-all flush`: большой мир сохраняется не мгновенно.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(120);
/// Первый автобэкап — не раньше, чем через столько после запуска.
const FIRST_AUTO_BACKUP: Duration = Duration::from_secs(10 * 60);
/// Автобэкап не удался — следующая попытка через столько.
const RETRY_AUTO_BACKUP: Duration = Duration::from_secs(5 * 60);
/// Остановка сервера ждёт конца копирования мира не дольше этого.
const BACKUP_WAIT: Duration = Duration::from_secs(10 * 60);
/// Сервер упал и сохранил мир, но процесс не закрылся: через столько завершаем его сами.
const CRASH_LINGER: Duration = Duration::from_secs(30);
/// То же, если о сохранении мира сервер так и не написал.
const CRASH_LINGER_MAX: Duration = Duration::from_secs(5 * 60);

/// «15 мин», «2 ч».
fn minutes_text(m: u32) -> String {
    if m >= 60 && m.is_multiple_of(60) { format!("{} ч", m / 60) } else { format!("{m} мин") }
}

/// Имя папки мира из server.properties.
fn level_name(store: &ServerStore, id: &str) -> Result<String> {
    let name = store
        .read_properties(id)?
        .get("level-name")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "world".into());
    servers::validate_level_name(&name)?;
    Ok(name)
}

/// Новее ли сборка `new`, чем `current`: числа в них сравниваются по порядку
/// (`47.4.28` > `47.4.0`, `261` > `260`).
fn is_newer_build(new: &str, current: &str) -> bool {
    let numbers = |s: &str| -> Vec<u64> {
        s.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect()
    };
    numbers(new) > numbers(current)
}

impl ServerManager {
    pub fn new(paths: &Paths, http: Http, servers_dir: PathBuf, sink: Arc<dyn EventSink>) -> Arc<Self> {
        #[cfg(windows)]
        let secrets: Box<dyn SecretStore> = Box::new(crate::tunnel::secret::CredentialStore::new("Hearth/playit.gg"));
        #[cfg(not(windows))]
        let secrets: Box<dyn SecretStore> = Box::new(crate::tunnel::secret::MemoryStore::default());
        Self::with_secrets(paths, http, servers_dir, sink, secrets)
    }

    /// Как `new`, но со своим хранилищем ключа playit (для тестов).
    pub fn with_secrets(
        paths: &Paths,
        http: Http,
        servers_dir: PathBuf,
        sink: Arc<dyn EventSink>,
        secrets: Box<dyn SecretStore>,
    ) -> Arc<Self> {
        let job = match Job::new() {
            Ok(job) => Some(Arc::new(job)),
            Err(e) => {
                tracing::warn!("Не удалось создать Job Object: {e}");
                None
            }
        };
        let playit = PlayitManager::new(
            http.clone(),
            PlayitApi::new(http.client().clone()),
            paths.playit_dir(),
            secrets,
            sink.clone(),
            job.clone(),
        );
        let direct = DirectManager::new(sink.clone());
        Arc::new(Self {
            direct,
            java: JavaManager::new(paths.java_dir(), &paths.cache_dir(), http.clone()),
            http,
            store: RwLock::new(ServerStore::new(servers_dir)),
            sink,
            inner: Mutex::new(Inner::default()),
            job,
            playit,
            access_ops: tokio::sync::Mutex::new(()),
            minute_ms: AtomicU64::new(60_000),
            mod_ops: tokio::sync::Mutex::new(()),
            watchdog: std::sync::OnceLock::new(),
            closing: AtomicBool::new(false),
        })
    }

    /// Имя Job Object серверов: его открывает процесс-сторож.
    pub fn job_name(&self) -> Option<String> {
        self.job.as_ref().map(|j| j.name().to_string())
    }

    /// Подключает процесс-сторож и сразу сообщает ему, какие серверы работают.
    pub fn attach_watchdog(&self, watchdog: Watchdog) {
        if self.watchdog.set(watchdog).is_ok() {
            self.report_to_watchdog();
        }
    }

    /// Отправляет сторожу актуальный список работающих серверов.
    fn report_to_watchdog(&self) {
        let Some(watchdog) = self.watchdog.get() else { return };
        let list: Vec<Guarded> = self
            .lock()
            .running
            .iter()
            .filter_map(|(id, r)| {
                Some(Guarded {
                    id: id.clone(),
                    pid: r.pid?,
                    rcon_port: r.rcon_port,
                    rcon_password: r.rcon_password.clone(),
                })
            })
            .collect();
        watchdog.update(&list);
    }

    /// Для живых тестов: сколько длится «минута» автовыключения.
    #[doc(hidden)]
    pub fn set_minute_for_tests(&self, minute: Duration) {
        self.minute_ms.store(minute.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn playit(&self) -> &Arc<PlayitManager> {
        &self.playit
    }

    pub fn http(&self) -> &Http {
        &self.http
    }

    pub fn java(&self) -> &JavaManager {
        &self.java
    }

    pub fn store(&self) -> ServerStore {
        self.store.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Смена корневой папки серверов. Серверы не переносятся: интерфейс должен
    /// предупредить, что старые останутся в прежней папке.
    pub fn set_servers_dir(&self, dir: PathBuf) -> Result<()> {
        {
            let inner = self.lock();
            if !inner.running.is_empty() || !inner.busy.is_empty() || !inner.backing_up.is_empty() || !inner.trials.is_empty() {
                return Err(Error::invalid(
                    "Остановите все серверы, прежде чем менять папку серверов",
                ));
            }
        }
        *self.store.write().unwrap_or_else(|p| p.into_inner()) = ServerStore::new(dir);
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Как `begin_busy`, но обрывать операцию нельзя: выход из Hearth её дождётся.
    fn begin_critical(&self, id: &str) -> Result<BusyGuard<'_>> {
        let guard = self.begin_busy(id)?;
        self.lock().critical.insert(id.to_string());
        Ok(guard)
    }

    fn begin_busy(&self, id: &str) -> Result<BusyGuard<'_>> {
        if self.closing.load(Ordering::SeqCst) {
            return Err(Error::invalid("Hearth закрывается"));
        }
        let mut inner = self.lock();
        if inner.running.contains_key(id) {
            return Err(Error::AlreadyRunning);
        }
        if inner.backing_up.contains(id) {
            return Err(Error::invalid("Сейчас делается копия мира, подождите немного"));
        }
        if !inner.busy.insert(id.to_string()) {
            return Err(Error::Busy);
        }
        Ok(BusyGuard {
            manager: self,
            id: id.to_string(),
        })
    }

    fn begin_backup(&self, id: &str) -> Result<BackupGuard<'_>> {
        if !self.lock().backing_up.insert(id.to_string()) {
            return Err(Error::invalid("Копия мира уже делается, подождите немного"));
        }
        self.emit_backups(id, true);
        Ok(BackupGuard {
            manager: self,
            id: id.to_string(),
        })
    }

    fn emit_backups(&self, id: &str, in_progress: bool) {
        self.sink.emit(Event::Backups(BackupsEvent {
            server_id: id.to_string(),
            in_progress,
        }));
    }

    pub fn backup_in_progress(&self, id: &str) -> bool {
        self.lock().backing_up.contains(id)
    }

    fn running(&self, id: &str) -> Option<Arc<RunningServer>> {
        self.lock().running.get(id).cloned()
    }

    pub fn has_running(&self) -> bool {
        !self.lock().running.is_empty()
    }

    /// Идёт операция, которую нельзя обрывать: копия мира, его замена, обновление сервера.
    pub fn has_critical(&self) -> bool {
        let inner = self.lock();
        !inner.critical.is_empty() || !inner.backing_up.is_empty()
    }

    /// Ждёт конца таких операций, но не дольше `timeout`.
    pub async fn wait_critical(&self, timeout: Duration) {
        let started = Instant::now();
        while self.has_critical() && started.elapsed() < timeout {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Hearth закрывается: новые запуски, установки и другие операции отклоняются.
    pub fn begin_shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
    }

    /// Снимает пробросы портов на роутере перед выходом.
    pub async fn close_ports(&self) {
        self.direct.shutdown(Duration::from_secs(6)).await;
    }

    pub fn status(&self, id: &str) -> ServerStatus {
        self.lock()
            .statuses
            .get(id)
            .cloned()
            .unwrap_or(ServerStatus::Stopped)
    }

    fn set_status(&self, id: &str, status: ServerStatus) {
        self.lock().statuses.insert(id.to_string(), status.clone());
        self.sink.emit(Event::Status(StatusEvent {
            server_id: id.to_string(),
            status,
        }));
    }

    fn push_line(&self, id: &str, stream: ConsoleStream, text: String) {
        let line = self
            .lock()
            .consoles
            .entry(id.to_string())
            .or_default()
            .push(stream, text);
        self.sink.emit(Event::Console(ConsoleEvent {
            server_id: id.to_string(),
            line,
        }));
    }

    fn emit_install(&self, id: &str, progress: InstallProgress) {
        emit_install(&self.sink, id, progress);
    }

    pub fn console(&self, id: &str) -> Vec<ConsoleLine> {
        self.lock()
            .consoles
            .get(id)
            .map(ConsoleBuffer::snapshot)
            .unwrap_or_default()
    }

    // ---- серверы на диске ----

    pub fn list(&self) -> Vec<ServerSummary> {
        self.store()
            .list()
            .into_iter()
            .map(|meta| self.summary(meta))
            .collect()
    }

    /// Новый порядок серверов в списке слева.
    pub async fn reorder(&self, ids: Vec<String>) -> Result<Vec<ServerSummary>> {
        self.store().set_order(&ids).await?;
        Ok(self.list())
    }

    pub fn get(&self, id: &str) -> Result<ServerSummary> {
        Ok(self.summary(self.store().load(id)?))
    }

    fn summary(&self, meta: ServerMeta) -> ServerSummary {
        ServerSummary {
            status: self.status(&meta.id),
            direct: self.direct.info(&meta.id),
            stats: self.lock().stats.get(&meta.id).cloned(),
            meta,
        }
    }

    pub async fn create(&self, req: CreateServerRequest) -> Result<ServerMeta> {
        self.store().create(req).await
    }

    // ---- сервер из сборки Hearth Launcher ----

    fn launcher_root() -> Result<std::path::PathBuf> {
        launcher::default_root().ok_or_else(|| Error::other("Не удалось найти папку Hearth Launcher"))
    }

    /// Сборки Hearth Launcher на этом компьютере. Нет лаунчера — пусто.
    pub fn launcher_instances(&self) -> Vec<LauncherInstance> {
        launcher::default_root().map(|root| launcher::instances(&root)).unwrap_or_default()
    }

    /// Какие моды сборки ставить на сервер, а какие оставить игрокам.
    pub async fn sort_instance_mods(&self, instance_id: &str) -> Result<ModSort> {
        let dir = launcher::instance_dir(&Self::launcher_root()?, instance_id)?;
        let index = launcher::mod_index(&dir);
        modsort::sort(&self.http, &dir.join("mods"), &index).await
    }

    /// Создаёт сервер из сборки: версия игры и загрузчик как в сборке,
    /// выбранные моды и настройки модов скопированы. Установка — как обычно.
    pub async fn create_from_instance(&self, req: CreateFromInstanceRequest) -> Result<ServerMeta> {
        let instance = req.instance_id.clone();
        let root = Self::launcher_root()?;
        let (meta, report) = fromlauncher::create(&self.store(), &root, req).await?;
        // Запоминаем, какие моды были в сборке: потом будет видно, что добавили и убрали.
        let mods_dir = launcher::instance_dir(&root, &instance)?.join("mods");
        let jars = tokio::task::spawn_blocking(move || packsync::scan(&mods_dir)).await?;
        if let Err(e) = packsync::write_baseline(&self.store().server_root(&meta.id), &jars).await {
            tracing::warn!("Сервер {}: список модов сборки не записан: {e}", meta.id);
        }
        tracing::info!(
            "Сервер {} из сборки {instance}: модов {}, файлов настроек {}, {} МБ",
            meta.id,
            report.mods,
            report.settings_files,
            report.bytes / (1024 * 1024)
        );
        Ok(meta)
    }

    pub async fn update(&self, id: &str, patch: ServerPatch) -> Result<ServerMeta> {
        let name = patch.name.map(|n| servers::validate_name(&n)).transpose()?;
        let memory_mb = patch.memory_mb.map(servers::validate_memory).transpose()?;
        let auto_backup = patch.auto_backup.map(|a| a.validate()).transpose()?;
        let auto_stop = patch.auto_stop_minutes.map(servers::validate_auto_stop).transpose()?;
        let meta = self
            .store()
            .modify(id, |meta| {
                if let Some(name) = name {
                    meta.name = name;
                }
                if let Some(mb) = memory_mb {
                    meta.memory_mb = mb;
                }
                if let Some(auto) = auto_backup {
                    meta.auto_backup = auto;
                }
                if let Some(start) = patch.start_with_app {
                    meta.start_with_app = start;
                }
                if let Some(minutes) = auto_stop {
                    meta.auto_stop_minutes = minutes;
                }
            })
            .await?;
        // Автовыключение и расписание копий работают сразу, без перезапуска.
        if let Some(running) = self.running(id) {
            running.auto_stop_minutes.store(meta.auto_stop_minutes, Ordering::SeqCst);
            running.backup_every_minutes.store(meta.auto_backup.every_minutes, Ordering::SeqCst);
        }
        Ok(meta)
    }

    // ---- миры и резервные копии ----

    /// Копии мира сервера, новые первыми.
    pub fn backups(&self, id: &str) -> Result<Vec<BackupInfo>> {
        servers::validate_id(id)?;
        Ok(backups::list(&self.store().backups_dir(id)))
    }

    /// Пока сервер работает, он постоянно дописывает мир. Чтобы копия была
    /// целой: `save-off` → `save-all flush` → работа с файлами → `save-on`.
    /// `save-on` отправляется всегда, даже если не дождались ответа на
    /// `save-off`: подвисший сервер выполнит его позже, и мир перестал бы
    /// сохраняться до перезапуска.
    async fn with_saving_paused<T>(
        running: &RunningServer,
        work: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let prefix = players::command_prefix(running.is_paper);
        let result = async {
            Self::rcon_command(running, &format!("{prefix}save-off")).await?;
            Self::rcon_long(running, &format!("{prefix}save-all flush"), FLUSH_TIMEOUT).await?;
            work.await
        }
        .await;
        let save_on = format!("{prefix}save-on");
        if let Err(e) = Self::rcon_long(running, &save_on, Duration::from_secs(30)).await {
            // Служебный канал не ответил: та же команда через консоль, сервер прочитает её, когда отвиснет.
            tracing::warn!("save-on через RCON не прошёл ({e}), отправляю через консоль");
            if let Err(e) = write_line(running, &save_on).await {
                tracing::warn!("Не удалось вернуть автосохранение мира (save-on): {e}");
            }
        }
        result
    }

    /// Ждёт, пока закончится копия мира этого сервера.
    async fn wait_backup(&self, id: &str) {
        let started = Instant::now();
        while self.backup_in_progress(id) && started.elapsed() < BACKUP_WAIT {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Делает копию мира сейчас. Работает и на запущенном сервере.
    /// `None`, если мира ещё нет (сервер ни разу не запускался).
    pub async fn backup(&self, id: &str, kind: BackupKind) -> Result<Option<BackupInfo>> {
        let store = self.store();
        let meta = store.load(id)?;
        let game_dir = store.game_dir(id);
        let level = level_name(&store, id)?;
        let dir = store.backups_dir(id);
        // Отметки держатся до конца функции: список копий обновится уже после уборки старых.
        let (_busy, _backup, path);
        match self.running(id) {
            Some(running) => {
                if self.status(id) != ServerStatus::Running {
                    return Err(Error::invalid("Подождите, пока сервер запустится"));
                }
                _backup = self.begin_backup(id)?;
                if running.stop_requested.load(Ordering::SeqCst) {
                    return Err(Error::invalid("Сервер останавливается"));
                }
                path = Self::with_saving_paused(&running, backups::backup_world(&game_dir, &level, &dir, kind)).await?;
                if let Some(path) = path.as_ref().filter(|_| *running.exited.borrow()) {
                    // Остановили командой из игры: мир дописывался, пока его копировали.
                    let _ = tokio::fs::remove_file(path).await;
                    return Err(Error::invalid("Сервер остановился во время копирования мира"));
                }
            }
            None => {
                _busy = self.begin_busy(id)?;
                _backup = self.begin_backup(id)?;
                path = backups::backup_world(&game_dir, &level, &dir, kind).await?;
            }
        };
        let Some(path) = path else { return Ok(None) };
        if kind == BackupKind::Auto {
            let keep = meta.auto_backup.keep as usize;
            let dir = dir.clone();
            let removed = tokio::task::spawn_blocking(move || backups::prune_auto(&dir, keep)).await?;
            if removed > 0 {
                tracing::info!("Сервер {id}: удалено старых автобэкапов: {removed}");
            }
        }
        let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        Ok(backups::list(&dir).into_iter().find(|b| b.file == file))
    }

    pub async fn delete_backup(&self, id: &str, file: &str) -> Result<()> {
        servers::validate_id(id)?;
        let path = backups::backup_path(&self.store().backups_dir(id), file)?;
        tokio::fs::remove_file(path).await?;
        self.emit_backups(id, false);
        Ok(())
    }

    /// Копирует файл копии туда, куда выбрал пользователь.
    pub async fn export_backup(&self, id: &str, file: &str, dest: &str) -> Result<()> {
        servers::validate_id(id)?;
        let path = backups::backup_path(&self.store().backups_dir(id), file)?;
        tokio::fs::copy(path, dest).await?;
        Ok(())
    }

    /// Мир одним zip для одиночной игры. Работает и на запущенном сервере.
    pub async fn export_world(&self, id: &str, dest: &str) -> Result<()> {
        let store = self.store();
        let meta = store.load(id)?;
        let game_dir = store.game_dir(id);
        let level = level_name(&store, id)?;
        let dest = std::path::Path::new(dest);
        let work = backups::export_world(&game_dir, &level, &meta.name, dest);
        match self.running(id) {
            Some(running) => {
                if self.status(id) != ServerStatus::Running {
                    return Err(Error::invalid("Подождите, пока сервер запустится"));
                }
                let _backup = self.begin_backup(id)?;
                Self::with_saving_paused(&running, work).await
            }
            None => {
                let _busy = self.begin_busy(id)?;
                work.await
            }
        }
    }

    fn ensure_stopped(&self, id: &str, what: &str) -> Result<()> {
        if self.running(id).is_some() {
            return Err(Error::invalid(format!("Остановите сервер, чтобы {what}")));
        }
        Ok(())
    }

    /// Возвращает мир из копии. Текущий мир перед этим тоже сохраняется в копию.
    /// Возвращает эту страховочную копию.
    pub async fn restore_backup(&self, id: &str, file: &str) -> Result<Option<BackupInfo>> {
        self.ensure_stopped(id, "восстановить копию мира")?;
        let _busy = self.begin_critical(id)?;
        let store = self.store();
        let meta = store.load(id)?;
        let dir = store.backups_dir(id);
        let source = backups::backup_path(&dir, file)?;
        let safety = self.replace_world(&store, id, WorldSource::Zip(&source), BackupKind::BeforeRestore).await?;
        // Копия могла быть сделана до переключения пиратского режима: тогда вещи
        // игроков лежат в ней под другими UUID.
        if let Err(e) = self.fix_restored_players(&store, &meta).await {
            tracing::warn!("Сервер {id}: UUID игроков в восстановленном мире не проверены: {e}");
        }
        Ok(safety)
    }

    /// Переносит файлы игроков в мире на UUID текущего режима (лицензия или пиратский).
    async fn fix_restored_players(&self, store: &ServerStore, meta: &ServerMeta) -> Result<()> {
        let game_dir = store.game_dir(&meta.id);
        let offline_to_online = self.offline_to_online(&game_dir).await?;
        let map: HashMap<Uuid, Uuid> = if meta.pirate_mode {
            offline_to_online.into_iter().map(|(offline, online)| (online, offline)).collect()
        } else {
            offline_to_online
        };
        let world = game_dir.join(level_name(store, &meta.id)?);
        let moved = tokio::task::spawn_blocking(move || pirate::migrate_player_files(&world, &map)).await?;
        if moved > 0 {
            tracing::info!("Сервер {}: в восстановленном мире перенесено игроков: {moved}", meta.id);
        }
        Ok(())
    }

    /// UUID известных серверу игроков: пиратский (из ника) → лицензионный.
    async fn offline_to_online(&self, game_dir: &std::path::Path) -> Result<HashMap<Uuid, Uuid>> {
        let names: Vec<String> = pirate::known_players(game_dir).into_iter().map(|(n, _)| n).collect();
        let online = pirate::online_uuids(&self.http, &names).await?;
        Ok(names.iter().filter_map(|n| Some((pirate::offline_uuid(n), *online.get(&n.to_lowercase())?))).collect())
    }

    /// Ставит на сервер мир из одиночной игры (папка с level.dat) или из zip.
    /// Текущий мир перед этим сохраняется в копию.
    pub async fn import_world(&self, id: &str, source: &str) -> Result<Option<BackupInfo>> {
        self.ensure_stopped(id, "заменить мир")?;
        let _busy = self.begin_critical(id)?;
        let store = self.store();
        store.load(id)?;
        let path = std::path::Path::new(source);
        let source = if path.is_dir() {
            backups::check_world_folder(path)?;
            WorldSource::Folder(path)
        } else if path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) {
            WorldSource::Zip(path)
        } else {
            return Err(Error::invalid("Выберите папку мира или zip-архив с миром"));
        };
        self.replace_world(&store, id, source, BackupKind::BeforeImport).await
    }

    async fn replace_world(
        &self,
        store: &ServerStore,
        id: &str,
        source: WorldSource<'_>,
        kind: BackupKind,
    ) -> Result<Option<BackupInfo>> {
        let game_dir = store.game_dir(id);
        let level = level_name(store, id)?;
        let dir = store.backups_dir(id);
        let safety = {
            let _backup = self.begin_backup(id)?;
            backups::backup_world(&game_dir, &level, &dir, kind).await?
        };
        backups::replace_world(source, &game_dir, &level, &store.staging_dir(id)).await?;
        tracing::info!("Сервер {id}: мир заменён ({kind:?})");
        let safety_file = safety.map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned());
        Ok(safety_file.and_then(|f| backups::list(&dir).into_iter().find(|b| b.file == f)))
    }

    /// Миры одиночной игры на этом компьютере.
    pub async fn saved_worlds(&self) -> Result<Vec<SavedWorld>> {
        Ok(tokio::task::spawn_blocking(backups::saved_worlds).await?)
    }

    // ---- плагины и моды ----

    /// Плагины или моды сервера с названиями и доступными обновлениями.
    pub async fn mods(&self, id: &str) -> Result<ModList> {
        let store = self.store();
        let meta = store.load(id)?;
        let mut list = mods::list(&self.http, meta.loader, &meta.game_version, &store.game_dir(id)).await?;
        for item in &mut list.items {
            item.nick_protection = meta.auth_plugin.as_deref() == Some(item.file.as_str());
            item.ely_skins = meta.skin_plugin.as_deref() == Some(item.file.as_str());
        }
        Ok(list)
    }

    pub async fn search_mods(&self, id: &str, query: &str, offset: u32) -> Result<ModSearch> {
        let meta = self.store().load(id)?;
        mods::search(&self.http, meta.loader, &meta.game_version, query, offset).await
    }

    /// Ставит плагин или мод с зависимостями. На работающем сервере можно
    /// поставить новый (заработает после перезапуска), но не обновить старый:
    /// его файл занят.
    pub async fn install_mod(&self, id: &str, project: &str) -> Result<Vec<String>> {
        let _ops = self.mod_ops.lock().await;
        let store = self.store();
        let meta = store.load(id)?;
        let running = self.running(id).is_some();
        let _busy = if running { None } else { Some(self.begin_busy(id)?) };
        let files = mods::install(&self.http, meta.loader, &meta.game_version, &store.game_dir(id), project, !running).await?;
        tracing::info!("Сервер {id}: поставлено {files:?}");
        self.follow_auth_plugin(&store, id, &files).await?;
        Ok(files.into_iter().map(|f| f.file).collect())
    }

    // ---- сборка модов для друзей ----

    /// Адрес для друзей, если Hearth его знает: постоянный playit или прямой.
    fn friend_address(&self, meta: &ServerMeta) -> Option<String> {
        if let Some(address) = meta.playit.as_ref().and_then(|t| self.playit.address(&t.tunnel_id)) {
            return Some(address);
        }
        let host = self.direct.info(&meta.id).and_then(|d| d.address)?;
        Some(if meta.port == servers::DEFAULT_PORT || host.contains(':') { host } else { format!("{host}:{}", meta.port) })
    }

    /// Сборка Hearth Launcher, из которой сделан сервер, — если она ещё есть и
    /// под ту же версию игры и загрузчик (иначе её моды серверу не подходят).
    fn pack_instance(meta: &ServerMeta) -> Option<friendpack::FromInstance> {
        let instance_id = meta.launcher_instance.as_deref()?;
        let found = Self::launcher_root().and_then(|root| {
            let dir = launcher::instance_dir(&root, instance_id)?;
            Ok((launcher::instance(&root, instance_id)?, dir))
        });
        match found {
            Ok((instance, dir)) if instance.game_version == meta.game_version && instance.loader == meta.loader => {
                Some(friendpack::FromInstance { name: instance.name, mods_dir: dir.join("mods"), index: launcher::mod_index(&dir) })
            }
            Ok((instance, _)) => {
                tracing::info!(
                    "Сервер {}: сборка {instance_id} теперь {} {}, в сборку для друзей — только моды сервера",
                    meta.id,
                    instance.loader.display_name(),
                    instance.game_version
                );
                None
            }
            Err(e) => {
                tracing::info!("Сервер {}: сборки {instance_id} нет ({e}), в сборку для друзей — только моды сервера", meta.id);
                None
            }
        }
    }

    // ---- сверка со сборкой лаунчера ----

    /// Чем моды сервера отличаются от сборки, из которой он сделан. `None` —
    /// сервер не из сборки или её больше нет.
    pub async fn pack_diff(&self, id: &str) -> Result<Option<PackDiff>> {
        Ok(self.compute_pack_diff(id).await?.map(|(diff, _)| diff))
    }

    /// Разница и моды сборки (для сверки).
    async fn compute_pack_diff(&self, id: &str) -> Result<Option<(PackDiff, Vec<PackJar>)>> {
        let store = self.store();
        let meta = store.load(id)?;
        let Some(instance_id) = meta.launcher_instance.as_deref() else { return Ok(None) };
        let found = Self::launcher_root().and_then(|root| {
            Ok((launcher::instance(&root, instance_id)?, launcher::instance_dir(&root, instance_id)?))
        });
        let Ok((instance, dir)) = found else { return Ok(None) };
        if !meta.loader.is_modded() && !instance.loader.is_modded() && instance.game_version == meta.game_version {
            return Ok(None); // ванильная сборка: сверять нечего
        }
        let mut diff = PackDiff { instance: instance.name.clone(), ..Default::default() };
        if instance.game_version != meta.game_version || instance.loader != meta.loader {
            diff.other_game = Some(format!("{} {}", instance.loader.display_name(), instance.game_version));
            return Ok(Some((diff, Vec::new())));
        }
        diff.loader_version = instance
            .loader_version
            .clone()
            .filter(|v| meta.installed && meta.loader_version.as_ref().is_some_and(|current| is_newer_build(v, current)));

        let (server_dir, instance_dir) = (store.game_dir(id).join("mods"), dir.join("mods"));
        let root = store.server_root(id);
        let skip: Vec<String> = meta.auth_plugin.iter().chain(&meta.skin_plugin).cloned().collect();
        let (raw, jars, first_time) = {
            let instance_dir = instance_dir.clone();
            tokio::task::spawn_blocking(move || {
                let (server, jars) = (packsync::scan(&server_dir), packsync::scan(&instance_dir));
                let baseline = packsync::read_baseline(&root);
                let skip: Vec<&str> = skip.iter().map(String::as_str).collect();
                let raw = packsync::compare((&server_dir, &server), (&instance_dir, &jars), baseline.as_ref(), &skip);
                (raw, jars, baseline.is_none())
            })
            .await?
        };
        diff.changed = raw.changed;
        diff.removed = raw.removed;
        diff.only_server = raw.only_server;
        diff.added = raw.required;
        // Новый мод сборки может быть и клиентским: решает та же раскладка, что в мастере.
        if !raw.new.is_empty() {
            let sorted = modsort::sort(&self.http, &instance_dir, &launcher::mod_index(&dir)).await?;
            let for_server: HashSet<&str> = sorted.mods.iter().filter(|m| m.place.on_server()).map(|m| m.file.as_str()).collect();
            diff.added.extend(raw.new.into_iter().filter(|m| for_server.contains(m.file.as_str())));
        }
        // Всё совпало, а прошлого списка нет (сервер сделан старой версией Hearth): запоминаем с этого места.
        if first_time && !diff.has_changes() {
            let _ = packsync::write_baseline(&store.server_root(id), &jars).await;
        }
        Ok(Some((diff, jars)))
    }

    /// Приводит моды сервера к сборке лаунчера: те же версии, что у владельца в
    /// игре. `remove_missing` — убрать и те, которых в сборке больше нет (в
    /// `mods-disabled`). Порядок: копия мира → загрузчик → моды.
    pub async fn sync_with_pack(&self, id: &str, remove_missing: bool) -> Result<PackSyncResult> {
        self.ensure_stopped(id, "привести моды к сборке")?;
        let _ops = self.mod_ops.lock().await;
        let _busy = self.begin_critical(id)?;
        let store = self.store();
        let before = store.load(id)?;
        let (diff, jars) = self
            .compute_pack_diff(id)
            .await?
            .ok_or_else(|| Error::invalid("Сборки, из которой сделан сервер, больше нет в Hearth Launcher"))?;
        if let Some(other) = &diff.other_game {
            return Err(Error::invalid(format!(
                "Сборка «{}» теперь {other}, а сервер {} {}. Сначала обновите сервер до той же версии",
                diff.instance,
                before.loader.display_name(),
                before.game_version
            )));
        }

        let game_dir = store.game_dir(id);
        let backups_dir = store.backups_dir(id);
        let backup = {
            let _backup = self.begin_backup(id)?;
            backups::backup_world(&game_dir, &level_name(&store, id)?, &backups_dir, BackupKind::BeforeUpdate).await?
        };
        let backup = backup
            .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .and_then(|f| backups::list(&backups_dir).into_iter().find(|b| b.file == f));

        // Загрузчик раньше модов: новым модам может быть нужен новый, а не наоборот.
        if let Some(version) = &diff.loader_version {
            store
                .modify(id, |m| {
                    m.pinned_loader_version = Some(version.clone());
                    m.installed = false;
                })
                .await?;
            if let Err(e) = self.install_locked(id).await {
                store
                    .modify(id, |m| {
                        m.pinned_loader_version = before.pinned_loader_version.clone();
                        m.installed = before.installed;
                    })
                    .await?;
                return Err(e);
            }
        }

        let instance_id = before.launcher_instance.as_deref().unwrap_or_default();
        let source = launcher::instance_dir(&Self::launcher_root()?, instance_id)?.join("mods");
        let mods_dir = game_dir.join("mods");
        let remove: Vec<String> = diff.changed.iter().map(|c| c.server_file.clone()).collect();
        // Без повторов: на сервере могли лежать две версии одного мода.
        let add: std::collections::BTreeSet<String> =
            diff.changed.iter().map(|c| c.instance_file.clone()).chain(diff.added.iter().map(|m| m.file.clone())).collect();
        let add: Vec<String> = add.into_iter().collect();
        {
            let (mods_dir, staging) = (mods_dir.clone(), store.server_root(id).join("mods-sync.tmp"));
            tokio::task::spawn_blocking(move || packsync::swap_mods(&mods_dir, &source, &staging, &remove, &add)).await??;
        }
        let mut removed = 0;
        let mut kept: Vec<PackJar> = Vec::new();
        if remove_missing {
            for item in &diff.removed {
                trialrun::disable(&game_dir, &mods_dir, &item.file).await?;
                removed += 1;
            }
        } else if !diff.removed.is_empty() {
            // Оставлены: запоминаем и их, чтобы разница не потерялась.
            let files: HashSet<String> = diff.removed.iter().map(|m| m.file.clone()).collect();
            let dir = mods_dir.clone();
            kept = tokio::task::spawn_blocking(move || packsync::scan(&dir)).await?;
            kept.retain(|j| files.contains(&j.file));
        }
        let known: Vec<PackJar> = jars.into_iter().chain(kept).collect();
        packsync::write_baseline(&store.server_root(id), &known).await?;
        tracing::info!(
            "Сервер {id}: моды как в сборке «{}»: обновлено {}, добавлено {}, убрано {removed}",
            diff.instance,
            diff.changed.len(),
            diff.added.len()
        );
        Ok(PackSyncResult {
            meta: store.load(id)?,
            backup,
            updated: diff.changed.len() as u32,
            added: diff.added.len() as u32,
            removed,
        })
    }

    /// При запуске: если моды разошлись со сборкой, написать об этом в консоль —
    /// иначе непонятно, почему игра не пускает на сервер.
    fn warn_about_pack(self: &Arc<Self>, id: &str) {
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            match this.pack_diff(&id).await {
                Ok(Some(diff)) if diff.blocks_players() => {
                    let what = match &diff.other_game {
                        Some(other) => format!("сборка теперь {other}"),
                        None => format!("отличается модов: {}", diff.changed.len() + diff.added.len() + diff.removed.len()),
                    };
                    this.push_line(
                        &id,
                        ConsoleStream::System,
                        format!("Сервер и сборка «{}» в лаунчере разошлись ({what}): игра может не пустить на сервер. Исправить можно на вкладке «Моды».", diff.instance),
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("Сервер {id}: сверка со сборкой не удалась: {e}"),
            }
        });
    }

    /// Что попадёт в сборку (без скачивания).
    pub async fn pack_preview(&self, id: &str, opts: PackOptions) -> Result<PackSummary> {
        let store = self.store();
        let meta = store.load(id)?;
        let instance = Self::pack_instance(&meta);
        friendpack::preview(&self.http, &meta, &store.game_dir(id), opts, instance.as_ref(), self.friend_address(&meta)).await
    }

    /// Собирает файл сборки для друзей в `dest`.
    pub async fn export_pack(&self, id: &str, opts: PackOptions, format: PackFormat, dest: &str) -> Result<PackSummary> {
        let store = self.store();
        let meta = store.load(id)?;
        let instance = Self::pack_instance(&meta);
        let summary = friendpack::build(
            &self.http,
            &meta,
            &store.game_dir(id),
            opts,
            instance.as_ref(),
            format,
            std::path::Path::new(dest),
            self.friend_address(&meta),
        )
        .await?;
        tracing::info!("Сервер {id}: сборка для друзей ({format:?}): {:?}", summary.mods);
        Ok(summary)
    }

    // ---- обновление сервера ----

    /// Есть ли новая сборка ядра этой версии игры и новые версии Minecraft.
    pub async fn check_update(&self, id: &str) -> Result<UpdateInfo> {
        let meta = self.store().load(id)?;
        let versions = providers::list_versions(&self.http, meta.loader, false).await?;
        let new_build = if meta.loader == providers::Loader::Vanilla {
            None
        } else {
            match providers::resolve(&self.http, meta.loader, &meta.game_version).await {
                // У сервера из сборки загрузчик бывает новее «рекомендованного»: назад не обновляем.
                Ok(artifact) => artifact
                    .loader_version
                    .filter(|b| meta.loader_version.as_ref().is_none_or(|current| is_newer_build(b, current))),
                Err(e) => {
                    tracing::warn!("Не удалось проверить сборку {} {}: {e}", meta.loader.display_name(), meta.game_version);
                    None
                }
            }
        };
        Ok(UpdateInfo {
            newer_versions: providers::newer_stable(&versions, &meta.game_version),
            current_version: meta.game_version,
            current_build: meta.loader_version,
            new_build,
        })
    }

    /// Какие моды и плагины есть под версию `target`.
    pub async fn plan_update(&self, id: &str, target: &str) -> Result<UpdatePlan> {
        Ok(self.plan_with_projects(id, target).await?.0)
    }

    /// План и проекты Modrinth для файлов из него (файл → проект).
    async fn plan_with_projects(&self, id: &str, target: &str) -> Result<(UpdatePlan, HashMap<String, String>)> {
        let store = self.store();
        let meta = store.load(id)?;
        let mut compat = Vec::new();
        let mut projects = HashMap::new();
        if target != meta.game_version && mods::folder_name(meta.loader).is_some() {
            let list = mods::list(&self.http, meta.loader, &meta.game_version, &store.game_dir(id)).await?;
            if !list.online && !list.items.is_empty() {
                return Err(Error::Network("не удалось проверить моды на Modrinth".into()));
            }
            for item in list.items {
                if let Some(project) = &item.project_id {
                    projects.insert(item.file.clone(), project.clone());
                }
                let (status, new_version) = match &item.project_id {
                    Some(project) => match mods::find_file(&self.http, meta.loader, target, project).await? {
                        Some(file) => (ModCompatStatus::Ready, Some(file.version)),
                        None => (ModCompatStatus::Missing, None),
                    },
                    None => (ModCompatStatus::Unknown, None),
                };
                compat.push(ModCompat { title: item.title, file: item.file, status, new_version, client_side: item.client_side });
            }
        }
        let plan = UpdatePlan {
            target: target.to_string(),
            mods: compat,
            disable_missing: meta.loader.is_modded(),
        };
        Ok((plan, projects))
    }

    /// Обновляет сервер. `target = None` — свежая сборка той же версии игры.
    /// Порядок: копия мира → новое ядро (и Java) → моды и плагины под новую
    /// версию. Если ядро не скачалось, сервер остаётся на прежней версии.
    pub async fn update_server(&self, id: &str, target: Option<&str>) -> Result<UpdateResult> {
        self.ensure_stopped(id, "обновить его")?;
        let _busy = self.begin_critical(id)?;
        let store = self.store();
        let old = store.load(id)?;
        let target = target.unwrap_or(&old.game_version).to_string();
        let changes_version = target != old.game_version;
        if changes_version {
            let versions = providers::list_versions(&self.http, old.loader, false).await?;
            if !providers::newer_stable(&versions, &old.game_version).contains(&target) {
                return Err(Error::invalid(format!("Обновиться можно только на более новую версию, а не на {target}")));
            }
        }
        let plan = if changes_version { Some(self.plan_with_projects(id, &target).await?) } else { None };

        let game_dir = store.game_dir(id);
        let dir = store.backups_dir(id);
        let backup = {
            let _backup = self.begin_backup(id)?;
            backups::backup_world(&game_dir, &level_name(&store, id)?, &dir, BackupKind::BeforeUpdate).await?
        };
        let backup = backup
            .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .and_then(|f| backups::list(&dir).into_iter().find(|b| b.file == f));

        // Новое ядро. При ошибке возвращаем прежние метаданные: старый jar на месте.
        // `installed = false`: если Hearth закроют посреди скачивания, следующий запуск
        // доставит ядро, а не запустит старый jar под видом новой версии.
        store
            .modify(id, |m| {
                m.game_version = target.clone();
                m.installed = false;
                // Обновление — это новый загрузчик: версия из сборки лаунчера больше не держит.
                m.pinned_loader_version = None;
            })
            .await?;
        let old_jar = old.jar.clone();
        let meta = match self.install_locked(id).await {
            Ok(meta) => meta,
            Err(e) => {
                store
                    .modify(id, |m| {
                        m.game_version = old.game_version.clone();
                        m.installed = old.installed;
                        m.pinned_loader_version = old.pinned_loader_version.clone();
                    })
                    .await?;
                return Err(e);
            }
        };
        if let Some(old_jar) = old_jar.filter(|j| Some(j) != meta.jar.as_ref()) {
            let _ = tokio::fs::remove_file(game_dir.join(old_jar)).await;
        }

        let mut updated = Vec::new();
        let mut disabled = Vec::new();
        let mut notes = Vec::new();
        if let Some((plan, projects)) = plan {
            let folder = game_dir.join(mods::folder_name(meta.loader).unwrap_or("mods"));
            for item in plan.mods {
                match item.status {
                    ModCompatStatus::Ready => {
                        if !folder.join(&item.file).is_file() {
                            continue; // уже обновлён как зависимость
                        }
                        let Some(project) = projects.get(&item.file) else { continue };
                        match mods::install(&self.http, meta.loader, &target, &game_dir, project, true).await {
                            Ok(files) => {
                                self.follow_auth_plugin(&store, id, &files).await?;
                                updated.extend(files.into_iter().map(|f| f.file));
                            }
                            Err(e) => notes.push(format!("{}: не обновился ({e})", item.title)),
                        }
                    }
                    ModCompatStatus::Missing if plan.disable_missing => {
                        if let Err(e) = trialrun::disable(&game_dir, &folder, &item.file).await {
                            // Ядро уже новое: остальные моды всё равно надо обработать.
                            notes.push(format!("{}: ещё не вышел под {target}, уберите его из папки модов сами ({e})", item.title));
                            continue;
                        }
                        disabled.push(item.file.clone());
                        notes.push(format!("{}: ещё не вышел под {target}, убран в папку mods-disabled", item.title));
                    }
                    ModCompatStatus::Missing => {
                        notes.push(format!("{}: нет версии под {target}; оставлен, возможно, заработает и так", item.title))
                    }
                    ModCompatStatus::Unknown => {
                        notes.push(format!("{}: файл не с Modrinth, проверьте его совместимость сами", item.title))
                    }
                }
            }
            // Плагин защиты ников убран: защита больше не работает.
            let (auth, skin) = self.forget_plugins(&store, id, &disabled).await?;
            if auth {
                notes.push("Защита ников выключена: её мод ещё не вышел под новую версию".into());
            }
            if skin {
                notes.push("Скины Ely.by выключены: их мод ещё не вышел под новую версию".into());
            }
        }
        let meta = store.load(id)?;
        tracing::info!(
            "Сервер {id}: обновлён {} {} → {} (сборка {:?}), моды: {updated:?}, убраны: {disabled:?}",
            meta.loader.display_name(),
            old.game_version,
            meta.game_version,
            meta.loader_version
        );
        Ok(UpdateResult { meta, backup, updated, disabled, notes })
    }

    /// Hearth помнит плагин защиты ников по имени файла: если его обновили,
    /// запоминаем новое имя.
    async fn follow_auth_plugin(&self, store: &ServerStore, id: &str, files: &[mods::InstalledFile]) -> Result<()> {
        let meta = store.load(id)?;
        let renamed = |current: &Option<String>| {
            let current = current.as_deref()?;
            files.iter().find(|f| f.replaced.as_deref() == Some(current)).map(|f| f.file.clone())
        };
        let auth = renamed(&meta.auth_plugin);
        let skin = renamed(&meta.skin_plugin);
        if auth.is_none() && skin.is_none() {
            return Ok(());
        }
        // Плагин скинов тоже помним по имени файла.
        store
            .modify(id, |m| {
                if auth.is_some() {
                    m.auth_plugin = auth;
                }
                if skin.is_some() {
                    m.skin_plugin = skin;
                }
            })
            .await?;
        Ok(())
    }

    /// Файлы `removed` убраны из папки модов: если среди них защита ников или
    /// скины, Hearth о них забывает. Возвращает (была защита, были скины).
    async fn forget_plugins(&self, store: &ServerStore, id: &str, removed: &[String]) -> Result<(bool, bool)> {
        let meta = store.load(id)?;
        let auth = meta.auth_plugin.as_ref().is_some_and(|f| removed.contains(f));
        let skin = meta.skin_plugin.as_ref().is_some_and(|f| removed.contains(f));
        if auth || skin {
            store
                .modify(id, |m| {
                    if auth {
                        m.auth_plugin = None;
                        m.nick_protection = false;
                    }
                    if skin {
                        m.skin_plugin = None;
                        m.ely_skins = false;
                    }
                })
                .await?;
        }
        Ok((auth, skin))
    }

    /// Обновляет все плагины или моды, для которых вышли новые версии.
    pub async fn update_mods(&self, id: &str) -> Result<Vec<String>> {
        self.ensure_stopped(id, "обновить плагины и моды")?;
        let list = self.mods(id).await?;
        let mut updated = Vec::new();
        let mut failed = Vec::new();
        for item in list.items.iter().filter(|m| m.update.is_some()) {
            let Some(project) = &item.project_id else { continue };
            // Один не обновился — остальные всё равно обновляем.
            match self.install_mod(id, project).await {
                Ok(files) => updated.extend(files),
                Err(e) => failed.push(format!("{} ({e})", item.title)),
            }
        }
        if !failed.is_empty() {
            return Err(Error::other(format!("Обновлено файлов: {}. Не обновились: {}", updated.len(), failed.join("; "))));
        }
        Ok(updated)
    }

    pub async fn remove_mod(&self, id: &str, file: &str) -> Result<()> {
        self.ensure_stopped(id, "удалить плагин или мод")?;
        let _ops = self.mod_ops.lock().await;
        let _busy = self.begin_busy(id)?;
        let store = self.store();
        let meta = store.load(id)?;
        if meta.auth_plugin.as_deref() == Some(file) {
            return Err(Error::invalid("Это защита ников: выключить её можно в настройках сервера, раздел «Доступ»"));
        }
        if meta.skin_plugin.as_deref() == Some(file) {
            return Err(Error::invalid("Это скины Ely.by: выключить их можно в настройках сервера, раздел «Доступ»"));
        }
        let path = mods::mod_path(&store.game_dir(id), meta.loader, file)?;
        tokio::fs::remove_file(path).await?;
        tracing::info!("Сервер {id}: удалён {file}");
        Ok(())
    }

    // ---- пресет «Производительность» и предгенерация ----

    /// Моды-оптимизации (Fabric), server.properties и настройки Paper.
    /// Всё заработает после перезапуска. Моды без стабильной версии под эту
    /// версию игры пропускаются с объяснением.
    pub async fn apply_preset(&self, id: &str) -> Result<PresetResult> {
        let store = self.store();
        let meta = store.load(id)?;
        let mut result = PresetResult::default();

        if meta.loader.is_modded() {
            for (project, title) in presets::FABRIC_MODS {
                match mods::find_file(&self.http, meta.loader, &meta.game_version, project).await {
                    Ok(Some(file)) if file.stable => match self.install_mod(id, project).await {
                        Ok(files) if files.is_empty() => result.already.push(title.to_string()),
                        Ok(files) => result.installed.extend(files),
                        Err(e) => result.skipped.push(format!("{title}: {e}")),
                    },
                    Ok(Some(_)) => result.skipped.push(format!("{title}: под {} только тестовая версия", meta.game_version)),
                    Ok(None) => result.skipped.push(format!("{title}: нет версии под {}", meta.game_version)),
                    Err(e) => result.skipped.push(format!("{title}: {e}")),
                }
            }
        }

        let mut props = store.read_properties(id)?;
        let changes = presets::tune_properties(meta.loader, &mut props);
        if !changes.is_empty() {
            store.write_properties(id, &props).await?;
            result.settings.extend(changes);
        }

        if meta.loader.is_paper_like() {
            let path = store.game_dir(id).join("config").join("paper-world-defaults.yml");
            match tokio::fs::read_to_string(&path).await {
                Ok(mut text) => {
                    let mut changed = false;
                    for (key, value, what) in presets::PAPER_WORLD {
                        if presets::set_yaml_scalar(&mut text, key, value) == Some(true) {
                            result.settings.push(what.to_string());
                            changed = true;
                        }
                    }
                    if changed {
                        crate::fsx::write_atomic(&path, text.as_bytes()).await?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => result.paper_config_missing = true,
                Err(e) => return Err(e.into()),
            }
        }
        tracing::info!("Сервер {id}: пресет «Производительность»: {result:?}");
        Ok(result)
    }

    /// Запущенный и полностью загрузившийся сервер, на котором работает Chunky.
    async fn chunky_server(&self, id: &str) -> Result<Arc<RunningServer>> {
        let running = self
            .running(id)
            .ok_or_else(|| Error::invalid("Запустите сервер, чтобы предгенерировать мир"))?;
        if self.status(id) != ServerStatus::Running {
            return Err(Error::invalid("Подождите, пока сервер запустится"));
        }
        let reply = Self::rcon_command(&running, "chunky").await?;
        if is_unknown_command(&reply) {
            let meta = self.store().load(id)?;
            let installed = mods::list(&self.http, meta.loader, &meta.game_version, &self.store().game_dir(id))
                .await
                .is_ok_and(|l| l.items.iter().any(|m| m.project_id.as_deref() == Some(presets::CHUNKY)));
            return Err(Error::invalid(if installed {
                "Chunky поставлен, но ещё не загружен: перезапустите сервер"
            } else {
                "Для предгенерации нужен Chunky: поставьте его кнопкой выше"
            }));
        }
        Ok(running)
    }

    /// Предгенерация мира вокруг точки появления радиусом `radius` блоков.
    pub async fn pregen_start(&self, id: &str, radius: u32) -> Result<PregenStatus> {
        if !(100..=50_000).contains(&radius) {
            return Err(Error::invalid("Радиус: от 100 до 50 000 блоков"));
        }
        let running = self.chunky_server(id).await?;
        for command in ["chunky spawn".to_string(), format!("chunky radius {radius}")] {
            let reply = Self::rcon_command(&running, &command).await?;
            tracing::info!("Chunky {command}: {reply}");
        }
        let reply = Self::rcon_command(&running, "chunky start").await?;
        tracing::info!("Chunky start: {reply}");
        self.push_line(id, ConsoleStream::System, format!("Предгенерация мира: радиус {radius} блоков"));
        if reply.to_lowercase().contains("already") {
            return Err(Error::invalid("Предгенерация уже идёт"));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.pregen_status(id).await
    }

    pub async fn pregen_status(&self, id: &str) -> Result<PregenStatus> {
        let running = self.chunky_server(id).await?;
        let reply = Self::rcon_command(&running, "chunky progress").await?;
        Ok(presets::parse_progress(&reply))
    }

    pub async fn pregen_cancel(&self, id: &str) -> Result<()> {
        let running = self.chunky_server(id).await?;
        let reply = Self::rcon_command(&running, "chunky cancel").await?;
        tracing::info!("Chunky cancel: {reply}");
        // Chunky просит подтвердить отмену.
        if reply.to_lowercase().contains("confirm") {
            let reply = Self::rcon_command(&running, "chunky confirm").await?;
            tracing::info!("Chunky confirm: {reply}");
        }
        Ok(())
    }

    /// Удаляет сервер с диска. `delete_tunnel`: удалить и его адрес в аккаунте
    /// playit (если не получится, например без интернета, сервер всё равно удаляется).
    pub async fn delete(&self, id: &str, delete_tunnel: bool) -> Result<()> {
        let _guard = self.begin_critical(id)?;
        let store = self.store();
        let tunnel = store.load(id).ok().and_then(|m| m.playit);
        store.delete(id).await?;
        {
            let mut inner = self.lock();
            inner.statuses.remove(id);
            inner.consoles.remove(id);
            inner.stats.remove(id);
            inner.history.remove(id);
        }
        self.playit.release(id).await;
        self.direct.forget(id);
        if let (true, Some(tunnel)) = (delete_tunnel, tunnel) {
            if let Err(e) = self.playit.delete_tunnel(&tunnel.tunnel_id).await {
                tracing::warn!("Не удалось удалить туннель playit {} сервера {id}: {e}", tunnel.tunnel_id);
            }
        }
        Ok(())
    }

    // ---- доступ для друзей (playit.gg) ----

    /// Порт сервера. У работающего — тот, на котором он запущен (новый из настроек
    /// заработает после перезапуска). Иначе источник правды — server.properties:
    /// его могли поправить вручную.
    fn current_port(&self, store: &ServerStore, id: &str, meta: &ServerMeta) -> u16 {
        if let Some(running) = self.running(id) {
            return running.port;
        }
        store
            .read_properties(id)
            .ok()
            .and_then(|p| p.get("server-port").and_then(|p| p.trim().parse::<u16>().ok()))
            .unwrap_or(meta.port)
    }

    /// Создаёт серверу постоянный адрес для друзей. Если сервер запущен,
    /// адрес заработает сразу.
    pub async fn enable_friend_access(self: &Arc<Self>, id: &str) -> Result<ServerMeta> {
        let _ops = self.access_ops.lock().await;
        let store = self.store();
        let meta = store.load(id)?;
        if let Some(tunnel) = &meta.playit {
            // Туннель есть. Создаём новый, только если его удалили в панели playit.
            if !self.playit.tunnel_missing(&tunnel.tunnel_id).await {
                return Ok(meta);
            }
        }
        let port = self.current_port(&store, id, &meta);
        let tunnel_id = self.playit.create_tunnel(id, port).await?;
        let tunnel = PlayitTunnel {
            tunnel_id: tunnel_id.clone(),
            local_port: port,
            created_at: chrono::Utc::now(),
        };
        let meta = match store.modify(id, |m| m.playit = Some(tunnel)).await {
            Ok(meta) => meta,
            Err(e) => {
                // Сервер удалили, пока создавался адрес: лишний туннель в аккаунте не нужен.
                if let Err(e) = self.playit.delete_tunnel(&tunnel_id).await {
                    tracing::warn!("Туннель playit {tunnel_id} не удалён: {e}");
                }
                return Err(e);
            }
        };
        if self.running(id).is_some() {
            self.start_friend_access(id, &meta, port);
        }
        Ok(meta)
    }

    // ---- пиратский режим ----

    /// Включает или выключает вход с пиратских клиентов. Сервер должен быть
    /// остановлен. Порядок: бэкап мира → плагин авторизации → перенос вещей
    /// игроков на новые UUID → server.properties.
    ///
    /// `protect`: поставить защиту ников паролем (AuthMe/EasyAuth). Для
    /// маленькой компании друзей её можно не ставить. Если плагин не вышел
    /// под эту версию игры, вернётся `AuthUnavailable`, и интерфейс предложит
    /// включить без защиты.
    pub async fn set_pirate_mode(&self, id: &str, enable: bool, protect: bool) -> Result<PirateResult> {
        let _guard = self.begin_critical(id)?;
        let store = self.store();
        let mut meta = store.load(id)?;
        let mut props = store.read_properties(id)?;
        let game_dir = store.game_dir(id);
        let level = level_name(&store, id)?;
        if meta.pirate_mode == enable {
            return Ok(PirateResult { meta, backup: None, migrated: 0, auth: None });
        }

        let plugin = pirate::auth_plugin_for(meta.loader).filter(|_| protect);

        // На какие UUID переносить вещи, достижения и права игроков. Узнаём до любых
        // изменений: без ответа Mojang выключить режим нельзя — игроки зашли бы с пустым инвентарём.
        let map: HashMap<Uuid, Uuid> = if enable {
            pirate::known_players(&game_dir).iter().map(|(name, uuid)| (*uuid, pirate::offline_uuid(name))).collect()
        } else {
            // В пиратском режиме файлы игрока лежат под UUID, посчитанным из ника.
            self.offline_to_online(&game_dir).await?
        };
        let map: HashMap<Uuid, Uuid> = map.into_iter().filter(|(a, b)| a != b).collect();

        let backup = {
            let _backup = self.begin_backup(id)?;
            backups::backup_world(&game_dir, &level, &store.backups_dir(id), BackupKind::Pirate).await?
        };

        let mut auth = None;
        if enable {
            if let Some(plugin) = &plugin {
                let file = pirate::install_auth(&self.http, plugin, &game_dir, &meta.game_version).await?;
                meta.auth_plugin = Some(file);
                auth = Some(plugin.title.to_string());
            }
            meta.nick_protection = meta.auth_plugin.is_some();
            // Скины Ely.by: без них все игроки без лицензии бегают «Стивами».
            // Не вышли под эту версию — режим всё равно включается.
            if meta.skin_plugin.is_none() && skins::skin_plugin_for(meta.loader).is_some() {
                match skins::install(&self.http, meta.loader, &game_dir, &meta.game_version).await {
                    Ok(file) => meta.skin_plugin = Some(file),
                    Err(e) => tracing::warn!("Сервер {id}: скины Ely.by не поставлены: {e}"),
                }
            }
            meta.ely_skins = meta.skin_plugin.is_some();
        } else {
            remove_auth_plugin(&mut meta, &game_dir).await;
            // С лицензией скины и так настоящие: плагин скинов только мешал бы.
            remove_skin_plugin(&mut meta, &game_dir).await;
        }

        // Вещи, достижения и права игроков: на новые UUID.
        let migrated = {
            let world = game_dir.join(&level);
            let gd = game_dir.clone();
            let map = map.clone();
            tokio::task::spawn_blocking(move || {
                let n = pirate::migrate_player_files(&world, &map);
                pirate::migrate_lists(&gd, &map);
                n
            })
            .await?
        };

        props.set("online-mode", if enable { "false" } else { "true" });
        // Пиратские клиенты не подписывают чат: без этого им нельзя писать сообщения.
        props.set("enforce-secure-profile", if enable { "false" } else { "true" });
        store.write_properties(id, &props).await?;

        let meta = store
            .modify(id, |m| {
                m.pirate_mode = enable;
                m.auth_plugin = meta.auth_plugin;
                m.nick_protection = meta.nick_protection;
                m.skin_plugin = meta.skin_plugin;
                m.ely_skins = meta.ely_skins;
            })
            .await?;
        tracing::info!(
            "Пиратский режим сервера {id}: {} (авторизация: {auth:?}, перенесено игроков: {migrated})",
            if enable { "включён" } else { "выключен" }
        );
        Ok(PirateResult {
            meta,
            backup: backup.map(|p| p.to_string_lossy().into_owned()),
            migrated: migrated as u32,
            auth,
        })
    }

    /// Включает или убирает защиту ников (пароль при входе) на сервере в
    /// пиратском режиме. Сервер должен быть остановлен. Пароли игроков при
    /// выключении сохраняются в данных плагина.
    pub async fn set_nick_protection(&self, id: &str, on: bool) -> Result<ServerMeta> {
        let _guard = self.begin_busy(id)?;
        let store = self.store();
        let mut meta = store.load(id)?;
        if !meta.pirate_mode {
            return Err(Error::invalid("Защита ников нужна только при входе с пиратских клиентов"));
        }
        let game_dir = store.game_dir(id);
        if on {
            let plugin = pirate::auth_plugin_for(meta.loader)
                .ok_or_else(|| Error::AuthUnavailable(format!("Для {} Hearth пока не умеет ставить защиту ников", meta.loader.display_name())))?;
            if meta.auth_plugin.is_none() {
                meta.auth_plugin = Some(pirate::install_auth(&self.http, &plugin, &game_dir, &meta.game_version).await?);
            }
        } else {
            remove_auth_plugin(&mut meta, &game_dir).await;
        }
        store
            .modify(id, |m| {
                m.nick_protection = on;
                m.auth_plugin = meta.auth_plugin;
            })
            .await
    }

    /// Включает или убирает скины Ely.by на сервере в пиратском режиме.
    /// Сервер должен быть остановлен.
    pub async fn set_ely_skins(&self, id: &str, on: bool) -> Result<ServerMeta> {
        let _guard = self.begin_busy(id)?;
        let store = self.store();
        let mut meta = store.load(id)?;
        if !meta.pirate_mode {
            return Err(Error::invalid("Скины Ely.by нужны только при входе с пиратских клиентов"));
        }
        let game_dir = store.game_dir(id);
        if on {
            if meta.skin_plugin.is_none() {
                meta.skin_plugin = Some(skins::install(&self.http, meta.loader, &game_dir, &meta.game_version).await?);
            } else {
                skins::configure(&game_dir, meta.loader)?;
            }
        } else {
            remove_skin_plugin(&mut meta, &game_dir).await;
        }
        let meta = store
            .modify(id, |m| {
                m.ely_skins = on;
                m.skin_plugin = meta.skin_plugin;
            })
            .await?;
        tracing::info!("Сервер {id}: скины Ely.by {}", if on { "включены" } else { "выключены" });
        Ok(meta)
    }

    /// Пробует прямое подключение (проброс порта на роутере). Если получилось,
    /// сервер дальше работает напрямую, без playit. Если нет, в ответе причина,
    /// и интерфейс предлагает playit.
    pub async fn try_direct_access(self: &Arc<Self>, id: &str) -> Result<DirectAttempt> {
        let _ops = self.access_ops.lock().await;
        let store = self.store();
        let meta = store.load(id)?;
        let port = self.current_port(&store, id, &meta);
        let running = self.running(id).is_some();
        match self.direct.probe(id, port, running).await {
            Ok(address) => {
                tracing::info!("Прямое подключение для сервера {id}: {address}");
                let meta = match store.modify(id, |m| m.direct_access = true).await {
                    Ok(meta) => meta,
                    Err(e) => {
                        self.direct.forget(id);
                        return Err(e);
                    }
                };
                // Сервер остановили, пока роутер открывал порт: держать порт открытым незачем.
                if running && self.running(id).is_none() {
                    self.direct.stop(id);
                }
                // Интерфейс перечитает сервер и увидит, что доступ включён.
                self.direct.notify(id);
                Ok(DirectAttempt {
                    meta,
                    address: Some(address),
                    reason: None,
                })
            }
            Err(e) => {
                tracing::info!("Прямое подключение для сервера {id} недоступно: {e}");
                Ok(DirectAttempt {
                    meta,
                    address: None,
                    reason: Some(e.to_string()),
                })
            }
        }
    }

    /// Убирает адрес для друзей: проброс порта снимается, туннель удаляется из аккаунта playit.
    pub async fn disable_friend_access(&self, id: &str) -> Result<ServerMeta> {
        let _ops = self.access_ops.lock().await;
        let store = self.store();
        let meta = store.load(id)?;
        if meta.direct_access {
            self.direct.forget(id);
            let meta = store.modify(id, |m| m.direct_access = false).await?;
            self.sink.emit(Event::Direct(crate::direct::DirectEvent {
                server_id: id.to_string(),
                info: DirectInfo::default(),
            }));
            return Ok(meta);
        }
        if let Some(tunnel) = &meta.playit {
            match self.playit.delete_tunnel(&tunnel.tunnel_id).await {
                Ok(()) => {}
                // Без интернета пусть попробует позже: иначе туннель останется в аккаунте.
                Err(e @ Error::Network(_)) => return Err(e),
                // Остальное (playit не подключён, отказ API) не должно мешать отключить доступ:
                // агент для этого сервера больше не запускается, а туннель можно удалить в панели playit.
                Err(e) => tracing::warn!("Туннель playit {} не удалён: {e}", tunnel.tunnel_id),
            }
        }
        let meta = store.modify(id, |m| m.playit = None).await?;
        self.playit.release(id).await;
        Ok(meta)
    }

    /// Доступ для друзей ещё не настроен: Hearth делает это сам при запуске.
    /// Сначала напрямую (порт на роутере), иначе playit, если он уже подключён.
    /// Если playit не подключён, интерфейс предложит войти в него: без
    /// пользователя этого не сделать.
    fn auto_friend_access(self: &Arc<Self>, id: &str) {
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            this.direct.set_state(&id, DirectState::Opening, None);
            let reason = match this.try_direct_access(&id).await {
                Ok(attempt) if attempt.address.is_some() => {
                    if let Some(address) = attempt.address {
                        this.push_line(&id, ConsoleStream::System, format!("Адрес для друзей: {address}"));
                    }
                    return;
                }
                Ok(attempt) => attempt.reason.unwrap_or_default(),
                Err(e) => e.to_string(),
            };
            if this.running(&id).is_none() {
                this.direct.set_state(&id, DirectState::Off, None);
                return;
            }
            this.direct.set_state(&id, DirectState::Failed, Some(reason.clone()));
            if this.playit.linked() {
                // Адрес появится через playit; enable сам поднимет агент для запущенного сервера.
                if let Err(e) = this.enable_friend_access(&id).await {
                    this.push_line(&id, ConsoleStream::System, format!("Доступ для друзей не включился: {e}"));
                }
            } else {
                this.push_line(
                    &id,
                    ConsoleStream::System,
                    format!("Напрямую друзья подключиться не смогут ({reason}). Войдите в playit.gg на вкладке «Обзор»."),
                );
            }
        });
    }

    /// Сервер с доступом для друзей запустился: поправить порт туннеля, если
    /// он поменялся, и поднять агент playit. Ошибки пишутся в консоль сервера.
    fn start_friend_access(self: &Arc<Self>, id: &str, meta: &ServerMeta, port: u16) {
        if meta.direct_access {
            self.direct.start(id, port);
            return;
        }
        let Some(tunnel) = meta.playit.clone() else {
            self.auto_friend_access(id);
            return;
        };
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            if tunnel.local_port != port {
                match this.playit.configure_port(&tunnel.tunnel_id, port).await {
                    Ok(()) => {
                        let _ops = this.access_ops.lock().await;
                        let _ = this
                            .store()
                            .modify(&id, |m| {
                                if let Some(t) = m.playit.as_mut().filter(|t| t.tunnel_id == tunnel.tunnel_id) {
                                    t.local_port = port;
                                }
                            })
                            .await;
                    }
                    Err(e) => this.push_line(&id, ConsoleStream::System, format!("Доступ для друзей: {e}")),
                }
            }
            if this.running(&id).is_none() {
                return;
            }
            let result = this.playit.acquire(&id).await;
            if this.running(&id).is_none() {
                // Сервер успел остановиться, пока запускался агент.
                this.playit.release(&id).await;
                return;
            }
            match result {
                Ok(()) => {
                    if let Some(address) = this.playit.address(&tunnel.tunnel_id) {
                        this.push_line(&id, ConsoleStream::System, format!("Адрес для друзей: {address}"));
                    }
                }
                Err(e) => this.push_line(&id, ConsoleStream::System, format!("Доступ для друзей не включился: {e}")),
            }
        });
    }

    pub fn properties(&self, id: &str) -> Result<Vec<PropertyEntry>> {
        Ok(self
            .store()
            .read_properties(id)?
            .entries()
            .into_iter()
            .map(|(key, value)| PropertyEntry { key, value })
            .collect())
    }

    /// Меняет server.properties. На работающем сервере изменения вступят в силу
    /// после перезапуска.
    pub async fn set_properties(&self, id: &str, entries: Vec<PropertyEntry>) -> Result<()> {
        let store = self.store();
        let meta = store.load(id)?;
        let mut props = store.read_properties(id)?;
        let mut new_port = None;
        for entry in entries {
            let key = entry.key.trim();
            if key.is_empty() || key.contains(['\n', '\r']) || entry.value.contains(['\n', '\r']) {
                return Err(Error::invalid(format!("Некорректная настройка «{}»", entry.key)));
            }
            if key == "server-port" {
                let port: u16 = entry
                    .value
                    .trim()
                    .parse()
                    .ok()
                    .filter(|p| *p >= 1024)
                    .ok_or_else(|| Error::invalid("Порт должен быть числом от 1024 до 65535"))?;
                new_port = Some(port).filter(|p| *p != meta.port);
            }
            if key == "level-name" && !entry.value.trim().is_empty() {
                servers::validate_level_name(entry.value.trim())?;
            }
            props.set(key, &entry.value);
        }
        store.write_properties(id, &props).await?;
        if let Some(port) = new_port {
            store.modify(id, |m| m.port = port).await?;
        }
        Ok(())
    }

    // ---- установка ----

    pub async fn install(&self, id: &str) -> Result<ServerMeta> {
        let _guard = self.begin_busy(id)?;
        self.install_locked(id).await
    }

    /// Установка, когда отметка «занят» уже взята вызывающим.
    async fn install_locked(&self, id: &str) -> Result<ServerMeta> {
        self.set_status(id, ServerStatus::Installing);
        let result = self.do_install(id).await;
        match &result {
            Ok(_) => self.emit_install(id, InstallProgress::step(InstallStage::Done, "Сервер установлен")),
            Err(e) => {
                self.emit_install(id, InstallProgress::step(InstallStage::Failed, e.to_string()));
                self.push_line(id, ConsoleStream::System, format!("Установка не удалась: {e}"));
            }
        }
        self.set_status(id, ServerStatus::Stopped);
        result
    }

    async fn do_install(&self, id: &str) -> Result<ServerMeta> {
        let store = self.store();
        let mut meta = store.load(id)?;
        let title = format!("{} {}", meta.loader.display_name(), meta.game_version);

        self.emit_install(
            id,
            InstallProgress::step(InstallStage::Resolving, format!("Получаю данные о {title}")),
        );
        let pinned = meta.pinned_loader_version.clone();
        let artifact = providers::resolve_pinned(&self.http, meta.loader, &meta.game_version, pinned.as_deref()).await?;
        if let Some(want) = pinned.filter(|want| artifact.loader_version.as_ref() != Some(want)) {
            let got = artifact.loader_version.as_deref().unwrap_or("последней версии");
            self.push_line(
                id,
                ConsoleStream::System,
                format!("{} {want}, как в сборке, не найден — ставлю {got}.", meta.loader.display_name()),
            );
        }

        let java_msg = format!("Подготавливаю Java {}", artifact.java_major);
        self.emit_install(id, InstallProgress::step(InstallStage::Java, java_msg.clone()));
        let (java_major, java_exe) = self
            .java
            .ensure(artifact.java_major, progress_reporter(&self.sink, id, InstallStage::Java, java_msg))
            .await?;

        let game_dir = store.game_dir(id);
        // Сначала скачиваем всё рядом, потом меняем разом: если второй файл не
        // скачался, прежняя версия сервера остаётся целой.
        let fresh = |name: &str| game_dir.join(format!("{name}.new"));
        let specs: Vec<_> = artifact.extra.iter().chain(std::iter::once(&artifact.jar)).collect();
        for spec in &specs {
            let msg = format!("Скачиваю {}", spec.file_name);
            self.emit_install(id, InstallProgress::step(InstallStage::Server, msg.clone()));
            let result = self
                .http
                .download(
                    &spec.url,
                    &fresh(&spec.file_name),
                    spec.checksum.as_ref(),
                    progress_reporter(&self.sink, id, InstallStage::Server, msg),
                )
                .await;
            if let Err(e) = result {
                for spec in &specs {
                    let _ = tokio::fs::remove_file(fresh(&spec.file_name)).await;
                }
                return Err(e);
            }
        }
        for spec in &specs {
            crate::fsx::rename_with_retry(&fresh(&spec.file_name), &game_dir.join(&spec.file_name)).await?;
        }

        // Пиратский режим выбран в мастере: ставим защиту ников вместе с сервером.
        if meta.pirate_mode && meta.nick_protection && meta.auth_plugin.is_none() {
            if let Some(plugin) = pirate::auth_plugin_for(meta.loader) {
                self.emit_install(
                    id,
                    InstallProgress::step(InstallStage::Server, format!("Ставлю защиту ников ({})", plugin.title)),
                );
                match pirate::install_auth(&self.http, &plugin, &game_dir, &meta.game_version).await {
                    Ok(file) => meta.auth_plugin = Some(file),
                    Err(Error::AuthUnavailable(reason)) => {
                        // Сервер всё равно запустится: без защиты, но с понятным объяснением.
                        meta.nick_protection = false;
                        self.push_line(
                            id,
                            ConsoleStream::System,
                            format!("Защита ников не поставлена: {reason}. Включить её можно позже в настройках сервера."),
                        );
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        // Скины Ely.by выбраны в мастере: ставим вместе с сервером. Не вышли под
        // эту версию игры — сервер всё равно запустится, с объяснением в консоли.
        if meta.pirate_mode && meta.ely_skins && meta.skin_plugin.is_none() {
            if let Some(plugin) = skins::skin_plugin_for(meta.loader) {
                self.emit_install(id, InstallProgress::step(InstallStage::Server, format!("Ставлю скины Ely.by ({})", plugin.title)));
                match skins::install(&self.http, meta.loader, &game_dir, &meta.game_version).await {
                    Ok(file) => meta.skin_plugin = Some(file),
                    Err(e) => {
                        meta.ely_skins = false;
                        self.push_line(
                            id,
                            ConsoleStream::System,
                            format!("Скины Ely.by не поставлены: {e}. Включить их можно позже в настройках сервера."),
                        );
                    }
                }
            }
        }

        // NeoForge и Forge: скачан установщик, запускаем его. Он сам качает
        // Minecraft и библиотеки и создаёт файл аргументов запуска.
        let launch = match &artifact.installer_args {
            Some(args_file) => {
                let msg = format!("Устанавливаю {title}: скачиваются библиотеки, это пара минут");
                self.emit_install(id, InstallProgress::step(InstallStage::Server, msg));
                self.run_installer(id, &java_exe, &game_dir, &artifact.jar.file_name).await?;
                if !game_dir.join(args_file).is_file() {
                    return Err(Error::other(format!(
                        "Установщик {} завершился, но не создал файл запуска. Подробности в консоли.",
                        meta.loader.display_name()
                    )));
                }
                args_file.clone()
            }
            None => artifact.jar.file_name.clone(),
        };

        // Установка идёт минуты: записываем только своё, чтобы не затереть
        // настройки, которые за это время поменяли.
        store
            .modify(id, |m| {
                m.jar = Some(launch);
                m.java_major = Some(java_major);
                m.jvm_flags = artifact.jvm_flags;
                m.loader_version = artifact.loader_version;
                m.installed = true;
                m.auth_plugin = meta.auth_plugin;
                m.nick_protection = meta.nick_protection;
                m.skin_plugin = meta.skin_plugin;
                m.ely_skins = meta.ely_skins;
            })
            .await
    }

    /// Запускает установщик NeoForge/Forge (`--install-server`) в папке сервера.
    /// Его вывод идёт в консоль сервера; после установки сам установщик и его
    /// лог удаляются.
    async fn run_installer(&self, id: &str, java: &std::path::Path, game_dir: &std::path::Path, installer: &str) -> Result<()> {
        let result = self.run_installer_process(id, java, game_dir, installer).await;
        let _ = tokio::fs::remove_file(game_dir.join(installer)).await;
        let _ = tokio::fs::remove_file(game_dir.join(format!("{installer}.log"))).await;
        result
    }

    async fn run_installer_process(&self, id: &str, java: &std::path::Path, game_dir: &std::path::Path, installer: &str) -> Result<()> {
        let mut cmd = tokio::process::Command::new(java);
        // `--installServer` понимают и Forge, и NeoForge (у NeoForge есть ещё `--install-server`).
        cmd.args(["-jar", installer, "--installServer", "."])
            .current_dir(game_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|e| Error::other(format!("Не удалось запустить установщик: {e}")))?;
        #[cfg(windows)]
        if let (Some(job), Some(handle)) = (&self.job, child.raw_handle()) {
            let _ = job.assign(handle);
        }
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let pump = |reader: Box<dyn AsyncRead + Unpin + Send>| async move {
            // Не `lines()`: на русской Windows вывод бывает не в UTF-8, и чтение оборвалось бы.
            let mut reader = BufReader::new(reader);
            let mut out = Vec::new();
            let mut buf = Vec::new();
            while reader.read_until(b'\n', &mut buf).await.is_ok_and(|n| n > 0) {
                out.push(process::decode_line(&buf));
                buf.clear();
            }
            out
        };
        let (status, out, err) = tokio::join!(child.wait(), pump(Box::new(stdout)), pump(Box::new(stderr)));
        let status = status?;
        // В консоль — только итог и ошибки: полный лог установщика очень длинный.
        // Только итог и настоящие ошибки: в именах библиотек и классов бывают
        // «errorprone» и «…FailedProblem», а успешных шагов сотни.
        for line in out.iter().chain(err.iter()).filter(|l| {
            l.to_lowercase().contains("installed successfully") || l.contains("ERROR") || l.contains("Exception:")
        }) {
            self.push_line(id, ConsoleStream::System, format!("Установщик: {line}"));
        }
        if !status.success() {
            for line in err.iter().rev().take(5).rev() {
                self.push_line(id, ConsoleStream::Stderr, line.clone());
            }
            return Err(Error::other(format!("Установщик завершился с ошибкой (код {})", status.code().unwrap_or(-1))));
        }
        Ok(())
    }

    // ---- запуск и остановка ----

    pub async fn start(self: &Arc<Self>, id: &str) -> Result<()> {
        let _guard = self.begin_busy(id)?;
        let store = self.store();
        let mut meta = store.load(id)?;
        let accepted_at = meta.eula_accepted_at.ok_or(Error::EulaNotAccepted)?;
        let game_dir = store.game_dir(id);

        // До установки: её сообщения (например, «защита ников не поставлена») должны остаться видны.
        if let Some(console) = self.lock().consoles.get_mut(id) {
            console.clear();
        }

        let jar_missing = meta
            .jar
            .as_ref()
            .is_none_or(|jar| !game_dir.join(jar).is_file());
        if !meta.installed || jar_missing {
            meta = self.install_locked(id).await?;
        }
        let jar = meta
            .jar
            .clone()
            .ok_or_else(|| Error::other("Не удалось определить файл сервера"))?;

        // Источник правды для порта — server.properties: его могли поправить вручную.
        let mut props = store.read_properties(id)?;
        let port = props
            .get("server-port")
            .and_then(|p| p.trim().parse::<u16>().ok())
            .unwrap_or(meta.port);
        {
            // Порт занимаем сразу: до попадания в `running` ещё далеко (может качаться Java).
            let mut inner = self.lock();
            if inner.running.values().any(|r| r.port == port) || inner.starting_ports.values().any(|p| *p == port) {
                return Err(Error::PortBusy(port));
            }
            inner.starting_ports.insert(id.to_string(), port);
        }
        if !port_is_free(port) {
            return Err(Error::PortBusy(port));
        }

        // Служебный канал для списка игроков, TPS и команд из вкладки «Игроки»:
        // новый случайный порт и пароль при каждом запуске.
        let rcon_port = rcon::free_port().filter(|p| *p != port).unwrap_or(port.wrapping_add(10));
        let rcon_password = rcon::random_password();
        props.set("enable-rcon", "true");
        props.set("rcon.port", &rcon_port.to_string());
        props.set("rcon.password", &rcon_password);
        props.set("broadcast-rcon-to-ops", "false");
        store.write_properties(id, &props).await?;

        servers::write_eula(&game_dir, accepted_at).await?;
        // AuthMe создаёт config.yml при первом запуске: со второго запуска он говорит по-русски.
        if meta.pirate_mode && meta.loader.is_paper_like() && !meta.auth_lang_set && pirate::authme_russian(&game_dir) {
            meta = store.modify(id, |m| m.auth_lang_set = true).await?;
        }
        // Плагин скинов мог пересоздать свои настройки: Ely.by должен оставаться включён.
        if meta.skin_plugin.is_some() {
            if let Err(e) = skins::configure(&game_dir, meta.loader) {
                tracing::warn!("Сервер {id}: не удалось настроить скины Ely.by: {e}");
            }
        }
        let required = meta
            .java_major
            .unwrap_or_else(|| java::fallback_major(&meta.game_version));
        let (java_major, java_exe) = self.java.ensure(required, |_, _| {}).await?;
        let args = process::build_args(&meta, &jar, java_major);

        self.push_line(
            id,
            ConsoleStream::System,
            format!(
                "Запуск {} {} (Java {java_major}, память {} МБ, порт {port})",
                meta.loader.display_name(),
                meta.game_version,
                meta.memory_mb
            ),
        );
        self.set_status(id, ServerStatus::Starting);

        let mut cmd = tokio::process::Command::new(&java_exe);
        cmd.args(&args)
            .current_dir(&game_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                self.push_line(id, ConsoleStream::System, format!("Не удалось запустить Java: {e}"));
                self.set_status(id, ServerStatus::Stopped);
                return Err(Error::other(format!("Не удалось запустить Java: {e}")));
            }
        };

        #[cfg(windows)]
        if let (Some(job), Some(handle)) = (&self.job, child.raw_handle()) {
            if let Err(e) = job.assign(handle) {
                tracing::warn!("Не удалось привязать сервер {id} к Job Object: {e}");
            }
        }

        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let (exit_tx, exit_rx) = watch::channel(false);
        let running = Arc::new(RunningServer {
            stdin: tokio::sync::Mutex::new(stdin),
            kill_tx: Mutex::new(Some(kill_tx)),
            stop_requested: AtomicBool::new(false),
            exited: exit_rx,
            port,
            pid: child.id(),
            rcon_port,
            rcon_password,
            rcon: tokio::sync::Mutex::new(None),
            stats_wake: tokio::sync::Notify::new(),
            is_paper: meta.loader.is_paper_like(),
            auto_stop_minutes: AtomicU32::new(meta.auto_stop_minutes),
            backup_every_minutes: AtomicU32::new(meta.auto_backup.every_minutes),
            backup_failed: AtomicBool::new(false),
            crash_report: AtomicBool::new(false),
            saved_after_crash: AtomicBool::new(false),
        });
        self.lock().running.insert(id.to_string(), running.clone());
        self.report_to_watchdog();
        self.spawn_stats(id, running.clone());

        let out_task = self.spawn_reader(id, stdout, ConsoleStream::Stdout);
        let err_task = self.spawn_reader(id, stderr, ConsoleStream::Stderr);

        let this = self.clone();
        let id_owned = id.to_string();
        let id = id.to_string();
        tokio::spawn(async move {
            let kill = async move {
                // Ошибка значит, что отправитель уничтожен без команды: ждём обычного выхода.
                if kill_rx.await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            let exit = tokio::select! {
                status = child.wait() => status,
                _ = kill => {
                    let _ = child.kill().await;
                    child.wait().await
                }
            };
            // Даём дочитать последние строки вывода.
            let _ = tokio::time::timeout(Duration::from_secs(3), async {
                let _ = out_task.await;
                let _ = err_task.await;
            })
            .await;

            let code = exit.ok().and_then(|s| s.code());
            let requested = running.stop_requested.load(Ordering::SeqCst);
            // Код 0 бывает и у падения: Minecraft пишет отчёт и завершается «нормально».
            let crashed = running.crash_report.load(Ordering::SeqCst) || this.status(&id) == ServerStatus::Starting;
            {
                let mut inner = this.lock();
                inner.running.remove(&id);
                inner.stats.remove(&id);
            }
            this.report_to_watchdog();
            let (status, message) = if requested || (code == Some(0) && !crashed) {
                (ServerStatus::Stopped, "Сервер остановлен".to_string())
            } else {
                let code_text = code.map_or("неизвестен".to_string(), |c| c.to_string());
                (
                    ServerStatus::Crashed { code },
                    format!("Сервер неожиданно завершился (код {code_text}). Подробности в строках выше."),
                )
            };
            this.push_line(&id, ConsoleStream::System, message);
            this.direct.stop(&id);
            this.set_status(&id, status);
            let _ = exit_tx.send(true);
            this.playit.release(&id).await;
            // Пока агент останавливался, сервер могли запустить снова (перезапуск).
            if let Some(meta) = this.running(&id).and_then(|_| this.store().load(&id).ok()) {
                if meta.playit.is_some() && !meta.direct_access {
                    if let Err(e) = this.playit.acquire(&id).await {
                        tracing::warn!("Сервер {id}: агент playit не запустился: {e}");
                    }
                }
            }
        });
        self.start_friend_access(&id_owned, &meta, port);
        if meta.launcher_instance.is_some() && !self.lock().trials.contains(&id_owned) {
            self.warn_about_pack(&id_owned);
        }
        Ok(())
    }

    fn spawn_reader<R>(self: &Arc<Self>, id: &str, reader: R, stream: ConsoleStream) -> tokio::task::JoinHandle<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut buf = Vec::with_capacity(256);
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break,
                    Ok(_) => this.on_output(&id, stream, process::decode_line(&buf)),
                    Err(e) => {
                        tracing::warn!("Чтение вывода сервера {id} прервано: {e}");
                        break;
                    }
                }
            }
        })
    }

    /// Следит за падением: Minecraft пишет отчёт, сохраняет мир и должен
    /// завершиться, но моды часто держат процесс живым. Тогда сервер числился бы
    /// работающим, а команда `stop` уходила бы в никуда.
    fn watch_crash(self: &Arc<Self>, id: &str, text: &str) {
        let report = text.contains("This crash report has been saved to");
        let stopping = text.contains("Stopping server");
        let saved = text.contains("All dimensions are saved");
        if !(report || stopping || saved) {
            return;
        }
        let Some(running) = self.running(id) else { return };
        let plain = process::strip_ansi(text);
        let message = process::log_message(&plain);
        if message.starts_with("This crash report has been saved to") {
            running.crash_report.store(true, Ordering::SeqCst);
        } else if saved && !message.starts_with('<') && running.crash_report.load(Ordering::SeqCst) {
            running.saved_after_crash.store(true, Ordering::SeqCst);
        } else if message.trim_end() == "Stopping server"
            && running.crash_report.load(Ordering::SeqCst)
            && !running.stop_requested.load(Ordering::SeqCst)
        {
            self.set_status(id, ServerStatus::Stopping);
            let this = self.clone();
            let id = id.to_string();
            tokio::spawn(async move {
                let started = Instant::now();
                loop {
                    let limit = if running.saved_after_crash.load(Ordering::SeqCst) { CRASH_LINGER } else { CRASH_LINGER_MAX };
                    if wait_exit(&running, Duration::from_secs(1)).await.is_ok() {
                        return;
                    }
                    if started.elapsed() >= limit {
                        break;
                    }
                }
                this.push_line(&id, ConsoleStream::System, "Сервер упал, но его процесс не закрылся сам: завершаю.".into());
                running.terminate();
            });
        }
    }

    fn on_output(self: &Arc<Self>, id: &str, stream: ConsoleStream, text: String) {
        let ready = process::is_ready_line(&text);
        // Только при запуске: потом те же слова может написать игрок в чате.
        let hint = process::hint_for_line(&text).filter(|_| self.status(id) == ServerStatus::Starting);
        if stream == ConsoleStream::Stdout {
            self.watch_crash(id, &text);
        }
        // Игрок зашёл или вышел: обновить список онлайн сразу, а не через 5 секунд.
        if text.contains(" joined the game") || text.contains(" left the game") {
            if let Some(running) = self.running(id) {
                running.stats_wake.notify_one();
            }
        }
        self.push_line(id, stream, text);
        if let Some(hint) = hint {
            self.push_line(id, ConsoleStream::System, hint.to_string());
        }
        if ready && self.status(id) == ServerStatus::Starting {
            self.set_status(id, ServerStatus::Running);
        }
    }

    // ---- пробный запуск сервера из сборки ----

    fn emit_trial(&self, id: &str, attempt: u32, message: impl Into<String>) {
        self.sink.emit(Event::Trial(TrialEvent {
            server_id: id.to_string(),
            attempt,
            max_attempts: TRIAL_ATTEMPTS,
            message: message.into(),
        }));
    }

    fn console_seq(&self, id: &str) -> u64 {
        self.lock().consoles.get(id).map_or(0, ConsoleBuffer::next_seq)
    }

    /// Ждёт, пока процесс сервера завершится (не дольше двух минут).
    async fn wait_stopped(&self, id: &str) {
        if let Some(running) = self.running(id) {
            let _ = wait_exit(&running, Duration::from_secs(120)).await;
        }
    }

    /// Пробный запуск сервера из сборки. Сервер запускается; если он упал или
    /// запустился, но мод полез в клиентский код, по логу и отчёту о падении
    /// ищется виноватый мод. Он уходит в `mods-disabled` (не удаляется), а
    /// недостающая зависимость серверного мода докладывается из сборки. Потом —
    /// новая попытка, не больше `TRIAL_ATTEMPTS`. Удачный запуск оставляет
    /// сервер работать.
    pub async fn trial_run(self: &Arc<Self>, id: &str) -> Result<TrialReport> {
        {
            let mut inner = self.lock();
            if !inner.trials.insert(id.to_string()) {
                return Err(Error::Busy);
            }
            inner.trial_cancel.remove(id);
        }
        let _guard = TrialGuard { manager: self, id: id.to_string() };
        let result = self.trial_loop(id).await;
        match &result {
            Ok(r) => tracing::info!(
                "Сервер {id}: пробный запуск, успех {}, попыток {}, убраны {:?}, добавлены {:?}, проблема {:?}",
                r.ok,
                r.attempts,
                r.removed.iter().map(|m| &m.file).collect::<Vec<_>>(),
                r.added.iter().map(|m| &m.file).collect::<Vec<_>>(),
                r.problem
            ),
            Err(e) => tracing::warn!("Сервер {id}: пробный запуск прерван: {e}"),
        }
        result
    }

    async fn trial_loop(self: &Arc<Self>, id: &str) -> Result<TrialReport> {
        let store = self.store();
        let meta = store.load(id)?;
        let game_dir = store.game_dir(id);
        let mods_dir = game_dir.join(mods::folder_name(meta.loader).unwrap_or("mods"));
        // Моды сборки: отсюда докладываются зависимости, которых не хватает серверу.
        let instance = match meta.launcher_instance.as_deref() {
            Some(instance_id) => match Self::launcher_root().and_then(|root| launcher::instance_dir(&root, instance_id)) {
                Ok(dir) => {
                    let dir = dir.join("mods");
                    let scan = dir.clone();
                    let mods = tokio::task::spawn_blocking(move || trialrun::scan_mods(&scan)).await.unwrap_or_default();
                    Some((dir, mods))
                }
                Err(e) => {
                    tracing::warn!("Сервер {id}: сборка {instance_id} недоступна ({e}), зависимости из неё не доложить");
                    None
                }
            },
            None => None,
        };

        let mut report = TrialReport::default();
        for attempt in 1..=TRIAL_ATTEMPTS {
            if self.lock().trial_cancel.contains(id) {
                report.cancelled = true;
                return Ok(report);
            }
            report.attempts = attempt;
            let what = if attempt == 1 { "Пробный запуск".to_string() } else { format!("Пробный запуск, попытка {attempt}") };
            self.emit_trial(id, attempt, what);
            let since = std::time::SystemTime::now();
            self.start(id).await?;

            let outcome = self.watch_trial(id).await;
            if outcome == TrialOutcome::Cancelled {
                report.cancelled = true;
                return Ok(report);
            }
            let started = outcome == TrialOutcome::Ready;
            let scan = mods_dir.clone();
            let server_mods = tokio::task::spawn_blocking(move || trialrun::scan_mods(&scan)).await.unwrap_or_default();
            let texts = self.trial_texts(id, &game_dir, since).await;
            let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
            let diagnosis = trialrun::diagnose(&refs, &server_mods, started);

            if started && diagnosis.suspects.is_empty() {
                report.ok = true;
                self.emit_trial(id, attempt, "Сервер запустился");
                return Ok(report);
            }
            if started {
                // Запустился, но мод полез в клиентский код: останавливаем и убираем его.
                if self.stop_server(id, STOP_TIMEOUT).await.is_err() {
                    let _ = self.kill_server(id);
                    self.wait_stopped(id).await;
                }
            }

            let changes = self
                .trial_fix(id, &game_dir, &mods_dir, &server_mods, instance.as_ref(), &diagnosis, &mut report)
                .await?;
            if changes.is_empty() {
                let problem = diagnosis.problem.clone().unwrap_or_else(|| {
                    if outcome == TrialOutcome::Hung { "Сервер завис при запуске".into() } else { "Сервер не запустился".into() }
                });
                self.push_line(
                    id,
                    ConsoleStream::System,
                    format!("Пробный запуск: не удалось понять, какой мод мешает серверу. {problem}"),
                );
                self.emit_trial(id, attempt, "Не удалось понять, какой мод мешает серверу");
                report.problem = Some(problem);
                return Ok(report);
            }
            for change in &changes {
                self.push_line(id, ConsoleStream::System, change.clone());
            }
            self.emit_trial(id, attempt, changes.join("\n"));
        }
        // Последние правки уже внесены, но ещё не проверены запуском.
        let problem = format!("За {TRIAL_ATTEMPTS} попыток сервер не запустился без замечаний. Последние правки модов внесены — попробуйте ещё раз");
        self.push_line(id, ConsoleStream::System, format!("Пробный запуск: {problem}."));
        report.problem = Some(problem);
        Ok(report)
    }

    /// Ждёт исхода запуска: «Done» и ещё `TRIAL_SETTLE` без падения, выход
    /// процесса, зависание (молчит `TRIAL_SILENCE`) или остановка пользователем.
    async fn watch_trial(&self, id: &str) -> TrialOutcome {
        let mut ready_at: Option<Instant> = None;
        let mut seq = self.console_seq(id);
        let mut quiet_since = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if self.lock().trial_cancel.contains(id) {
                self.wait_stopped(id).await;
                return TrialOutcome::Cancelled;
            }
            match self.status(id) {
                ServerStatus::Running => {
                    if ready_at.get_or_insert_with(Instant::now).elapsed() >= TRIAL_SETTLE {
                        return TrialOutcome::Ready;
                    }
                }
                ServerStatus::Stopped | ServerStatus::Crashed { .. } => return TrialOutcome::Exited,
                ServerStatus::Starting | ServerStatus::Stopping | ServerStatus::Installing => {
                    let now = self.console_seq(id);
                    if now != seq {
                        seq = now;
                        quiet_since = Instant::now();
                    } else if quiet_since.elapsed() >= TRIAL_SILENCE {
                        self.push_line(
                            id,
                            ConsoleStream::System,
                            format!("Сервер ничего не пишет {} мин — похоже, завис. Завершаю.", TRIAL_SILENCE.as_secs() / 60),
                        );
                        let _ = self.kill_server(id);
                        self.wait_stopped(id).await;
                        return TrialOutcome::Hung;
                    }
                }
            }
        }
    }

    /// Вывод этого запуска: консоль, `logs/latest.log` и свежий отчёт о падении.
    async fn trial_texts(&self, id: &str, game_dir: &std::path::Path, since: std::time::SystemTime) -> Vec<String> {
        let console = self
            .console(id)
            .into_iter()
            .filter(|l| matches!(l.stream, ConsoleStream::Stdout | ConsoleStream::Stderr))
            .map(|l| l.text)
            .collect::<Vec<_>>()
            .join("\n");
        let dir = game_dir.to_path_buf();
        let files = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            out.extend(trialrun::read_since(&dir.join("logs").join("latest.log"), since));
            out.extend(trialrun::crash_report_since(&dir.join("crash-reports"), since));
            out
        })
        .await
        .unwrap_or_default();
        std::iter::once(console).chain(files).collect()
    }

    /// Что делать после неудачной попытки: доложить зависимости из сборки и
    /// убрать виноватых. Точные находки — все сразу; догадка по стеку — только
    /// одна и только если точных нет. Возвращает строки для консоли (пусто —
    /// исправлять нечего).
    #[allow(clippy::too_many_arguments)]
    async fn trial_fix(
        &self,
        id: &str,
        game_dir: &std::path::Path,
        mods_dir: &std::path::Path,
        server_mods: &[trialrun::ModFile],
        instance: Option<&(PathBuf, Vec<trialrun::ModFile>)>,
        diagnosis: &trialrun::Diagnosis,
        report: &mut TrialReport,
    ) -> Result<Vec<String>> {
        let title_of = |file: &str| {
            server_mods.iter().find(|m| m.file == file).map_or_else(|| file.to_string(), |m| m.title.clone())
        };
        let present = trialrun::all_ids(server_mods);
        let mut changes = Vec::new();
        let mut remove: Vec<trialrun::Suspect> = diagnosis.suspects.iter().filter(|s| s.sure).cloned().collect();

        // Одна зависимость бывает нужна нескольким модам: докладывается один раз.
        let mut added_now: Vec<&str> = Vec::new();
        for missing in &diagnosis.missing {
            let source = instance.and_then(|(dir, mods)| {
                mods.iter()
                    .find(|m| m.mod_ids.iter().any(|x| x.eq_ignore_ascii_case(&missing.dependency)))
                    .map(|m| (dir, m))
            });
            if source.is_some_and(|(_, m)| added_now.contains(&m.file.as_str()))
                || present.contains(&missing.dependency.to_ascii_lowercase())
            {
                continue;
            }
            // Уже добавляли раньше, а его снова нет (убран как виноватый) — второй раз не кладём.
            let source = source.filter(|(_, m)| !report.removed.iter().chain(&report.added).any(|r| r.file == m.file));
            match source {
                Some((dir, m)) => {
                    added_now.push(&m.file);
                    tokio::fs::copy(dir.join(&m.file), mods_dir.join(&m.file)).await?;
                    let reason = TrialReason::NeededBy { title: title_of(&missing.required_by) };
                    changes.push(format!("Добавлен мод «{}» из сборки: {}", m.title, reason.describe()));
                    report.added.push(TrialMod { file: m.file.clone(), title: m.title.clone(), reason, sure: true });
                }
                None => remove.push(trialrun::Suspect {
                    file: missing.required_by.clone(),
                    reason: TrialReason::MissingDependency { dependency: missing.dependency.clone() },
                    sure: true,
                }),
            }
        }
        if remove.is_empty() && changes.is_empty() {
            remove.extend(diagnosis.suspects.iter().find(|s| !s.sure).cloned());
        }

        let mut removed_files = Vec::new();
        for suspect in remove {
            if removed_files.contains(&suspect.file) || !mods_dir.join(&suspect.file).is_file() {
                continue;
            }
            trialrun::disable(game_dir, mods_dir, &suspect.file).await?;
            let title = title_of(&suspect.file);
            let guess = if suspect.sure { "" } else { " Это догадка: если мод нужен, верните его и проверьте." };
            changes.push(format!(
                "Убран мод «{title}» (в папку {}): {}.{guess}",
                trialrun::DISABLED_DIR,
                suspect.reason.describe()
            ));
            removed_files.push(suspect.file.clone());
            report.removed.push(TrialMod { file: suspect.file, title, reason: suspect.reason, sure: suspect.sure });
        }

        // Убран мод, который ставил сам Hearth: защита ников или скины больше не работают.
        if !removed_files.is_empty() {
            let (auth, skin) = self.forget_plugins(&self.store(), id, &removed_files).await?;
            if auth {
                changes.push("Защита ников выключена: её мод мешал серверу запуститься".into());
            }
            if skin {
                changes.push("Скины Ely.by выключены: их мод мешал серверу запуститься".into());
            }
        }
        Ok(changes)
    }

    // ---- игроки и статистика ----

    /// Команда через служебный канал (RCON). Соединение открывается при первой
    /// команде и переоткрывается, если оборвалось.
    async fn rcon_command(running: &RunningServer, command: &str) -> Result<String> {
        let mut guard = running.rcon.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(Rcon::connect(running.rcon_port, &running.rcon_password).await?);
            }
            match guard.as_mut().expect("connected").command(command).await {
                Ok(reply) => return Ok(reply),
                Err(e) if attempt == 0 => {
                    tracing::debug!("RCON оборвался ({e}), переподключаюсь");
                    *guard = None;
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("цикл возвращает результат на второй попытке")
    }

    /// Долгая команда (`save-all flush`): без повтора, со своим временем ожидания.
    async fn rcon_long(running: &RunningServer, command: &str, timeout: Duration) -> Result<String> {
        let mut guard = running.rcon.lock().await;
        if guard.is_none() {
            *guard = Some(Rcon::connect(running.rcon_port, &running.rcon_password).await?);
        }
        let result = guard.as_mut().expect("connected").command_timeout(command, timeout).await;
        if result.is_err() {
            *guard = None;
        }
        result
    }

    /// Когда сделать первый автобэкап этого запуска: по расписанию от прошлой
    /// автоматической копии, но не раньше чем через 10 минут после запуска.
    fn first_auto_backup(&self, id: &str) -> Instant {
        let store = self.store();
        let every = store
            .load(id)
            .map(|m| Duration::from_secs(u64::from(m.auto_backup.every_minutes) * 60))
            .unwrap_or(FIRST_AUTO_BACKUP);
        let wait = match backups::last_auto(&store.backups_dir(id)) {
            Some(at) => every.saturating_sub((chrono::Utc::now() - at).to_std().unwrap_or_default()),
            None => Duration::ZERO,
        };
        Instant::now() + wait.max(FIRST_AUTO_BACKUP)
    }

    /// Автобэкап в фоне: ход и итог видны в консоли сервера.
    fn spawn_auto_backup(self: &Arc<Self>, id: &str) {
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            match this.backup(&id, BackupKind::Auto).await {
                Ok(Some(info)) => this.push_line(
                    &id,
                    ConsoleStream::System,
                    format!("Автобэкап мира готов ({} МБ)", info.size_bytes.div_ceil(1024 * 1024)),
                ),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("Автобэкап сервера {id} не удался: {e}");
                    if let Some(running) = this.running(&id) {
                        running.backup_failed.store(true, Ordering::SeqCst);
                    }
                    this.push_line(&id, ConsoleStream::System, format!("Автобэкап не удался: {e}"));
                }
            }
        });
    }

    /// Раз в несколько секунд: память и процессор процесса, игроки онлайн, TPS.
    fn spawn_stats(self: &Arc<Self>, id: &str, running: Arc<RunningServer>) {
        let this = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let mut exited = running.exited.clone();
            let mut sys = sysinfo::System::new().ok();
            let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f32;
            let mut tps_supported = true;
            // GC-лог этого запуска: старые замеры графика больше не нужны.
            let gc_log = this.store().game_dir(&id).join(players::GC_LOG);
            let mut gc_offset = 0u64;
            this.lock().history.remove(&id);
            // Автовыключение: с какого момента на сервере никого нет.
            let mut empty_since: Option<Instant> = None;
            // Автобэкап: когда пора и играл ли кто-нибудь с прошлой копии.
            let mut next_backup = this.first_auto_backup(&id);
            let mut backup_every = running.backup_every_minutes.load(Ordering::SeqCst);
            let mut played = false;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(STATS_EVERY) => {}
                    _ = running.stats_wake.notified() => {
                        // Дать серверу дописать списки (например, ops.json) перед опросом.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    _ = exited.changed() => break,
                }
                if *exited.borrow() {
                    break;
                }
                let mut stats = this.lock().stats.get(&id).cloned().unwrap_or_default();
                let (heap_used, heap_peak) = read_gc_log(&gc_log, &mut gc_offset);
                if heap_used.is_some() {
                    stats.heap_used_mb = heap_used;
                }
                stats.heap_peak_mb = heap_peak;
                if let (Some(sys), Some(pid)) = (sys.as_mut(), running.pid) {
                    let pid = sysinfo::Pid::from_u32(pid);
                    sys.refresh_processes_specifics(
                        sysinfo::ProcessesToUpdate::Some(&[pid]),
                        true,
                        sysinfo::ProcessRefreshKind::nothing().with_memory().with_cpu(),
                    );
                    if let Some(p) = sys.process(pid) {
                        stats.memory_mb = Some((p.memory() / 1024 / 1024) as u32);
                        stats.cpu_percent = Some((p.cpu_usage() / cpus).clamp(0.0, 100.0));
                    }
                }
                // Игроки и TPS доступны только когда сервер уже полностью запустился.
                let mut online_known = false;
                if this.status(&id) == ServerStatus::Running {
                    let prefix = players::command_prefix(running.is_paper);
                    if let Ok(reply) = Self::rcon_command(&running, &format!("{prefix}list")).await {
                        if let Some((online, max)) = players::parse_list(&reply) {
                            stats.online = online;
                            stats.max_players = Some(max);
                            online_known = true;
                        }
                    }
                    if tps_supported {
                        let (cmd, parse): (&str, fn(&str) -> Option<f32>) = if running.is_paper {
                            ("tps", players::parse_paper_tps)
                        } else {
                            ("tick query", players::parse_tick_query)
                        };
                        match Self::rcon_command(&running, cmd).await.map(|r| parse(&r)) {
                            Ok(Some(tps)) => stats.tps = Some((tps * 10.0).round() / 10.0),
                            // Старая версия игры без такой команды: больше не спрашиваем.
                            Ok(None) => tps_supported = false,
                            Err(_) => {}
                        }
                    }
                }
                if this.running(&id).is_none() {
                    break;
                }
                if online_known && !running.stop_requested.load(Ordering::SeqCst) {
                    if stats.online.is_empty() {
                        let since = *empty_since.get_or_insert_with(Instant::now);
                        let minutes = running.auto_stop_minutes.load(Ordering::SeqCst);
                        let minute = Duration::from_millis(this.minute_ms.load(Ordering::Relaxed));
                        let expired = minutes > 0 && since.elapsed() >= minute * minutes;
                        // Мир ещё предгенерируется (обычно как раз на пустом сервере): отсчёт заново.
                        if expired && Self::rcon_command(&running, "chunky progress").await.is_ok_and(|r| presets::parse_progress(&r).running) {
                            empty_since = None;
                        } else if expired {
                            empty_since = None;
                            this.push_line(
                                &id,
                                ConsoleStream::System,
                                format!(
                                    "На сервере никого нет {}: выключаю, чтобы не тратить ресурсы компьютера. Это можно поменять в настройках сервера.",
                                    minutes_text(minutes)
                                ),
                            );
                            let this = this.clone();
                            let id = id.clone();
                            tokio::spawn(async move {
                                if let Err(e) = this.stop(&id, STOP_TIMEOUT).await {
                                    tracing::warn!("Автовыключение сервера {id}: {e}");
                                }
                            });
                        }
                    } else {
                        empty_since = None;
                        played = true;
                    }
                    // Расписание поменяли на ходу: сдвигаем срок, а не ждём старого.
                    let every = running.backup_every_minutes.load(Ordering::SeqCst);
                    if every != backup_every {
                        let old = Duration::from_secs(u64::from(backup_every) * 60);
                        let new = Duration::from_secs(u64::from(every) * 60);
                        next_backup = (next_backup + new).checked_sub(old).unwrap_or_else(Instant::now).max(Instant::now());
                        backup_every = every;
                    }
                    if running.backup_failed.swap(false, Ordering::SeqCst) {
                        played = true;
                        next_backup = Instant::now() + RETRY_AUTO_BACKUP;
                    }
                    if played && Instant::now() >= next_backup && !this.backup_in_progress(&id) {
                        let auto = this.store().load(&id).map(|m| m.auto_backup).unwrap_or_default();
                        if auto.enabled {
                            played = false;
                            next_backup = Instant::now() + Duration::from_secs(u64::from(auto.every_minutes) * 60);
                            this.spawn_auto_backup(&id);
                        } else {
                            // Автобэкап выключен: проверим настройку ещё раз через минуту.
                            next_backup = Instant::now() + Duration::from_secs(60);
                        }
                    }
                }
                {
                    let mut inner = this.lock();
                    let history = inner.history.entry(id.clone()).or_default();
                    history.push_back(StatsSample::from_stats(&stats));
                    while history.len() > HISTORY_LEN {
                        history.pop_front();
                    }
                    inner.stats.insert(id.clone(), stats.clone());
                }
                this.sink.emit(Event::Stats(StatsEvent {
                    server_id: id.clone(),
                    stats,
                }));
            }
        });
    }

    /// Замеры для графиков (последний час).
    pub fn stats_history(&self, id: &str) -> Vec<StatsSample> {
        self.lock().history.get(id).map(|h| h.iter().cloned().collect()).unwrap_or_default()
    }

    /// Служебная команда запущенному серверу; ответ не попадает в консоль.
    pub async fn rcon(&self, id: &str, command: &str) -> Result<String> {
        let running = self.running(id).ok_or(Error::NotRunning)?;
        Self::rcon_command(&running, command).await
    }

    /// Игроки сервера: кто онлайн, операторы, белый список, баны.
    pub fn players(&self, id: &str) -> Result<Vec<PlayerInfo>> {
        servers::validate_id(id)?;
        let online = self.lock().stats.get(id).map(|s| s.online.clone()).unwrap_or_default();
        Ok(players::read_players(&self.store().game_dir(id), &online))
    }

    /// Кик, бан, оператор, белый список. Нужен запущенный сервер: изменения
    /// делает сам Minecraft, он же сохраняет списки в файлы.
    pub async fn player_action(&self, id: &str, action: PlayerAction, name: &str, reason: Option<&str>) -> Result<String> {
        let running = self.running(id).ok_or_else(|| Error::invalid("Запустите сервер, чтобы управлять игроками"))?;
        let command = players::action_command(action, name, reason, players::command_prefix(running.is_paper))?;
        if self.status(id) != ServerStatus::Running {
            return Err(Error::invalid("Подождите, пока сервер запустится"));
        }
        let reply = Self::rcon_command(&running, &command).await?;
        tracing::info!("Игроки сервера {id}: {command} → {reply}");
        running.stats_wake.notify_one();
        Ok(reply)
    }

    /// Остановку попросил пользователь: идущий пробный запуск больше не пробует.
    fn cancel_trial(&self, id: &str) {
        let mut inner = self.lock();
        if inner.trials.contains(id) {
            inner.trial_cancel.insert(id.to_string());
        }
    }

    /// Отправляет `stop` и ждёт, пока сервер сохранит мир и завершится.
    pub async fn stop(&self, id: &str, timeout: Duration) -> Result<()> {
        self.cancel_trial(id);
        self.stop_server(id, timeout).await
    }

    async fn stop_server(&self, id: &str, timeout: Duration) -> Result<()> {
        let running = self.running(id).ok_or(Error::NotRunning)?;
        self.send_stop(id, &running).await;
        wait_exit(&running, timeout).await
    }

    /// Отправляет `stop` один раз за запуск. Если мир как раз копируется, сначала
    /// ждёт конца: последнее сохранение испортило бы копию.
    async fn send_stop(&self, id: &str, running: &RunningServer) {
        let first = !running.stop_requested.swap(true, Ordering::SeqCst);
        if first {
            self.set_status(id, ServerStatus::Stopping);
            self.push_line(id, ConsoleStream::Input, "stop".into());
        }
        if self.backup_in_progress(id) {
            if first {
                self.push_line(id, ConsoleStream::System, "Дожидаюсь конца копирования мира, потом выключаю".into());
            }
            tokio::select! {
                _ = self.wait_backup(id) => {}
                _ = wait_exit(running, BACKUP_WAIT) => {}
            }
        }
        if first {
            if let Err(e) = write_line(running, "stop").await {
                tracing::warn!("Не удалось отправить stop серверу {id}: {e}");
            }
        }
    }

    /// Принудительное завершение. Интерфейс вызывает его только после
    /// предупреждения о том, что несохранённый прогресс может пропасть.
    pub fn kill(&self, id: &str) -> Result<()> {
        self.cancel_trial(id);
        self.kill_server(id)
    }

    fn kill_server(&self, id: &str) -> Result<()> {
        let running = self.running(id).ok_or(Error::NotRunning)?;
        running.stop_requested.store(true, Ordering::SeqCst);
        self.push_line(id, ConsoleStream::System, "Принудительное завершение сервера".into());
        running.terminate();
        Ok(())
    }

    pub async fn restart(self: &Arc<Self>, id: &str) -> Result<()> {
        if self.running(id).is_some() {
            self.stop(id, STOP_TIMEOUT).await?;
            self.wait_backup(id).await;
        }
        self.start(id).await
    }

    pub async fn send_command(&self, id: &str, command: &str) -> Result<()> {
        let command = command.lines().next().unwrap_or("").trim();
        // В консоли сервера слэш не нужен, а старые версии на него ругаются.
        let command = command.strip_prefix('/').unwrap_or(command).trim();
        if command.is_empty() {
            return Err(Error::invalid("Введите команду"));
        }
        let running = self.running(id).ok_or(Error::NotRunning)?;
        if command.eq_ignore_ascii_case("stop") {
            // Как кнопка «Остановить»: и пробный запуск больше не пробует, и копия мира не портится.
            self.cancel_trial(id);
            self.send_stop(id, &running).await;
            return Ok(());
        }
        self.push_line(id, ConsoleStream::Input, command.to_string());
        write_line(&running, command)
            .await
            .map_err(|e| Error::other(format!("Не удалось отправить команду: {e}")))
    }

    /// Останавливает все серверы при выходе из приложения. Сервер, который не
    /// успел сохраниться за `timeout`, завершается принудительно.
    pub async fn stop_all(&self, timeout: Duration) {
        let ids: Vec<String> = {
            let mut inner = self.lock();
            // Пробный запуск между попытками снова поднял бы сервер.
            let trials: Vec<String> = inner.trials.iter().cloned().collect();
            inner.trial_cancel.extend(trials);
            inner.running.keys().cloned().collect()
        };
        let tasks = ids.iter().map(|id| async move {
            if let Err(e) = self.stop(id, timeout).await {
                tracing::warn!("Сервер {id} не остановился ({e}), завершаю принудительно");
                if let Some(running) = self.running(id) {
                    let _ = self.kill(id);
                    let _ = wait_exit(&running, Duration::from_secs(10)).await;
                }
            }
        });
        futures_util::future::join_all(tasks).await;
    }
}

/// Убирает jar плагина авторизации. Его данные (пароли игроков) остаются:
/// при повторном включении защиты они пригодятся.
async fn remove_auth_plugin(meta: &mut ServerMeta, game_dir: &std::path::Path) {
    if let (Some(file), Some(folder)) = (meta.auth_plugin.take(), pirate::auth_folder(game_dir, meta.loader)) {
        let _ = tokio::fs::remove_file(folder.join(file)).await;
    }
    meta.nick_protection = false;
}

/// Убирает jar плагина скинов. Его данные (выбранные скины) остаются.
async fn remove_skin_plugin(meta: &mut ServerMeta, game_dir: &std::path::Path) {
    if let (Some(file), Some(folder)) = (meta.skin_plugin.take(), skins::folder(game_dir, meta.loader)) {
        let _ = tokio::fs::remove_file(folder.join(file)).await;
    }
    meta.ely_skins = false;
}

async fn write_line(running: &RunningServer, line: &str) -> std::io::Result<()> {
    let mut stdin = running.stdin.lock().await;
    stdin.write_all(format!("{line}\n").as_bytes()).await?;
    stdin.flush().await
}

async fn wait_exit(running: &RunningServer, timeout: Duration) -> Result<()> {
    let mut rx = running.exited.clone();
    let waited = tokio::time::timeout(timeout, async move {
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;
    waited.map_err(|_| Error::StopTimeout)
}

fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)).is_ok()
}

fn emit_install(sink: &Arc<dyn EventSink>, id: &str, progress: InstallProgress) {
    sink.emit(Event::Install(InstallEvent {
        server_id: id.to_string(),
        progress,
    }));
}

/// Колбэк прогресса скачивания, который превращает байты в события установки.
fn progress_reporter(
    sink: &Arc<dyn EventSink>,
    id: &str,
    stage: InstallStage,
    message: String,
) -> impl FnMut(u64, Option<u64>) + Send + use<> {
    let sink = sink.clone();
    let id = id.to_string();
    move |downloaded, total| {
        emit_install(
            &sink,
            &id,
            InstallProgress {
                stage,
                message: message.clone(),
                downloaded: Some(downloaded),
                total,
            },
        );
    }
}

/// Ответ сервера на неизвестную команду (Vanilla/Fabric и Paper пишут по-разному).
fn is_unknown_command(reply: &str) -> bool {
    let lower = reply.to_lowercase();
    lower.contains("unknown or incomplete command") || lower.contains("unknown command")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_builds() {
        assert!(is_newer_build("261", "260"));
        assert!(is_newer_build("47.4.28", "47.4.0"));
        assert!(is_newer_build("0.20.10", "0.20.9"));
        assert!(!is_newer_build("47.4.0", "47.4.28"), "назад не обновляем");
        assert!(!is_newer_build("26.1.2.130", "26.1.2.130"));
    }
}
