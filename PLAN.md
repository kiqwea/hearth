# Сервер из сборки Hearth Launcher

В мастере создания сервера появляется вариант «Из сборки Hearth Launcher». Hearth показывает сборки лаунчера, игрок
выбирает одну, и Hearth создаёт сервер под неё: та же версия игры и загрузчик, моды сами раскладываются на «на сервер
и всем» и «только у тебя», нужные копируются, пробный запуск убирает моды, которые роняют сервер.

- [x] Этап 1: ядро: чтение сборок лаунчера и раскладка модов «сервер / только у игрока» (Opus 5.5, high)
  - `launcher.rs`: `default_root()` (`%APPDATA%\.hearth`, macOS `~/Library/Application Support/hearth`),
    `instances(root)` (недавние первыми, битые пропускаются), `instance(root, id)`, `instance_dir`, `mod_index`.
    `LauncherInstance.loader_version`: `loaderVersion` из hearth.json, иначе из `installed.versionId`
    (`fabric-loader-<v>-<игра>`, `<игра>-forge-<v>`, `neoforge-<v>`), если установка не устарела.
  - `jarmeta.rs`: `read(path) -> JarMeta` — id модов, обязательные зависимости с `side`, `fabric_environment`,
    `display_test`, `client_side_deps` (все зависимости от игры/загрузчика `side="CLIENT"`), `only_client_mixins`.
    Новая зависимость `toml = 1`.
  - `modsort.rs`: `sort(http, mods_dir, index) -> ModSort { mods: Vec<SortedMod>, online }`. `Place`:
    `everyone` / `serverOnly` / `playerOnly` (`on_server()`), `sure`, `Reason` (tagged `kind`: `modrinth`,
    `modFile`, `knownClientMod`, `requiredBy{title}`, `needsClientMod{title}`, `unknown`). У `SortedMod` есть
    `mod_ids` — для этапа 3 (виноватый мод по id из лога).
  - Порядок правил: `KNOWN_CLIENT` (id модов) → Modrinth: `server_side=unsupported` → игроку, `client_side=unsupported`
    → только сервер, затем `environment` версии (`client_only`, `client_only_server_optional`, `singleplayer_only` →
    игроку; `server_only`, `dedicated_server_only` → сервер; остальные известные → всем) → метаданные jar → «не
    уверен, на сервер». Потом зависимости: нужное серверному моду тянется на сервер (кроме зависимостей
    `side="CLIENT"`); неопознанный мод, требующий клиентский, становится клиентским; затем ещё раз подтяжка.
  - `modrinth::Version.environment` (поле есть в v2 `version_files`). `mods::scan` теперь `pub(crate)`.
  - Сверка с эталоном (`cargo test --lib bmc6_reference -- --ignored --nocapture`): 285 из 288 по границе
    «ставить на сервер / нет», все 192 нужных серверу мода на сервере. Лишние на сервере: Map Distance Fix, REI,
    ScalableLux (последний роняет сервер — его должен убрать этап 3). Без `KNOWN_CLIENT` — 283 из 288.
    «Не уверен» — 39 модов. Сверка с рабочим сервером «BMC6 server» в Hearth (`bmc6_server`, по sha1): то же самое —
    из 192 модов сервера раскладка не теряет ни одного, лишние те же три; SkinRestorer на сервере поставил сам Hearth.
  - Чего не делать: не разбирать классы ради `@Mod(dist=CLIENT)` (дорого, выигрыш один мод); правило «только
    клиентские mixin» слабое (у библиотеки Framework так же) — оно и `IGNORE_ALL_VERSION` дают `sure=false`,
    а подтяжка зависимостей возвращает библиотеки на сервер.
