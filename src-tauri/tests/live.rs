//! Живые тесты: настоящие API, скачивание Java и ядра, запуск и остановка сервера.
//!
//! По умолчанию пропускаются (нужен интернет и несколько минут). Запуск:
//! `cargo test --test live -- --ignored --test-threads=1 --nocapture`

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hearth_lib::backups::BackupKind;
use hearth_lib::events::{Event, EventSink};
use hearth_lib::manager::{ServerManager, STOP_TIMEOUT};
use hearth_lib::net::Http;
use hearth_lib::paths::Paths;
use hearth_lib::process::ServerStatus;
use hearth_lib::providers::{self, Loader};
use hearth_lib::pirate;
use hearth_lib::servers::{CreateServerRequest, Difficulty, GameMode};
use hearth_lib::tunnel::secret::MemoryStore;

#[derive(Default)]
struct PrintSink {
    events: Mutex<Vec<Event>>,
}

impl EventSink for PrintSink {
    fn emit(&self, event: Event) {
        if let Event::Console(c) = &event {
            println!("[{}] {}", c.server_id, c.line.text);
        }
        self.events.lock().unwrap().push(event);
    }
}

/// Менеджер с ключом playit в памяти: тесты не должны трогать настоящий аккаунт
/// playit пользователя (из диспетчера учётных данных).
fn test_manager(paths: &Paths, http: &Http, servers: &std::path::Path, sink: Arc<PrintSink>) -> Arc<ServerManager> {
    ServerManager::with_secrets(paths, http.clone(), servers.to_path_buf(), sink, Box::new(MemoryStore::default()))
}

