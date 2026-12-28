//! Обвязка Tauri: состояние приложения, окно, трей, логи.

mod commands;
mod notify;
mod tray;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};

use crate::config::AppConfig;
use crate::events::{Event, EventSink};
use crate::manager::ServerManager;
use crate::net::Http;
use crate::paths::Paths;

/// Имя события, в которое ядро шлёт всё: строки консоли, статусы, прогресс установки.
pub const EVENT_NAME: &str = "hearth://event";

/// Сколько ждём сохранения миров при выходе, прежде чем завершить серверы принудительно.
const QUIT_STOP_TIMEOUT: Duration = Duration::from_secs(60);

pub struct AppState {
    pub manager: Arc<ServerManager>,
    pub config: Mutex<AppConfig>,
    pub paths: Paths,
    /// Выход начат: серверы останавливаются.
    quitting: AtomicBool,
    /// Всё сохранено, можно закрываться.
    ready_to_exit: AtomicBool,
}

struct TauriSink(AppHandle);

impl EventSink for TauriSink {
    fn emit(&self, event: Event) {
        notify::on_event(&self.0, &event);
        if let Err(e) = self.0.emit(EVENT_NAME, event) {
            tracing::debug!("Не удалось отправить событие в окно: {e}");
        }
    }
}

pub fn run() {
    let paths = Paths::from_system().expect("не удалось определить папки приложения");
    // Hearth.exe --watchdog <job>: процесс-сторож, окна и Tauri не нужны.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(crate::watchdog::ARG) {
        let _log_guard = init_logging(&paths.logs_dir(), "watchdog");
        crate::watchdog::serve(args.get(2).map(String::as_str).unwrap_or_default());
        return;
    }
    let _log_guard = init_logging(&paths.logs_dir(), "hearth");
    tracing::info!("Hearth {} запускается", env!("CARGO_PKG_VERSION"));

    let app = tauri::Builder::default()
        // Второй экземпляр не запускаем: два Hearth начали бы делить одни серверы.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .setup(move |app| {
            let config = AppConfig::load(&paths.config_file());
            let http = Http::new(paths.cache_dir())?;
            let sink = Arc::new(TauriSink(app.handle().clone()));
            let manager = ServerManager::new(&paths, http, config.servers_dir(&paths), sink);
            if let Some(job) = manager.job_name() {
                match crate::watchdog::Watchdog::self_command(&job).and_then(crate::watchdog::Watchdog::spawn) {
                    Ok(watchdog) => manager.attach_watchdog(watchdog),
                    Err(e) => tracing::warn!("Не удалось запустить процесс-сторож: {e}"),
                }
            }
            sync_autostart(app.handle(), config.autostart);
            app.manage(AppState {
                manager: manager.clone(),
                config: Mutex::new(config),
                paths: paths.clone(),
                quitting: AtomicBool::new(false),
                ready_to_exit: AtomicBool::new(false),
            });
            tray::create(app.handle())?;
            // Окно скрыто до этого места (tauri.conf.json): при автозапуске с
            // Windows Hearth остаётся в трее, иначе показываем окно.
            if !std::env::args().any(|a| a == AUTOSTART_ARG) {
                show_main_window(app.handle());
            }
            start_marked_servers(manager);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<AppState>();
                let to_tray = state
                    .config
                    .lock()
                    .map(|c| c.close_to_tray)
                    .unwrap_or(true);
                // Пока при выходе сохраняются миры, окно только прячем: закрытие последнего окна завершило бы Hearth.
                let quitting = state.quitting.load(Ordering::SeqCst);
                if (to_tray || quitting) && !state.ready_to_exit.load(Ordering::SeqCst) {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(commands::handler())
        .build(tauri::generate_context!())
        .expect("не удалось запустить Hearth");

    app.run(|app, event| {
        if let RunEvent::ExitRequested { api, .. } = &event {
            let state = app.state::<AppState>();
            let busy = state.quitting.load(Ordering::SeqCst) || state.manager.has_running() || state.manager.has_critical();
            if busy && !state.ready_to_exit.load(Ordering::SeqCst) {
                // Выход с работающими серверами или посреди копирования мира: сначала корректно всё заканчиваем.
                api.prevent_exit();
                request_quit(app);
            }
        }
    });
}

/// Аргумент, с которым Windows запускает Hearth при входе в систему.
const AUTOSTART_ARG: &str = "--autostart";

/// Включает или убирает запись автозапуска Windows, чтобы она совпадала с настройкой.
pub(crate) fn sync_autostart(app: &AppHandle, enabled: bool) {
    use tauri_plugin_autostart::ManagerExt;
    let launcher = app.autolaunch();
    let current = launcher.is_enabled().unwrap_or(false);
    let result = match (enabled, current) {
        (true, false) => launcher.enable(),
        (false, true) => launcher.disable(),
        _ => Ok(()),
    };
    if let Err(e) = result {
        tracing::warn!("Автозапуск Hearth: не удалось {}: {e}", if enabled { "включить" } else { "выключить" });
    }
}

/// Серверы с отметкой «Запускать вместе с Hearth» запускаются по очереди.
fn start_marked_servers(manager: Arc<ServerManager>) {
    tauri::async_runtime::spawn(async move {
        for meta in manager.store().list().into_iter().filter(|m| m.start_with_app) {
            tracing::info!("Запускаю сервер {} вместе с Hearth", meta.id);
            if let Err(e) = manager.start(&meta.id).await {
                tracing::warn!("Сервер {} не запустился вместе с Hearth: {e}", meta.id);
            }
        }
    });
}

pub(crate) fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Выход из приложения: `stop` всем серверам, ожидание сохранения, затем выход.
pub(crate) fn request_quit(app: &AppHandle) {
    let state = app.state::<AppState>();
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    let manager = state.manager.clone();
    manager.begin_shutdown();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if manager.has_running() {
            tracing::info!("Выход: останавливаю серверы");
            manager.stop_all(QUIT_STOP_TIMEOUT).await;
        }
        if manager.has_critical() {
            tracing::info!("Выход: жду конца операций с мирами");
            manager.wait_critical(Duration::from_secs(15 * 60)).await;
        }
        manager.close_ports().await;
        manager.playit().shutdown().await;
        app.state::<AppState>().ready_to_exit.store(true, Ordering::SeqCst);
        app.exit(0);
    });
}

fn init_logging(dir: &Path, prefix: &str) -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    use tracing_subscriber::EnvFilter;

    std::fs::create_dir_all(dir).ok()?;
    let appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(prefix)
        .filename_suffix("log")
        .max_log_files(7)
        .build(dir)
        .ok()?;
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(writer.and(std::io::stderr))
        .init();
    Some(guard)
}