- [x] Этап 2: ядро: создание сервера из сборки: точная версия загрузчика, копирование модов и настроек (Sonnet 5.5, high)
  - `providers::resolve_pinned(http, loader, game, Option<&str>)` (`resolve` = без версии): Fabric — версия из
    списка meta, NeoForge — из maven-metadata (и номер должен подходить к версии игры), Forge — `<игра>-<сборка>`
    из maven-metadata Forge. Нет такой версии — последняя/рекомендованная, в консоль сервера строка «… не найден —
    ставлю …».
  - `ServerMeta`: `pinned_loader_version` (ставить эту версию; `do_install` берёт её; при обновлении сервера
    сбрасывается) и `launcher_instance` (id сборки — пригодится этапу 5: клиентские моды для сборки друзей).
  - `fromlauncher.rs`: `CreateFromInstanceRequest` (`instanceId`, `serverMods` — имена файлов из `mods` сборки, и
    поля мастера как в `CreateServerRequest`, без `loader`/`gameVersion`), `create(store, launcher_root, req) ->
    (ServerMeta, CopyReport)`. Копируются выбранные моды (имя проверяется: только `.jar` без путей, файл должен быть
    в сборке) и папки `config`, `defaultconfigs`, `kubejs`, `scripts`, `global_packs`, `openloader`, `paxi` целиком.
    Ошибка — сервер удаляется. Сервер создаётся не установленным: установка идёт обычным `install` мастера.
  - Команды: `list_launcher_instances`, `sort_launcher_mods(instanceId)`, `create_server_from_instance(request)`
    (обёртки в `manager`). В `api.ts` их ещё нет — это этап 4.
  - Живая проверка (`cargo test --lib live_launcher_instances -- --ignored --nocapture`): точные NeoForge
    26.1.2.130, Fabric 0.20.1, Forge 47.4.0 находятся; BMC6 — 195 модов на сервер, 665 файлов настроек, 353 МБ,
    ~2 с (первый раз дольше: антивирус); test-1.21.4-fabric — 6 модов.
  - Для этапа 4: если в сборке уже есть SkinRestorer, галочку «скины Ely.by» лучше не предлагать (Hearth поставит
    второй мод).
- [x] Этап 3: ядро: пробный запуск с поиском виноватого мода в логе и повтором (Opus 5.5, high)
  - `trialrun.rs` (только разбор и файлы): `scan_mods(dir) -> Vec<ModFile{file,title,mod_ids}>`,
    `diagnose(texts, mods, started) -> Diagnosis{suspects, missing, problem}`, `disable` (в `mods-disabled`),
    `read_since`, `crash_report_since`. Типы для интерфейса: `TrialReport{ok, attempts, removed, added, problem,
    cancelled}`, `TrialMod{file,title,reason,sure}`, `TrialReason` (tagged `kind`: `clientOnly`,
    `missingDependency{dependency}`, `incompatible{dependency}`, `failedToLoad`, `mixinFailed`, `crashed`,
    `neededBy{title}`), у причины есть `describe()` по-русски.
  - Правила разбора — в шапке `trialrun.rs`. Мод узнаётся по `TRANSFORMER/id@`, по `[файл.jar` в стеке и по имени
    mixin-метода `handler$abc000$id$…`; хвост строки стека ` {…mixin… from mod x}` отбрасывается (там все моды
    класса). Предупреждения `[mixin/]` и `/WARN]` не считаются. Догадка по стеку (`sure=false`) — только если точных
    находок нет, и убирается одна за попытку.
  - `manager::trial_run(id) -> TrialReport` (команда `trial_run_server`): `start` → ждём «Done» + 15 с
    (`TRIAL_SETTLE`), выход процесса, зависание (молчит 5 мин — `kill`) или отмену пользователем (`stop`/`kill`
    помечают `trial_cancel`; свои остановки — через `stop_server`/`kill_server`). Затем разбор консоли,
    `logs/latest.log` и свежего `crash-reports/*.txt`. Нет находок после «Done» — успех, сервер остаётся работать.
    Иначе: недостающая зависимость, если есть в сборке (`meta.launcher_instance`), копируется на сервер (одна на
    всех требующих, повторно не кладётся); нет — убирается требующий мод; виноватые — в `mods-disabled`. Не больше
    8 попыток (`TRIAL_ATTEMPTS`). Убран мод защиты ников/скинов — выключается в `ServerMeta`.
  - Событие `Event::Trial(TrialEvent{serverId, attempt, maxAttempts, message})` — ход для мастера этапа 4.
    Строки «Убран/Добавлен…» пишутся в консоль сразу после неудачной попытки (интерфейс консоль при запуске не
    чистит — второй раз не писать).
  - Важное из живых логов: ScalableLux сервер НЕ роняет — пишет `NoClassDefFoundError: net/minecraft/client/…` и
    сервер запускается (а свет сломан); REI так же падает в `LocalPlayer` уже после «Done». Поэтому клиентский код
    ищется и после удачного старта. ScalableLux срабатывает не всегда — только при некоторых блоках (без Waystones и
    KleeSlabs ошибки не было).
  - Проверка: юнит-тесты на настоящих выдержках (`testdata/trial/`, только `.txt` — `*.log` в .gitignore: ScalableLux на NeoForge, отчёт о падении e4mc) и
    на образцах форматов Forge/Fabric; `cargo test --lib real_logs -- --ignored` — на 13 тыс. строк рабочего BMC6
    ложных виноватых нет; `cargo test --test live trial_run_bmc6 -- --ignored --nocapture` — копия рабочего BMC6 без
    Balm, плюс ScalableLux, REI, Map Distance Fix: 3 запуска, ~1,5 мин, Balm доложен, ScalableLux и REI убраны,
    Map Distance Fix остался (не мешает), сервер работает.
  - Не проверено вживую: форматы Fabric (запуск скачанного сервера Fabric в черновой папке не разрешили) — сделать
    на этапе 6 через Hearth на test-1.21.4-fabric (это сборка 26.3).
  - Чего не делать: не искать «клиентский код» по `ClassNotFoundException` из предупреждений mixin («@Mixin target …
    was not found») — так ведут себя рабочие моды (Open Parties and Claims).