async fn wait_running(manager: &ServerManager, id: &str) {
    let started = Instant::now();
    while manager.status(id) != ServerStatus::Running {
        assert!(manager.status(id).is_active(), "сервер не запустился: {:?}", manager.status(id));
        assert!(started.elapsed() < Duration::from_secs(600), "сервер запускается слишком долго");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Пиратский режим на настоящем сервере: бэкап, плагин авторизации с Modrinth,
/// перенос вещей игрока, запуск с плагином и выключение режима обратно.
async fn run_pirate(loader: Loader, plugin_marker: &str) {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let sink = Arc::new(PrintSink::default());
    let manager = test_manager(&paths, &http, servers.path(), sink.clone());
    let version = providers::list_versions(&http, loader, false).await.unwrap()[0].id.clone();
    println!("== пиратский режим {loader:?} {version}");
    let id = manager
        .create(CreateServerRequest {
            name: format!("Пираты {loader:?}"),
            loader,
            game_version: version,
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 2,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;

    // Первый запуск в обычном режиме: создаётся мир.
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    // Будто на сервере уже играл лицензионный Notch.
    let game = manager.store().game_dir(&id);
    let online = "069a79f4-44e9-4726-a5be-fca90e38aaf5";
    std::fs::write(game.join("usercache.json"), format!(r#"[{{"name":"Notch","uuid":"{online}","expiresOn":"2099-01-01 00:00:00 +0000"}}]"#)).unwrap();
    std::fs::create_dir_all(game.join("world/playerdata")).unwrap();
    std::fs::write(game.join(format!("world/playerdata/{online}.dat")), b"inventory").unwrap();

    let on = manager.set_pirate_mode(&id, true, true).await.unwrap();
    println!("== включено: {:?} бэкап {:?} перенесено {}", on.auth, on.backup, on.migrated);
    assert!(on.auth.is_some(), "плагин авторизации поставлен");
    assert!(on.backup.as_deref().is_some_and(|b| std::path::Path::new(b).is_file()), "бэкап сделан");
    assert_eq!(on.migrated, 1);
    let offline = pirate::offline_uuid("Notch");
    assert!(game.join(format!("world/playerdata/{offline}.dat")).is_file(), "вещи Notch перенесены");
    let props = std::fs::read_to_string(game.join("server.properties")).unwrap();
    assert!(props.contains("online-mode=false") && props.contains("enforce-secure-profile=false"));

    // Сервер запускается с плагином авторизации.
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let console = manager.console(&id);
    assert!(
        console.iter().any(|l| l.text.to_lowercase().contains(plugin_marker)),
        "в логе видно, что {plugin_marker} загрузился"
    );
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    if loader == Loader::Paper {
        // Со второго запуска AuthMe говорит по-русски.
        manager.start(&id).await.unwrap();
        wait_running(&manager, &id).await;
        manager.stop(&id, STOP_TIMEOUT).await.unwrap();
        assert!(manager.get(&id).unwrap().meta.auth_lang_set);
        let cfg = std::fs::read_to_string(game.join("plugins/AuthMe/config.yml")).unwrap();
        assert!(cfg.contains("messagesLanguage: ru"));
    }

    // Обратно: плагин убран, online-mode включён, вещи Notch вернулись на лицензионный UUID.
    let off = manager.set_pirate_mode(&id, false, false).await.unwrap();
    assert!(off.meta.auth_plugin.is_none() && !off.meta.pirate_mode);
    assert_eq!(off.migrated, 1, "вещи вернулись на лицензионный UUID (Mojang API)");
    assert!(game.join(format!("world/playerdata/{online}.dat")).is_file());
    let props = std::fs::read_to_string(game.join("server.properties")).unwrap();
    assert!(props.contains("online-mode=true"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_pirate_paper() {
    run_pirate(Loader::Paper, "authme").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_pirate_fabric() {
    run_pirate(Loader::Fabric, "easyauth").await;
}

/// Пиратский сервер прямо из мастера: защита ников ставится вместе с сервером,
/// а её отдельный переключатель убирает и возвращает плагин.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_pirate_from_wizard() {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let version = providers::list_versions(&http, Loader::Paper, false).await.unwrap()[0].id.clone();
    let id = manager
        .create(CreateServerRequest {
            name: "Пираты из мастера".into(),
            loader: Loader::Paper,
            game_version: version,
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 2,
            seed: None,
            eula_accepted: true,
            pirate_mode: true,
            nick_protection: true,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(manager.console(&id).iter().any(|l| l.text.contains("AuthMe")), "AuthMe загрузился с первого запуска");
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    let plugins = manager.store().game_dir(&id).join("plugins");
    let jar = manager.get(&id).unwrap().meta.auth_plugin.expect("плагин записан в server.json");
    assert!(plugins.join(&jar).is_file());

    // Маленькой компании защита мешает: выключаем, jar убран, пароли (папка AuthMe) остались.
    let meta = manager.set_nick_protection(&id, false).await.unwrap();
    assert!(!meta.nick_protection && meta.auth_plugin.is_none() && meta.pirate_mode);
    assert!(!plugins.join(&jar).exists() && plugins.join("AuthMe").is_dir());
    // И обратно.
    let meta = manager.set_nick_protection(&id, true).await.unwrap();
    assert!(meta.nick_protection && plugins.join(meta.auth_plugin.unwrap()).is_file());
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn run_server(loader: Loader) {
    run_server_version(loader, None).await;
}

async fn run_server_version(loader: Loader, version: Option<&str>) {
    // Java и кэш API переживают запуски тестов, серверы каждый раз новые.
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let sink = Arc::new(PrintSink::default());
    let manager = test_manager(&paths, &http, servers.path(), sink.clone());

    let versions = providers::list_versions(&http, loader, false).await.unwrap();
    let version = version.map_or_else(|| versions.first().expect("есть хотя бы одна версия").id.clone(), str::to_string);
    println!("== {loader:?} {version}");

    let meta = manager
        .create(CreateServerRequest {
            name: format!("Тест {loader:?}"),
            loader,
            game_version: version,
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 2,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap();
    let id = meta.id.clone();

    manager.start(&id).await.unwrap();
    let started = Instant::now();
    loop {
        match manager.status(&id) {
            ServerStatus::Running => break,
            ServerStatus::Starting => {}
            other => panic!("сервер не запустился: {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(600), "сервер запускается слишком долго");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("== запущен за {:?}", started.elapsed());

    manager.send_command(&id, "/say Привет из Hearth").await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        manager.console(&id).iter().any(|l| l.text.contains("Привет из Hearth")),
        "команда с кириллицей дошла до сервера и вернулась в консоль"
    );

    manager.stop(&id, STOP_TIMEOUT).await.unwrap();
    assert_eq!(manager.status(&id), ServerStatus::Stopped);
    let console = manager.console(&id);
    assert!(
        console.iter().any(|l| l.text.contains("Saving") || l.text.contains("Stopping")),
        "сервер сохранял мир при остановке"
    );
    let level = manager.store().game_dir(&id).join("world").join("level.dat");
    assert!(level.is_file(), "мир сохранён на диск: {}", level.display());

    // Повторный запуск того же сервера: мир и файлы на месте, установка не нужна.
    manager.start(&id).await.unwrap();
    let restarted = Instant::now();
    while manager.status(&id) != ServerStatus::Running {
        assert!(manager.status(&id).is_active(), "повторный запуск упал");
        assert!(restarted.elapsed() < Duration::from_secs(300));
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Перезапуск посреди копирования мира: копия целая, сервер снова работает.
    let restart = async {
        while !manager.backup_in_progress(&id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        manager.restart(&id).await
    };
    let (backup, restarted) = tokio::join!(manager.backup(&id, BackupKind::Manual), restart);
    let backup = backup.unwrap().expect("мир есть");
    restarted.unwrap();
    assert!(zip_names(&manager.store().backups_dir(&id).join(&backup.file)).contains(&"world/level.dat".to_string()));
    wait_running(&manager, &id).await;

    manager.stop_all(STOP_TIMEOUT).await;
    assert!(!manager.has_running());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_vanilla() {
    run_server(Loader::Vanilla).await;
}

/// Minecraft 1.16.5 работает на Java 8: у неё нет части современных флагов.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_vanilla_java8() {
    run_server_version(Loader::Vanilla, Some("1.16.5")).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_paper() {
    run_server(Loader::Paper).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_fabric() {
    run_server(Loader::Fabric).await;
}

/// Статистика и управление игроками на настоящем сервере (через RCON).
async fn run_players(loader: Loader) {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let version = providers::list_versions(&http, loader, false).await.unwrap()[0].id.clone();
    let id = manager
        .create(CreateServerRequest {
            name: format!("Игроки {loader:?}"),
            loader,
            game_version: version.clone(),
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 7,
            seed: None,
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;

    // Статистика: память, процессор, слоты и TPS приходят в течение пары опросов.
    let started = Instant::now();
    let stats = loop {
        let s = manager.get(&id).unwrap().stats;
        if let Some(s) = s.filter(|s| s.max_players.is_some() && s.tps.is_some()) {
            break s;
        }
        if started.elapsed() > Duration::from_secs(30) {
            let props = std::fs::read_to_string(manager.store().game_dir(&id).join("server.properties")).unwrap();
            for line in props.lines().filter(|l| l.contains("permission") || l.contains("rcon") || l.contains("op-")) {
                println!("== prop {line}");
            }
            for cmd in ["list", "help", "minecraft:list", "minecraft:tick query", "tps"] {
                println!("== RCON {cmd:?} → {:?}", manager.rcon(&id, cmd).await);
            }
            panic!("статистика не пришла: {:?}", manager.get(&id).unwrap().stats);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    println!("== {loader:?} {version}: {stats:?}");
    assert_eq!(stats.max_players, Some(7));
    assert!(stats.online.is_empty());
    assert!(stats.memory_mb.unwrap_or(0) > 100, "память процесса посчитана");
    let tps = stats.tps.unwrap();
    assert!((1.0..=20.0).contains(&tps), "TPS разобран: {tps}");

    // Белый список, оператор, бан и разбан через RCON.
    use hearth_lib::players::PlayerAction::*;
    for action in [WhitelistAdd, Op, Ban] {
        let reply = manager.player_action(&id, action, "Notch", Some("тест")).await.unwrap();
        println!("== {action:?}: {reply}");
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let notch = manager.players(&id).unwrap().into_iter().find(|p| p.name == "Notch").expect("Notch в списке игроков");
    assert!(notch.whitelisted && notch.op && notch.banned, "{notch:?}");
    assert_eq!(notch.ban_reason.as_deref(), Some("тест"));
    manager.player_action(&id, Pardon, "Notch", None).await.unwrap();
    manager.player_action(&id, Deop, "Notch", None).await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let notch = manager.players(&id).unwrap().into_iter().find(|p| p.name == "Notch").unwrap();
    assert!(!notch.banned && !notch.op && notch.whitelisted, "{notch:?}");
    assert!(manager.player_action(&id, Kick, "bad name!", None).await.is_err(), "некорректный ник отклонён");

    manager.stop(&id, STOP_TIMEOUT).await.unwrap();
    assert!(manager.get(&id).unwrap().stats.is_none(), "статистика сброшена после остановки");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_players_paper() {
    run_players(Loader::Paper).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_players_vanilla() {
    run_players(Loader::Vanilla).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_players_fabric() {
    run_players(Loader::Fabric).await;
}

fn zip_names(path: &std::path::Path) -> Vec<String> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    (0..archive.len()).map(|i| archive.by_index(i).unwrap().name().unwrap().to_string()).collect()
}

/// Миры и копии на настоящем сервере: копия и экспорт на работающем сервере
/// (save-off → save-all flush → zip → save-on), автовыключение пустого сервера,
/// восстановление, импорт мира в формате одиночной игры и запуск с ним.
async fn run_backups(loader: Loader) {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let version = providers::list_versions(&http, loader, false).await.unwrap()[0].id.clone();
    println!("== бэкапы {loader:?} {version}");
    let id = manager
        .create(CreateServerRequest {
            name: format!("Бэкапы {loader:?}"),
            loader,
            game_version: version,
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 3,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;
    let meta = manager.store().load(&id).unwrap();
    assert!(meta.auto_backup.enabled && meta.auto_stop_minutes == 0, "настройки по умолчанию");
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;

    // Копия на работающем сервере.
    let info = manager.backup(&id, BackupKind::Manual).await.unwrap().expect("мир есть");
    println!("== копия {} ({} байт)", info.file, info.size_bytes);
    let zip = manager.store().backups_dir(&id).join(&info.file);
    let names = zip_names(&zip);
    assert!(names.contains(&"world/level.dat".to_string()), "{names:?}");
    assert!(names.iter().any(|n| n.ends_with(".mca")), "регионы мира в копии");
    assert!(!names.iter().any(|n| n.ends_with("session.lock")));
    let reply = manager.rcon(&id, "save-on").await.unwrap();
    println!("== save-on после копии: {reply}");
    assert!(reply.contains("already"), "автосохранение снова включено: {reply}");

    // Экспорт мира для одиночной игры, тоже на ходу.
    let out = tempfile::tempdir().unwrap();
    let exported = out.path().join("world.zip");
    manager.export_world(&id, exported.to_str().unwrap()).await.unwrap();
    let names = zip_names(&exported);
    let folder = format!("Бэкапы {loader:?}");
    assert!(names.contains(&format!("{folder}/level.dat")), "{names:?}");
    // Ад внутри мира: `DIM-1/` у старых версий, `dimensions/minecraft/the_nether/` у 26.x.
    // Регионы ада есть только у Paper: Vanilla и Fabric не создают их, пока туда никто не зашёл.
    assert!(
        names.iter().any(|n| n.contains("/DIM-1/") || n.contains("/the_nether/")),
        "ад внутри мира: {names:?}"
    );

    // Восстановление и импорт только на остановленном сервере.
    assert!(manager.restore_backup(&id, &info.file).await.is_err());

    // Автовыключение: «минута» в тесте длится секунду.
    manager.set_minute_for_tests(Duration::from_secs(1));
    manager
        .update(&id, hearth_lib::servers::ServerPatch { auto_stop_minutes: Some(5), ..Default::default() })
        .await
        .unwrap();
    let waiting = Instant::now();
    while manager.status(&id) != ServerStatus::Stopped {
        assert!(waiting.elapsed() < Duration::from_secs(90), "пустой сервер не выключился сам");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(manager.console(&id).iter().any(|l| l.text.contains("никого нет")), "в консоли объяснение");
    println!("== выключился сам за {:?}", waiting.elapsed());

    let game = manager.store().game_dir(&id);
    std::fs::write(game.join("world").join("marker.txt"), b"after").unwrap();
    let safety = manager.restore_backup(&id, &info.file).await.unwrap().expect("страховочная копия");
    assert!(!game.join("world/marker.txt").exists(), "мир вернулся к копии");
    assert!(zip_names(&manager.store().backups_dir(&id).join(&safety.file)).contains(&"world/marker.txt".to_string()));

    // Импорт мира в формате одиночной игры (это наш экспорт) и запуск с ним.
    manager.import_world(&id, exported.to_str().unwrap()).await.unwrap();
    assert!(game.join("world/level.dat").is_file());
    let kinds: Vec<BackupKind> = manager.backups(&id).unwrap().into_iter().map(|b| b.kind).collect();
    println!("== копии: {kinds:?}");
    assert!(kinds.contains(&BackupKind::BeforeImport) && kinds.contains(&BackupKind::BeforeRestore));

    manager
        .update(&id, hearth_lib::servers::ServerPatch { auto_stop_minutes: Some(0), ..Default::default() })
        .await
        .unwrap();
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_backups_paper() {
    run_backups(Loader::Paper).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_backups_vanilla() {
    run_backups(Loader::Vanilla).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_backups_fabric() {
    run_backups(Loader::Fabric).await;
}

/// Плагины и моды с Modrinth на настоящем сервере: поставить, запустить,
/// убедиться, что загрузился, и удалить на остановленном.
async fn run_mods(loader: Loader, project: &str, marker: &str) {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let version = providers::list_versions(&http, loader, false).await.unwrap()[0].id.clone();
    println!("== моды {loader:?} {version}: {project}");
    let id = manager
        .create(CreateServerRequest {
            name: format!("Моды {loader:?}"),
            loader,
            game_version: version,
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 3,
            seed: None,
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;

    let found = manager.search_mods(&id, marker, 0).await.unwrap();
    assert!(found.hits.iter().any(|h| h.title.contains(marker)), "поиск находит {marker}");
    let files = manager.install_mod(&id, project).await.unwrap();
    println!("== поставлено: {files:?}");
    assert!(!files.is_empty());

    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    assert!(
        manager.console(&id).iter().any(|l| l.text.contains(marker)),
        "в логе видно, что {marker} загрузился"
    );
    // Статистика (команды Paper для Purpur) работает.
    let started = Instant::now();
    while manager.get(&id).unwrap().stats.and_then(|s| s.tps).is_none() {
        assert!(started.elapsed() < Duration::from_secs(30), "TPS не пришёл");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let listed = manager.mods(&id).await.unwrap();
    println!("== список: {:?}", listed.items.iter().map(|m| (&m.title, &m.version)).collect::<Vec<_>>());
    assert!(listed.online && listed.items.iter().any(|m| m.title.contains(marker)));
    assert!(manager.remove_mod(&id, &files[0]).await.is_err(), "на работающем не удаляет");
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();
    for file in &files {
        manager.remove_mod(&id, file).await.unwrap();
    }
    assert!(manager.mods(&id).await.unwrap().items.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_mods_purpur() {
    run_mods(Loader::Purpur, "luckperms", "LuckPerms").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_mods_fabric() {
    run_mods(Loader::Fabric, "gvQqBUqZ", "Lithium").await;
}

/// Пресет «Производительность» и предгенерация Chunky на настоящем сервере.
async fn run_preset(loader: Loader) {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let version = providers::list_versions(&http, loader, false).await.unwrap()[0].id.clone();
    println!("== пресет {loader:?} {version}");
    let id = manager
        .create(CreateServerRequest {
            name: format!("Пресет {loader:?}"),
            loader,
            game_version: version,
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 3,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;
    // Первый запуск: Paper создаёт свои файлы настроек.
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    // Без Chunky понятная ошибка.
    let err = manager.pregen_start(&id, 200).await.unwrap_err().to_string();
    println!("== без Chunky: {err}");
    assert!(err.contains("Chunky"));
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    let result = manager.apply_preset(&id).await.unwrap();
    println!("== пресет: {result:#?}");
    assert!(!result.settings.is_empty());
    assert!(!result.paper_config_missing);
    if loader == Loader::Fabric {
        assert!(result.installed.iter().any(|f| f.contains("lithium")), "Lithium поставлен");
    } else {
        assert!(result.settings.len() >= 6, "настройки Paper применены: {:?}", result.settings);
    }
    assert!(manager.apply_preset(&id).await.unwrap().settings.is_empty(), "повторно ничего не меняет");

    manager.install_mod(&id, "chunky").await.unwrap();
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    let status = manager.pregen_start(&id, 160).await.unwrap();
    println!("== старт: {status:?}");
    let started = Instant::now();
    let last = loop {
        let s = manager.pregen_status(&id).await.unwrap();
        println!("== прогресс: {s:?}");
        if !s.running {
            break s;
        }
        assert!(started.elapsed() < Duration::from_secs(180), "предгенерация слишком долгая");
        tokio::time::sleep(Duration::from_secs(2)).await;
    };
    println!("== итог: {last:?}");
    for line in manager.console(&id).iter().filter(|l| l.text.contains("Chunky") || l.text.contains("chunky")) {
        println!("== консоль: {}", line.text);
    }
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_preset_paper() {
    run_preset(Loader::Paper).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_preset_fabric() {
    run_preset(Loader::Fabric).await;
}

/// Обновление сервера на новую версию игры с модами и обновление сборки Paper.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_upgrade() {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let request = |name: &str, loader: Loader, version: String| CreateServerRequest {
        name: name.into(),
        loader,
        game_version: version,
        memory_mb: 2048,
        port: Some(free_port()),
        game_mode: GameMode::Creative,
        difficulty: Difficulty::Peaceful,
        max_players: 3,
        seed: Some("hearth".into()),
        eula_accepted: true,
        pirate_mode: false,
        nick_protection: false,
        ely_skins: false,
    };

    // Fabric: предыдущая версия игры с Lithium → последняя.
    let versions = providers::list_versions(&http, Loader::Fabric, false).await.unwrap();
    let (latest, previous) = (versions[0].id.clone(), versions[1].id.clone());
    println!("== Fabric {previous} → {latest}");
    let id = manager.create(request("Обновление", Loader::Fabric, previous.clone())).await.unwrap().id;
    manager.install_mod(&id, "lithium").await.unwrap();
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    let info = manager.check_update(&id).await.unwrap();
    println!("== проверка: {info:?}");
    assert_eq!(info.newer_versions.first(), Some(&latest));
    let plan = manager.plan_update(&id, &latest).await.unwrap();
    println!("== план: {plan:?}");
    assert!(plan.mods.iter().any(|m| m.title == "Lithium" && m.status == hearth_lib::upgrade::ModCompatStatus::Ready));
    let older = versions[2].id.clone();
    assert!(manager.update_server(&id, Some(&older)).await.is_err(), "на старую версию нельзя");

    let result = manager.update_server(&id, Some(&latest)).await.unwrap();
    println!("== итог: updated {:?}, disabled {:?}, notes {:?}", result.updated, result.disabled, result.notes);
    assert_eq!(result.meta.game_version, latest);
    assert_eq!(result.backup.as_ref().map(|b| b.kind), Some(BackupKind::BeforeUpdate));
    let mods = manager.mods(&id).await.unwrap();
    println!("== моды после: {:?}", mods.items.iter().map(|m| (&m.title, &m.version)).collect::<Vec<_>>());
    // Не по номеру версии игры: один файл мода бывает сразу для нескольких версий.
    let want = plan.mods.iter().find(|m| m.title == "Lithium").and_then(|m| m.new_version.clone());
    assert!(mods.items.iter().any(|m| m.title == "Lithium" && m.version == want));
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    assert!(
        manager.console(&id).iter().any(|l| l.text.contains(&latest)),
        "сервер запустился на новой версии"
    );
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    // Paper: та же версия, но «старая» сборка → свежая.
    let version = providers::list_versions(&http, Loader::Paper, false).await.unwrap()[0].id.clone();
    let paper = manager.create(request("Сборка", Loader::Paper, version)).await.unwrap().id;
    manager.install(&paper).await.unwrap();
    let mut meta = manager.store().load(&paper).unwrap();
    let fresh = meta.loader_version.clone().unwrap();
    meta.loader_version = Some("1".into());
    manager.store().save(&meta).await.unwrap();
    let info = manager.check_update(&paper).await.unwrap();
    assert_eq!(info.new_build.as_deref(), Some(fresh.as_str()));
    let result = manager.update_server(&paper, None).await.unwrap();
    assert_eq!(result.meta.loader_version.as_deref(), Some(fresh.as_str()));
    assert!(manager.check_update(&paper).await.unwrap().new_build.is_none());
    println!("== Paper сборка {fresh}: ок");
}

/// NeoForge и Forge: установка через их установщик, запуск через файл
/// аргументов, моды из пресета и повторный запуск с ними.
async fn run_forge_like(loader: Loader) {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let versions = providers::list_versions(&http, loader, false).await.unwrap();
    println!("== {loader:?}: версии {:?}", versions.iter().take(5).map(|v| &v.id).collect::<Vec<_>>());
    let version = versions[0].id.clone();
    let id = manager
        .create(CreateServerRequest {
            name: format!("Модпак {loader:?}"),
            loader,
            game_version: version.clone(),
            memory_mb: 3072,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 3,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;
    let started = Instant::now();
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    let meta = manager.store().load(&id).unwrap();
    println!("== {loader:?} {version} (сборка {:?}) запущен за {:?}, запуск: {:?}", meta.loader_version, started.elapsed(), meta.jar);
    assert!(meta.jar.as_deref().is_some_and(|j| j.ends_with("args.txt")));
    let game = manager.store().game_dir(&id);
    assert!(!game.join("hearth-installer.jar").exists(), "установщик убран");
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    let preset = manager.apply_preset(&id).await.unwrap();
    println!("== пресет: installed {:?}, skipped {:?}", preset.installed, preset.skipped);
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    let mods = manager.mods(&id).await.unwrap();
    println!("== моды: {:?}", mods.items.iter().map(|m| &m.title).collect::<Vec<_>>());
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_neoforge() {
    run_forge_like(Loader::NeoForge).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_forge() {
    run_forge_like(Loader::Forge).await;
}

/// Реальная память JVM из GC-лога и история замеров для графиков.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_heap_monitoring() {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let version = providers::list_versions(&http, Loader::Paper, false).await.unwrap()[0].id.clone();
    let id = manager
        .create(CreateServerRequest {
            name: "Память".into(),
            loader: Loader::Paper,
            game_version: version,
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 3,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;
    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    let started = Instant::now();
    let stats = loop {
        let s = manager.get(&id).unwrap().stats;
        if let Some(s) = s.filter(|s| s.heap_used_mb.is_some()) {
            break s;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "куча из GC-лога не появилась");
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let history = manager.stats_history(&id);
    println!("== процесс {:?} МБ, куча {:?} МБ, пик {:?}, замеров {}", stats.memory_mb, stats.heap_used_mb, stats.heap_peak_mb, history.len());
    let heap = stats.heap_used_mb.unwrap();
    assert!(heap > 10 && heap < 2048, "куча в разумных пределах: {heap}");
    assert!(!history.is_empty());
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();
    assert!(!manager.stats_history(&id).is_empty(), "история остаётся после остановки");
}

// ---- процесс-сторож ----

/// Как в жизни: «Hearth» (этот же тестовый exe в отдельном процессе) запускает
/// сервер, держит сторожа и падает. Сторож через RCON останавливает сервер, и
/// тот успевает сохранить мир, хотя Job Object без сторожа убил бы его сразу.
#[test]
#[ignore]
fn live_watchdog_saves_world_when_hearth_dies() {
    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready.txt");
    let mut fake = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["live_watchdog_fake_hearth", "--exact", "--ignored", "--nocapture"])
        .env("HEARTH_FAKE_HEARTH", &ready)
        .spawn()
        .unwrap();

    let started = Instant::now();
    while !ready.is_file() {
        assert!(fake.try_wait().unwrap().is_none(), "«Hearth» завершился раньше времени");
        assert!(started.elapsed() < Duration::from_secs(900), "сервер не запустился");
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(Duration::from_millis(300));
    let text = std::fs::read_to_string(&ready).unwrap();
    let mut lines = text.lines();
    let game_dir = std::path::PathBuf::from(lines.next().unwrap());
    let port: u16 = lines.next().unwrap().parse().unwrap();
    let log = game_dir.join("logs").join("latest.log");
    assert!(!std::fs::read_to_string(&log).unwrap_or_default().contains("Stopping server"));

    println!("== «Hearth» падает");
    fake.kill().unwrap();
    fake.wait().unwrap();

    let killed = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
        assert!(killed.elapsed() < Duration::from_secs(240), "сервер не остановился после падения Hearth");
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(Duration::from_secs(2));
    let text = std::fs::read_to_string(&log).unwrap();
    println!("== сервер остановлен за {:?}", killed.elapsed());
    assert!(text.contains("Stopping server"), "сервер остановился командой stop, а не был убит:\n{text}");
    assert!(text.contains("Saving worlds") || text.contains("Saving chunks"), "мир сохранён:\n{text}");
}

/// «Hearth» для теста выше: запускается только из него.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_watchdog_fake_hearth() {
    let Ok(ready) = std::env::var("HEARTH_FAKE_HEARTH") else { return };
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = std::path::Path::new(&ready).parent().unwrap().join("servers");
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let manager = test_manager(&paths, &http, &servers, Arc::new(PrintSink::default()));

    let mut guard = std::process::Command::new(std::env::current_exe().unwrap());
    guard
        .args(["live_watchdog_guard", "--exact", "--ignored"])
        .env("HEARTH_WATCHDOG_JOB", manager.job_name().expect("job создан"));
    // HEARTH_NO_GUARD=1: проверка, что без сторожа тест действительно падает.
    if std::env::var("HEARTH_NO_GUARD").is_err() {
        manager.attach_watchdog(hearth_lib::watchdog::Watchdog::spawn(guard).unwrap());
    }

    let version = providers::list_versions(&http, Loader::Vanilla, false).await.unwrap()[0].id.clone();
    let port = free_port();
    let meta = manager
        .create(CreateServerRequest {
            name: "Сторож".into(),
            loader: Loader::Vanilla,
            game_version: version,
            memory_mb: 2048,
            port: Some(port),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 2,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap();
    manager.start(&meta.id).await.unwrap();
    wait_running(&manager, &meta.id).await;
    let game_dir = manager.store().game_dir(&meta.id);
    std::fs::write(&ready, format!("{}\n{port}\n", game_dir.display())).unwrap();
    tokio::time::sleep(Duration::from_secs(900)).await;
}

/// Сторож для теста выше: запускается только из «Hearth».
#[test]
#[ignore]
fn live_watchdog_guard() {
    let Ok(job) = std::env::var("HEARTH_WATCHDOG_JOB") else { return };
    hearth_lib::watchdog::serve(&job);
}

// ---- скины Ely.by ----

/// Пиратский сервер со скинами Ely.by из мастера: плагин скинов ставится вместе
/// с сервером, загружается, и после запуска (когда плагин допишет свои
/// настройки) Ely.by в них по-прежнему включён. Потом переключатель убирает
/// и возвращает плагин.
async fn run_skins(loader: Loader, marker: &str) {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let servers = tempfile::tempdir().unwrap();
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(paths.cache_dir()).unwrap();
    let sink = Arc::new(PrintSink::default());
    let manager = test_manager(&paths, &http, servers.path(), sink.clone());

    let version = providers::list_versions(&http, loader, false).await.unwrap()[0].id.clone();
    println!("== {loader:?} {version}");
    let meta = manager
        .create(CreateServerRequest {
            name: format!("Скины {loader:?}"),
            loader,
            game_version: version,
            memory_mb: 3072,
            port: Some(free_port()),
            game_mode: GameMode::Creative,
            difficulty: Difficulty::Peaceful,
            max_players: 2,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: true,
            nick_protection: false,
            ely_skins: true,
        })
        .await
        .unwrap();
    let id = meta.id.clone();
    assert!(meta.ely_skins);

    manager.start(&id).await.unwrap();
    wait_running(&manager, &id).await;
    let meta = manager.store().load(&id).unwrap();
    let file = meta.skin_plugin.clone().expect("плагин скинов поставлен");
    println!("== поставлен {file}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    let console = manager.console(&id);
    assert!(
        console.iter().any(|l| l.text.contains(marker)),
        "плагин скинов загрузился (ищу «{marker}» в консоли)"
    );
    manager.stop(&id, STOP_TIMEOUT).await.unwrap();

    let game_dir = manager.store().game_dir(&id);
    if loader.is_paper_like() {
        let text = std::fs::read_to_string(game_dir.join("plugins/SkinsRestorer/config.yml")).unwrap();
        assert!(text.contains("elyByEnabled: true"), "Ely.by включён после запуска:\n{text}");
        assert!(text.lines().count() > 10, "плагин дописал остальные настройки сам");
    } else {
        let text = std::fs::read_to_string(game_dir.join("config/skinrestorer/config.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["join"]["autoFetch"]["enabled"], true, "{text}");
        assert_eq!(value["join"]["autoFetch"]["providers"][0], "ely.by", "{text}");
        assert_eq!(value["language"], "ru_ru", "{text}");
    }

    // Переключатель в настройках: убрать и вернуть.
    let off = manager.set_ely_skins(&id, false).await.unwrap();
    assert!(!off.ely_skins && off.skin_plugin.is_none());
    let mods = manager.mods(&id).await.unwrap();
    assert!(!mods.items.iter().any(|m| m.file == file), "jar убран");
    let on = manager.set_ely_skins(&id, true).await.unwrap();
    assert!(on.ely_skins && on.skin_plugin.is_some());
    let mods = manager.mods(&id).await.unwrap();
    assert!(mods.items.iter().any(|m| m.ely_skins), "в списке модов помечен как скины Ely.by");

    // Выключение пиратского режима убирает скины: с лицензией они настоящие.
    let result = manager.set_pirate_mode(&id, false, false).await.unwrap();
    assert!(!result.meta.ely_skins && result.meta.skin_plugin.is_none());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_skins_paper() {
    run_skins(Loader::Paper, "SkinsRestorer").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_skins_fabric() {
    run_skins(Loader::Fabric, "skinrestorer").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_skins_neoforge() {
    run_skins(Loader::NeoForge, "skinrestorer").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn live_skins_forge() {
    run_skins(Loader::Forge, "skinrestorer").await;
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Пробный запуск на настоящем NeoForge: копия рабочего сервера BMC6 из Hearth
/// (уже установленного, ничего не скачивается), из которой убрана библиотека
/// Balm и в которую добавлены ScalableLux, REI и Map Distance Fix из сборки
/// лаунчера. Hearth должен доложить Balm из сборки, убрать ScalableLux (лезет в
/// клиентский код) и оставить сервер работать.
/// `cargo test --test live trial_run_bmc6 -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn trial_run_bmc6() {
    let local = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap());
    let roaming = std::path::PathBuf::from(std::env::var("APPDATA").unwrap());
    let source = local.join("Hearth/servers/bmc6-server-e8509b");
    let instance_mods = roaming.join(".hearth/instances/bmc6/mods");
    // Java та же, что у Hearth: данные Hearth только читаются.
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let paths = Paths::new(shared.join("config"), local.join("Hearth"));
    let http = Http::new(shared.join("cache")).unwrap();
    let servers = tempfile::tempdir().unwrap();
    let sink = Arc::new(PrintSink::default());
    let manager = test_manager(&paths, &http, servers.path(), sink.clone());

    let source_meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(source.join("server.json")).unwrap()).unwrap();
    let store = manager.store();
    let mut meta = store
        .create(CreateServerRequest {
            name: "BMC6 пробный".into(),
            loader: Loader::NeoForge,
            game_version: "26.1.2".into(),
            memory_mb: 6144,
            port: Some(free_port()),
            game_mode: GameMode::Survival,
            difficulty: Difficulty::Normal,
            max_players: 4,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap();
    let game = store.game_dir(&meta.id);
    for dir in ["libraries", "mods", "config", "defaultconfigs"] {
        copy_dir(&source.join("server").join(dir), &game.join(dir));
    }
    std::fs::copy(source.join("server/user_jvm_args.txt"), game.join("user_jvm_args.txt")).unwrap();
    // По началу имени: версии в сборке и на сервере обновляются.
    let find = |dir: &std::path::Path, prefix: &str| {
        let name = |e: std::fs::DirEntry| e.file_name().to_string_lossy().into_owned();
        std::fs::read_dir(dir).unwrap().flatten().map(name).find(|n| n.starts_with(prefix)).unwrap_or_else(|| panic!("нет {prefix}"))
    };
    std::fs::remove_file(game.join("mods").join(find(&game.join("mods"), "balm-"))).unwrap();
    for prefix in ["ScalableLux-", "RoughlyEnoughItems-", "mapdistancefix-"] {
        let extra = find(&instance_mods, prefix);
        std::fs::copy(instance_mods.join(&extra), game.join("mods").join(&extra)).unwrap();
    }
    meta.installed = true;
    meta.jar = source_meta["jar"].as_str().map(String::from);
    meta.java_major = Some(25);
    meta.loader_version = Some("26.1.2.130".into());
    meta.launcher_instance = Some("bmc6".into());
    store.save(&meta).await.unwrap();

    let started = Instant::now();
    let report = manager.trial_run(&meta.id).await.unwrap();
    println!("== итог за {:?}: {report:#?}", started.elapsed());
    let trial: Vec<String> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::Trial(t) => Some(format!("{}/{}: {}", t.attempt, t.max_attempts, t.message)),
            _ => None,
        })
        .collect();
    println!("== события: {trial:#?}");
    if manager.status(&meta.id) == ServerStatus::Running {
        manager.stop(&meta.id, STOP_TIMEOUT).await.unwrap();
    }
    assert!(report.ok, "сервер не запустился");
    assert!(report.added.iter().any(|m| m.file.starts_with("balm-")), "Balm не доложен");
    assert!(!report.removed.iter().any(|m| m.file.starts_with("waystones")), "Waystones убран зря: Balm доложен");
    assert!(report.removed.iter().any(|m| m.file.starts_with("ScalableLux")), "ScalableLux не убран");
    assert!(game.join("mods-disabled").join(find(&instance_mods, "ScalableLux-")).is_file());
}

/// Весь путь мастера «Из сборки Hearth Launcher» на настоящей сборке: раскладка модов,
/// создание сервера, установка загрузчика той же версии, пробный запуск.
/// Сборки лаунчера только читаются; Java берётся из данных Hearth.
/// `all_mods` — на сервер все моды сборки, и клиентские; `without` — начала имён файлов, которые не класть
/// (их должен доложить пробный запуск).
async fn run_from_launcher(
    instance_id: &str,
    memory_mb: u32,
    all_mods: bool,
    without: &[&str],
) -> hearth_lib::trialrun::TrialReport {
    let local = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap());
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let paths = Paths::new(shared.join("config"), local.join("Hearth"));
    let http = Http::new(shared.join("cache")).unwrap();
    let servers = tempfile::tempdir().unwrap();
    let sink = Arc::new(PrintSink::default());
    let manager = test_manager(&paths, &http, servers.path(), sink.clone());

    let instance = manager
        .launcher_instances()
        .into_iter()
        .find(|i| i.id == instance_id)
        .unwrap_or_else(|| panic!("нет сборки {instance_id}"));
    println!("== сборка: {instance:?}");

    let started = Instant::now();
    let sort = manager.sort_instance_mods(instance_id).await.unwrap();
    let server_mods: Vec<String> = sort
        .mods
        .iter()
        .filter(|m| all_mods || m.place.on_server())
        .filter(|m| !without.iter().any(|w| m.file.starts_with(w)))
        .map(|m| m.file.clone())
        .collect();
    println!(
        "== раскладка за {:?}: модов {}, на сервер {}, не уверен {}, Modrinth {}",
        started.elapsed(),
        sort.mods.len(),
        server_mods.len(),
        sort.mods.iter().filter(|m| !m.sure).count(),
        sort.online
    );

    let meta = manager
        .create_from_instance(hearth_lib::fromlauncher::CreateFromInstanceRequest {
            instance_id: instance_id.into(),
            server_mods: server_mods.clone(),
            name: format!("{} проверка", instance.name),
            memory_mb,
            port: Some(free_port()),
            game_mode: GameMode::Survival,
            difficulty: Difficulty::Normal,
            max_players: 4,
            seed: Some("hearth".into()),
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap();
    let game = manager.store().game_dir(&meta.id);
    let copied = std::fs::read_dir(game.join("mods")).unwrap().count();
    assert_eq!(copied, server_mods.len(), "скопированы не все моды");

    let started = Instant::now();
    let meta = manager.install(&meta.id).await.unwrap();
    println!(
        "== установка за {:?}: загрузчик {:?} (в сборке {:?}), Java {:?}",
        started.elapsed(),
        meta.loader_version,
        instance.loader_version,
        meta.java_major
    );
    if instance.loader_version.is_some() {
        assert_eq!(
            meta.loader_version, instance.loader_version,
            "версия загрузчика не та, что в сборке"
        );
    }

    let started = Instant::now();
    let report = manager.trial_run(&meta.id).await.unwrap();
    println!("== пробный запуск за {:?}: {report:#?}", started.elapsed());
    let trial: Vec<String> = sink
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::Trial(t) => Some(format!("{}/{}: {}", t.attempt, t.max_attempts, t.message)),
            _ => None,
        })
        .collect();
    println!("== события: {trial:#?}");
    if manager.status(&meta.id) == ServerStatus::Running {
        manager.stop(&meta.id, STOP_TIMEOUT).await.unwrap();
    }
    assert!(report.ok, "сервер не запустился: {:?}", report.problem);
    report
}

/// `cargo test --test live from_launcher_fabric -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn from_launcher_fabric() {
    run_from_launcher("test-1.21.4-fabric", 2048, false, &[]).await;
}

/// Fabric: все моды сборки на сервер (клиентские Fabric сам пропускает), кроме библиотеки Collective,
/// которая нужна Stack Refill: пробный запуск должен доложить её из сборки.
/// `cargo test --test live from_launcher_fabric_all -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn from_launcher_fabric_all() {
    let report = run_from_launcher("test-1.21.4-fabric", 2048, true, &["collective-"]).await;
    assert!(
        report
            .added
            .iter()
            .any(|m| m.file.starts_with("collective-")),
        "Collective не доложен"
    );
}

/// `cargo test --test live from_launcher_bmc6 -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn from_launcher_bmc6() {
    run_from_launcher("bmc6", 6144, false, &[]).await;
}

/// Сверка модов со сборкой: на сервере подменяем один мод «старой версией»,
/// второй удаляем, третий кладём «убранным из сборки» и приводим всё к сборке.
/// Сервер не запускается, сборка только читается.
/// `cargo test --test live pack_sync -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn pack_sync() {
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let paths = Paths::new(shared.join("config"), shared.join("data"));
    let http = Http::new(shared.join("cache")).unwrap();
    let servers = tempfile::tempdir().unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let instance_id = "test-1.21.4-fabric";
    let sort = manager.sort_instance_mods(instance_id).await.unwrap();
    let on_server: Vec<_> = sort.mods.iter().filter(|m| m.place.on_server() && !m.mod_ids.is_empty()).collect();
    let id = manager
        .create_from_instance(hearth_lib::fromlauncher::CreateFromInstanceRequest {
            instance_id: instance_id.into(),
            server_mods: on_server.iter().map(|m| m.file.clone()).collect(),
            name: "Сверка".into(),
            memory_mb: 2048,
            port: Some(free_port()),
            game_mode: GameMode::Survival,
            difficulty: Difficulty::Normal,
            max_players: 4,
            seed: None,
            eula_accepted: true,
            pirate_mode: false,
            nick_protection: false,
            ely_skins: false,
        })
        .await
        .unwrap()
        .id;
    let diff = manager.pack_diff(&id).await.unwrap().expect("сборка есть");
    assert!(!diff.has_changes() && diff.other_game.is_none(), "сразу после создания всё совпадает: {diff:?}");

    let mods = manager.store().game_dir(&id).join("mods");
    let fake_jar = |file: &str, mod_id: &str| {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::fs::File::create(mods.join(file)).unwrap());
        zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default()).unwrap();
        write!(zip, r#"{{"id":"{mod_id}","version":"0.0.1"}}"#).unwrap();
        zip.finish().unwrap();
    };
    let old = on_server[0];
    std::fs::remove_file(mods.join(&old.file)).unwrap();
    fake_jar("old-version.jar", &old.mod_ids[0]);
    fake_jar("only-here.jar", "only_here");
    // «Убран из сборки»: дописываем в список прошлой сверки.
    fake_jar("gone.jar", "gone_mod");
    let baseline = manager.store().server_root(&id).join("launcher-mods.json");
    let mut keys: Vec<String> = serde_json::from_slice(&std::fs::read(&baseline).unwrap()).unwrap();
    keys.push("gone_mod".into());
    std::fs::write(&baseline, serde_json::to_vec(&keys).unwrap()).unwrap();

    let diff = manager.pack_diff(&id).await.unwrap().unwrap();
    println!("== разница: {diff:#?}");
    assert_eq!(diff.changed.len(), 1);
    assert_eq!((diff.changed[0].server_file.as_str(), &diff.changed[0].instance_file), ("old-version.jar", &old.file));
    assert_eq!(diff.removed.iter().map(|m| m.file.as_str()).collect::<Vec<_>>(), ["gone.jar"]);
    assert_eq!(diff.only_server, ["only-here.jar"]);

    // Без удаления: лишний мод остаётся и по-прежнему виден в разнице.
    let r = manager.sync_with_pack(&id, false).await.unwrap();
    assert_eq!((r.updated, r.added, r.removed), (1, 0, 0));
    assert!(mods.join(&old.file).is_file() && !mods.join("old-version.jar").exists());
    let diff = manager.pack_diff(&id).await.unwrap().unwrap();
    assert!(diff.changed.is_empty() && diff.removed.len() == 1, "{diff:?}");

    let r = manager.sync_with_pack(&id, true).await.unwrap();
    assert_eq!(r.removed, 1);
    assert!(!mods.join("gone.jar").exists() && mods.join("only-here.jar").is_file());
    assert!(manager.store().game_dir(&id).join("mods-disabled").join("gone.jar").is_file());
    assert!(!manager.pack_diff(&id).await.unwrap().unwrap().has_changes());
}

/// Сверка на настоящем BMC6: копия рабочего сервера из Hearth, моды которого
/// отстали от сборки, приводится к сборке и должна запуститься со своим миром.
/// Сервер и сборка владельца только читаются.
/// `cargo test --test live pack_sync_bmc6 -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn pack_sync_bmc6() {
    let local = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap());
    let source = local.join("Hearth/servers/bmc6-s-lizoy-bd363d");
    let shared = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("hearth-live");
    let paths = Paths::new(shared.join("config"), local.join("Hearth"));
    let http = Http::new(shared.join("cache")).unwrap();
    let servers = tempfile::tempdir().unwrap();
    let manager = test_manager(&paths, &http, servers.path(), Arc::new(PrintSink::default()));
    let id = "bmc6-sync";
    let root = servers.path().join(id);
    for dir in ["libraries", "mods", "config", "defaultconfigs", "world"] {
        copy_dir(&source.join("server").join(dir), &root.join("server").join(dir));
    }
    for file in ["server.properties", "user_jvm_args.txt", "usercache.json"] {
        std::fs::copy(source.join("server").join(file), root.join("server").join(file)).unwrap();
    }
    std::fs::copy(source.join("server.json"), root.join("server.json")).unwrap();
    // Чужой адрес playit и порт рабочего сервера копии не нужны.
    manager.store().modify(id, |m| m.playit = None).await.unwrap();
    let port = hearth_lib::servers::PropertyEntry { key: "server-port".into(), value: free_port().to_string() };
    manager.set_properties(id, vec![port]).await.unwrap();

    let diff = manager.pack_diff(id).await.unwrap().expect("сборка BMC6 есть");
    println!("== до: разных {}, добавить {:?}, убраны {:?}", diff.changed.len(), diff.added, diff.removed);
    let started = Instant::now();
    let r = manager.sync_with_pack(id, false).await.unwrap();
    println!("== сверка за {:?}: {} / {} / {}, копия {:?}", started.elapsed(), r.updated, r.added, r.removed, r.backup);
    assert_eq!(r.updated as usize, diff.changed.len());
    assert!(r.backup.is_some() || !root.join("server/world").is_dir());
    let after = manager.pack_diff(id).await.unwrap().unwrap();
    assert!(after.changed.is_empty() && after.added.is_empty(), "после сверки: {after:?}");

    let started = Instant::now();
    manager.start(id).await.unwrap();
    wait_running(&manager, id).await;
    println!("== запущен за {:?}", started.elapsed());
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(manager.status(id), ServerStatus::Running, "не упал сразу после запуска");
    manager.stop(id, STOP_TIMEOUT).await.unwrap();
    println!("== остановлен: {:?}", manager.status(id));
}