- [x] Этап 4: интерфейс мастера: выбор сборки, экран раскладки с ручной правкой, ход установки и итог (Sonnet 5.5, medium)
  - `api.ts`: `listLauncherInstances`, `sortLauncherMods`, `createServerFromInstance`, `trialRun`; в `store` —
    `trial[serverId]` (последнее событие `trial`). Имитация всех четырёх — в `mock.ts` (BMC6 с двумя попытками).
  - `screens/wizard/FromLauncher.tsx`: `InstancePicker`, `ModsStep`, `LauncherInstallStep`, `TrialResult`.
    `Wizard.tsx`: блок «С чего начать» (только если в лаунчере есть сборки), `WizardForm.source/instanceId`,
    выбор ядра вынесен в `ScratchCore`, общие `EulaCard`/`StepIcon`. Шаги: «Сборка и мир» → «Моды» → «Пробный
    запуск»; у сборки без модов шага «Моды» нет.
  - Раскладка: ручная правка — `Overrides` (файл → на сервер), совпадение с предложением Hearth правкой не
    считается. Фильтры «Все / На сервер / Только у игроков / Не уверен / Изменённые», поиск. Раскладка кэшируется
    в мастере на выбранную сборку (назад-вперёд не перезапрашивает Modrinth), правки сбрасываются при смене сборки.
  - Мод скинов/защиты ников уже в сборке (`skins?restorer`, `easyauth|authme` по названию, файлу, id) — Hearth свой
    не ставит (`elySkins`/`nickProtection` = false), на шаге «Моды» об этом подсказка.
  - Строки «Убран/Добавлен…» под шагом пробного запуска берутся из событий `trial`, кроме сообщений
    «Пробный запуск…» и «Сервер запустился» (зависит от текстов в `manager::trial_loop`).
  - Проверено только в браузере на имитации (`npm run dev`), с настоящим ядром — на этапе 6.
- [x] Этап 5: сборка для друзей: моды не с Modrinth тоже попадают (zip и overrides в .mrpack) (Sonnet 5.5, medium)
  - `friendpack.rs`: `PackFile.source` — `Source::Modrinth{url,sha1,sha512,size,local}` или `Source::File(path)`.
    Файлы не с Modrinth: в zip — в `mods/`, в .mrpack — в `overrides/mods/` (в `modrinth.index.json` их нет).
    Jar в архив кладутся без сжатия (`Stored`). Файл версии Modrinth выбирается по sha1 файла на диске.
  - Мод сервера не с Modrinth (`ClientSide::Unknown`) идёт игрокам, если jar не говорит «только сервер»
    (`environment: server` у Fabric, `displayTest = IGNORE_SERVER_VERSION`). Строки «передайте отдельно» больше нет.
  - Сервер из сборки лаунчера (`meta.launcher_instance`, сборка жива и та же игра/загрузчик —
    `Manager::pack_instance`): друзьям идут ВСЕ jar сборки (и клиентские — у владельца с ними работает), потом моды
    сервера, которых в сборке нет (по sha1), потом «Замена OptiFine». Иначе — как раньше, только моды сервера.
    `friendpack::FromInstance{name, mods_dir, index}` передаётся в `preview`/`build`.
  - `Taken` — без повторов по проекту, sha1 и имени файла. Название файла не с Modrinth: из jar (`displayName`),
    потому что лаунчер пишет в `hearth-mods.json` имя файла.
  - `PackSummary`: новые `files` (что ляжет файлами) и `instance` (название сборки). В `FriendPack.tsx` — строки
    про сборку и про файлы; галочка «по желанию» прячется у сервера из сборки, если выбирать не из чего.
  - Проверка: `cargo test --lib live_instance_packs -- --ignored --nocapture` — BMC6: 288 модов, 48 файлами, .mrpack
    99 МБ, ~5 с; test-1.21.4-fabric: 15 модов, все с Modrinth. Старый `live_build_packs` (Fabric) проходит.
    Интерфейс — на имитации (обычный сервер и сервер из BMC6).
  - Чего не делать: папку `config` сборки в архив не класть (личные настройки, размер) — только по просьбе владельца.
- [x] Этап 6: живая проверка на BMC6 и test-1.21.4-fabric, SPEC.md, выпуск релиза (Sonnet 5.5, medium)
  - `tests/live.rs`: `run_from_launcher(instance, memory, all_mods, without)` — весь путь мастера через
    `ServerManager` (раскладка → `create_from_instance` → `install` → `trial_run`) на настоящих сборках, серверы во
    временной папке. Тесты `from_launcher_fabric`, `from_launcher_fabric_all`, `from_launcher_bmc6`.
  - Итоги: test-1.21.4-fabric — 6 из 15 модов на сервер, Fabric 0.20.1 как в сборке, запуск с первой попытки ~25 с.
    Все 15 модов на сервер — Fabric сам пропускает клиентские (`environment: client`), сервер работает; без
    Collective — Fabric-формат «нужен мод» разобран, Collective доложен из сборки, 2 попытки. BMC6 — 195 из 288 на
    сервер, NeoForge 26.1.2.130, 2 попытки ~1,5 мин: убраны ScalableLux и REI, сервер работает.
  - Чего не делать: `cargo fmt` в этом проекте не запускать — код не по rustfmt, он переформатирует весь крейт.
  - Интерфейс с настоящим ядром (окно Hearth) не прогонялся: проверено ядро тем же путём, что вызывает мастер.
  - Выпущена 0.14.0.

- [x] Этап 7: охота на баги и сверка модов со сборкой (Opus 5.6)
  - Решения — в `SPEC.md` (записи 2026-12-28). Контракты: `ServerStore::modify`, `Manager::pack_diff` / `sync_with_pack`,
    `process::build_args(meta, jar, java_major)`, `level_name()` возвращает `Result`.
  - Проверка: `cargo test --lib`; живые `live_vanilla_java8` (1.16.5), `pack_sync`, `pack_sync_bmc6` (копия сервера владельца).
  - Чего не делать: не сохранять `ServerMeta`, прочитанную до `await` на секунды и минуты, — только `modify`.
  - Известно и не сделано: Java на macOS качается сборкой для Windows (macOS не выпускается); зависимости Modrinth, где
    указан только `version_id` без проекта, пропускаются.

## Что известно заранее

- Лаунчер — соседний проект `Desktop\Hearth launcher` (крейт `crates/hearth-core`). Hearth его не меняет и не
  подключает как зависимость: читаем только файлы (решение владельца 2026-12-05: никаких кнопок в лаунчере).
- Данные лаунчера: `%APPDATA%\.hearth` (на macOS `~/Library/Application Support/hearth`). Сборки —
  `instances\<id>\`:
  - `hearth.json`: `name`, `gameVersion`, `loader` (`vanilla`/`fabric`/`forge`/`neoForge`, camelCase),
    `installed.versionId` (например `neoforge-26.1.2.130`) — отсюда точная версия загрузчика;
  - `mods\` — jar (бывают и `.disabled`, их пропускать);
  - `hearth-mods.json` — `{ "<файл.jar>": { projectId, title, description, iconUrl, version, versionId } }` для
    модов, поставленных из Modrinth; для остальных записи нет;
  - `config\`, `defaultconfigs\` — настройки модов.
- В лаунчере сейчас две сборки: `bmc6` (NeoForge 26.1.2, 288 модов) и `test-1.21.4-fabric`.
- Эталон для проверки раскладки: `Desktop\BMC6 - какие моды куда.txt` — владелец разложил BMC6 вручную и
  проверил запуском настоящего сервера 02.12.2026 (148 модов «на сервере и у игроков», остальное — в других
  разделах файла). Раскладка этапа 1 сверяется с ним.
- Hearth уже умеет: `mods.rs` (`ClientSide` из Modrinth, опознание jar по sha1), `friendpack.rs` (сборка для
  друзей), `servers::CreateServerRequest` (версии загрузчика в нём нет — ставится последняя), мастер
  `src/screens/wizard/Wizard.tsx` (шаги «Сервер» → «Установка», последний шаг установки — первый запуск).

## Подсказки к этапам

- Этап 1. Порядок источников: `client_side`/`server_side` проекта на Modrinth (по `projectId` из
  `hearth-mods.json`, иначе по sha1) → метаданные внутри jar (`fabric.mod.json` `environment`;
  `META-INF/neoforge.mods.toml` / `mods.toml`: `displayTest`, `side` у зависимостей, признаки клиентского мода) →
  небольшой встроенный список известных клиентских модов. Зависимости мода «на сервер» тоже идут на сервер.
  «Не уверен» по умолчанию идёт на сервер — его проверит пробный запуск этапа 3.
- Этап 3. Опираться на настоящие отчёты падений NeoForge/Fabric/Forge (клиентский класс на выделенном сервере,
  нехватка зависимости, ошибка загрузки мода). Виноватый мод уходит из `mods` в отдельную папку, не удаляется.
  Ограничить число повторов.
