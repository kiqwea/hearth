// Состояние интерфейса: серверы, их статусы, консоли, прогресс установки, экран.
// Ядро присылает события, store складывает их сюда, компоненты читают.

import { create } from "zustand";

import type { AppConfig } from "../bindings/AppConfig";
import type { ConsoleLine } from "../bindings/ConsoleLine";
import type { Event } from "../bindings/Event";
import type { InstallProgress } from "../bindings/InstallProgress";
import type { NetworkInfo } from "../bindings/NetworkInfo";
import type { PlayitStatus } from "../bindings/PlayitStatus";
import type { ServerStatus } from "../bindings/ServerStatus";
import type { ServerSummary } from "../bindings/ServerSummary";
import type { StatsSample } from "../bindings/StatsSample";
import type { SystemInfo } from "../bindings/SystemInfo";
import type { TrialEvent } from "../bindings/TrialEvent";
import { t } from "../i18n";
import { api, errorMessage, openExternal, type AvailableUpdate } from "./api";

/** Сколько строк консоли держим в интерфейсе на сервер (столько же хранит ядро). */
const CONSOLE_LIMIT = 5000;
/** Как часто проверять обновления Hearth, пока приложение открыто. */
const UPDATE_CHECK_INTERVAL = 6 * 60 * 60 * 1000;
/** Час замеров раз в 5 секунд, как в ядре. */
const HISTORY_LIMIT = 720;

export type ServerTab = "overview" | "console" | "players" | "settings" | "backups" | "mods";

export type View =
  | { kind: "loading" }
  | { kind: "welcome" }
  | { kind: "wizard"; run?: number }
  | { kind: "server"; id: string; tab: ServerTab };

export interface Toast {
  id: number;
  kind: "error" | "info" | "success";
  text: string;
}

interface HearthState {
  view: View;
  system: SystemInfo | null;
  network: NetworkInfo | null;
  config: AppConfig | null;
  servers: Record<string, ServerSummary>;
  /** Порядок серверов в списке слева (id). */
  order: string[];
  consoles: Record<string, ConsoleLine[]>;
  install: Record<string, InstallProgress | undefined>;
  /** Ход пробного запуска (сервер из сборки лаунчера): последнее событие. */
  trial: Record<string, TrialEvent | undefined>;
  /** Когда сервер перешёл в «Работает» (для счётчика времени работы). */
  runningSince: Record<string, number>;
  toasts: Toast[];
  appSettingsOpen: boolean;
  /** Новая версия Hearth, если вышла. */
  update: AvailableUpdate | null;
  updateDialogOpen: boolean;
  /** Сервер, который уже создан в открытом мастере. */
  wizardServer: string | null;
  setWizardServer(id: string | null): void;
  /** Состояние playit.gg: подключение аккаунта, агент, адреса туннелей. */
  playit: PlayitStatus | null;
  /** Сервер, которому включим доступ для друзей, как только playit подключится. */
  pendingAccess: string | null;
  /** Серверы, для которых сейчас создаётся или удаляется адрес. */
  accessBusy: Record<string, boolean>;
  /** Сервер, для которого сейчас проверяется прямое подключение. */
  directTrying: Record<string, boolean>;
  /** Почему напрямую не получилось (показываем рядом с предложением playit). */
  directReason: Record<string, string>;
  /** Сейчас делается копия мира. */
  backupBusy: Record<string, boolean>;
  /** Растёт, когда список копий мог измениться: вкладка «Бэкапы» перечитывает его. */
  backupsRev: Record<string, number>;
  /** Замеры для графиков «Мониторинга» (загружаются при открытии вкладки). */
  history: Record<string, StatsSample[]>;
  loadHistory(id: string): Promise<void>;

  /**
   * «Включить доступ для друзей»: сначала напрямую (порт на роутере), если не
   * получилось — playit, при необходимости с подключением аккаунта в браузере.
   */
  connectFriendAccess(id: string, options?: { skipDirect?: boolean }): Promise<void>;
  /** Перейти с прямого подключения на playit (например, если друзья не могут зайти). */
  switchToPlayit(id: string): Promise<void>;
  enableFriendAccess(id: string): Promise<void>;
  disableFriendAccess(id: string): Promise<void>;
  cancelPlayitClaim(): Promise<void>;

  /** Проверка обновлений. `manual` — по кнопке: тогда сообщаем и об ошибке, и о том, что обновлений нет. */
  checkUpdates(manual?: boolean): Promise<void>;
  setUpdateDialogOpen(open: boolean): void;

  init(): Promise<void>;
  refreshServers(): Promise<void>;
  /** Переставить сервер: сохраняет новый порядок на диске. */
  reorderServers(ids: string[]): Promise<void>;
  /** Переименовать сервер. Возвращает false, если не получилось (ошибка уже показана). */
  renameServer(id: string, name: string): Promise<boolean>;
  loadConsole(id: string): Promise<void>;
  navigate(view: View): void;
  openServer(id: string, tab?: ServerTab): void;
  setConfig(config: AppConfig): void;
  setAppSettingsOpen(open: boolean): void;
  toast(kind: Toast["kind"], text: string): void;
  toastError(e: unknown): void;
  dismissToast(id: number): void;
  removeServer(id: string): void;
}

let initialized = false;
let toastSeq = 0;
let wizardRun = 0;
/** Перестановки сохраняются по очереди, а список обновляет только последняя. */
let reorderSeq = 0;
let reorderQueue: Promise<unknown> = Promise.resolve();

export const useHearth = create<HearthState>((set, get) => ({
  view: { kind: "loading" },
  system: null,
  network: null,
  config: null,
  servers: {},
  order: [],
  consoles: {},
  install: {},
  trial: {},
  runningSince: {},
  toasts: [],
  appSettingsOpen: false,
  update: null,
  updateDialogOpen: false,
  wizardServer: null,
  playit: null,
  pendingAccess: null,
  accessBusy: {},
  directTrying: {},
  directReason: {},
  backupBusy: {},
  backupsRev: {},
  history: {},

  async loadHistory(id) {
    try {
      const samples = await api.statsHistory(id);
      set((st) => ({ history: { ...st.history, [id]: samples } }));
    } catch (e) {
      console.warn("Не удалось загрузить историю статистики", e);
    }
  },

  async connectFriendAccess(id, options) {
    const meta = get().servers[id]?.meta;
    if (!options?.skipDirect && meta && !meta.playit && !meta.directAccess) {
      set((st) => ({ directTrying: { ...st.directTrying, [id]: true } }));
      try {
        const attempt = await api.tryDirectAccess(id);
        setMeta(attempt.meta);
        if (attempt.address) {
          get().toast("success", t.access.enabledDirect);
          return;
        }
        if (attempt.reason) set((st) => ({ directReason: { ...st.directReason, [id]: attempt.reason! } }));
      } catch (e) {
        get().toastError(e);
        return;
      } finally {
        set((st) => ({ directTrying: { ...st.directTrying, [id]: false } }));
      }
    }
    const playit = get().playit;
    if (playit?.linked) return get().enableFriendAccess(id);
    set({ pendingAccess: id });
    try {
      const url = await api.playitStartClaim();
      await openExternal(url);
    } catch (e) {
      set({ pendingAccess: null });
      get().toastError(e);
    }
  },

  async switchToPlayit(id) {
    await get().disableFriendAccess(id);
    if (!get().servers[id]?.meta.directAccess) await get().connectFriendAccess(id, { skipDirect: true });
  },

  async enableFriendAccess(id) {
    set((st) => ({ accessBusy: { ...st.accessBusy, [id]: true } }));
    try {
      const meta = await api.enableFriendAccess(id);
      setMeta(meta);
      get().toast("success", t.access.enabled);
    } catch (e) {
      get().toastError(e);
    } finally {
      set((st) => ({ accessBusy: { ...st.accessBusy, [id]: false } }));
    }
  },

  async disableFriendAccess(id) {
    set((st) => ({ accessBusy: { ...st.accessBusy, [id]: true } }));
    try {
      setMeta(await api.disableFriendAccess(id));
    } catch (e) {
      get().toastError(e);
    } finally {
      set((st) => ({ accessBusy: { ...st.accessBusy, [id]: false } }));
    }
  },

  async cancelPlayitClaim() {
    set({ pendingAccess: null });
    try {
      await api.playitCancelClaim();
    } catch (e) {
      get().toastError(e);
    }
  },

  async checkUpdates(manual = false) {
    try {
      const update = await api.checkUpdate();
      set({ update });
      if (manual && !update) get().toast("success", t.update.upToDate);
    } catch (e) {
      // Без интернета или до первого релиза проверка просто не удаётся: молчим.
      if (manual) get().toast("error", `${t.update.checkFailed}: ${errorMessage(e)}`);
      else console.warn("Проверка обновлений не удалась", e);
    }
  },

  setUpdateDialogOpen(open) {
    set({ updateDialogOpen: open });
  },

  async init() {
    if (initialized) return;
    initialized = true;
    await api.onEvent(handleEvent);
    void get().checkUpdates();
    setInterval(() => void get().checkUpdates(), UPDATE_CHECK_INTERVAL);
    try {
      const [system, network, config, list] = await Promise.all([
        api.systemInfo(),
        api.networkInfo(),
        api.getConfig(),
        api.listServers(),
      ]);
      const servers = Object.fromEntries(list.map((s) => [s.meta.id, s]));
      const runningSince: Record<string, number> = {};
      for (const s of list) if (s.status.state === "running") runningSince[s.meta.id] = Date.now();
      set({
        system,
        network,
        config,
        servers,
        order: list.map((s) => s.meta.id),
        runningSince,
        view: list.length > 0 ? { kind: "server", id: list[0].meta.id, tab: "overview" } : { kind: "welcome" },
      });
    } catch (e) {
      set({ view: { kind: "welcome" } });
      get().toastError(e);
    }
    // playit не обязателен для работы: без интернета просто покажем сохранённые адреса.
    api.playitStatus().then(
      (playit) => set({ playit }),
      (e) => console.warn("Не удалось получить состояние playit", e),
    );
  },

  async refreshServers() {
    const list = await api.listServers();
    set((st) => {
      const servers = Object.fromEntries(list.map((s) => [s.meta.id, mergeServer(st.servers[s.meta.id], s)]));
      // Открытого сервера больше нет (сменили папку серверов): показываем первый из новых.
      const gone = st.view.kind === "server" && !(st.view.id in servers);
      const view: View = !gone ? st.view : list.length ? { kind: "server", id: list[0].meta.id, tab: "overview" } : { kind: "welcome" };
      return { servers, order: list.map((s) => s.meta.id), view };
    });
  },

  async reorderServers(ids) {
    const previous = get().order;
    const seq = ++reorderSeq;
    set({ order: ids });
    const request = reorderQueue.then(() => api.reorderServers(ids));
    reorderQueue = request.catch(() => {});
    try {
      const list = await request;
      if (seq === reorderSeq) set({ order: list.map((s) => s.meta.id) });
    } catch (e) {
      if (seq === reorderSeq) set({ order: previous });
      get().toastError(e);
    }
  },

  async renameServer(id, name) {
    try {
      setMeta(await api.updateServer(id, { name: name.trim() }));
      return true;
    } catch (e) {
      get().toastError(e);
      return false;
    }
  },

  async loadConsole(id) {
    let snapshot: ConsoleLine[];
    try {
      snapshot = await api.console(id);
    } catch (e) {
      console.warn("Не удалось прочитать консоль", e);
      return;
    }
    set((st) => {
      // Живые строки, пришедшие, пока мы ждали снимок, тоже сохраняем.
      const last = snapshot.length ? snapshot[snapshot.length - 1].seq : -1;
      const live = (st.consoles[id] ?? []).filter((l) => l.seq > last);
      return { consoles: { ...st.consoles, [id]: [...snapshot, ...live].slice(-CONSOLE_LIMIT) } };
    });
  },

  navigate(view) {
    // Мастер уже создал сервер: «Новый сервер» начинает заново, а не показывает старый итог.
    if (view.kind === "wizard" && get().wizardServer) set({ view: { kind: "wizard", run: ++wizardRun } });
    else if (view.kind === "wizard" && get().view.kind === "wizard") return;
    else set({ view });
  },

  setWizardServer(id) {
    set({ wizardServer: id });
  },

  openServer(id, tab = "overview") {
    set({ view: { kind: "server", id, tab } });
  },

  setConfig(config) {
    set({ config });
  },

  setAppSettingsOpen(open) {
    set({ appSettingsOpen: open });
  },

  toast(kind, text) {
    const id = ++toastSeq;
    set((st) => ({ toasts: [...st.toasts, { id, kind, text }] }));
    setTimeout(() => get().dismissToast(id), kind === "error" ? 9000 : 3500);
  },

  toastError(e) {
    get().toast("error", errorMessage(e));
  },

  dismissToast(id) {
    set((st) => ({ toasts: st.toasts.filter((t) => t.id !== id) }));
  },

  removeServer(id) {
    set((st) => {
      const servers = { ...st.servers };
      delete servers[id];
      const order = st.order.filter((o) => o !== id);
      const remaining = order.filter((o) => o in servers);
      if (!remaining.length) remaining.push(...Object.keys(servers));
      // Удаление идёт несколько секунд: пользователь мог уже открыть другой экран.
      if (st.view.kind !== "server" || st.view.id !== id) return { servers, order };
      return {
        servers,
        order,
        view: remaining.length ? { kind: "server", id: remaining[0], tab: "overview" } : { kind: "welcome" },
      };
    });
  },
}));

/**
 * Свежие метаданные с диска, но статус, статистика и доступ — из событий: ответ
 * мог сформироваться раньше последнего события и прийти позже него.
 */
function mergeServer(existing: ServerSummary | undefined, fresh: ServerSummary): ServerSummary {
  if (!existing) return fresh;
  return { ...fresh, status: existing.status, stats: existing.stats, direct: existing.direct ?? fresh.direct };
}

function reloadServer(serverId: string) {
  void api.getServer(serverId).then(
    (s) => useHearth.setState((st) => ({ servers: { ...st.servers, [serverId]: mergeServer(st.servers[serverId], s) } })),
    () => {},
  );
}

/** Строки консоли копятся и попадают в состояние пачкой: сборка с модами пишет их тысячами. */
const CONSOLE_FLUSH_MS = 60;
let pendingLines: Record<string, ConsoleLine[]> = {};
let flushTimer: ReturnType<typeof setTimeout> | null = null;

function flushConsole() {
  flushTimer = null;
  const pending = pendingLines;
  pendingLines = {};
  useHearth.setState((st) => {
    const consoles = { ...st.consoles };
    for (const [id, added] of Object.entries(pending)) {
      const lines = consoles[id] ?? [];
      // Строка могла уже прийти в снимке консоли: второй раз не добавляем.
      const last = lines.length ? lines[lines.length - 1].seq : -1;
      const fresh = added.filter((l) => l.seq > last);
      if (fresh.length) consoles[id] = [...lines, ...fresh].slice(-CONSOLE_LIMIT);
    }
    return { consoles };
  });
}

function setStatus(serverId: string, status: ServerStatus) {
  useHearth.setState((st) => {
    const existing = st.servers[serverId];
    const runningSince = { ...st.runningSince };
    if (status.state === "running") runningSince[serverId] ??= Date.now();
    else delete runningSince[serverId];
    if (!existing) {
      // Новый сервер (только что создан): подтянем его метаданные.
      useHearth.getState().refreshServers().catch(() => {});
      return { runningSince };
    }
    // Статистика — только у работающего процесса: от прошлого запуска она не остаётся.
    const stats = status.state === "running" || status.state === "stopping" ? existing.stats : null;
    return { servers: { ...st.servers, [serverId]: { ...existing, status, stats } }, runningSince };
  });
  // При запуске ядро очищает консоль: берём свежий снимок вместо старых строк.
  if (status.state === "starting") void useHearth.getState().loadConsole(serverId);
  // После установки в метаданных появились jar, версия Java и т.п.
  if (status.state === "stopped" || status.state === "starting") reloadServer(serverId);
}

function handleEvent(event: Event) {
  switch (event.type) {
    case "console": {
      const { serverId, line } = event.data;
      (pendingLines[serverId] ??= []).push(line);
      flushTimer ??= setTimeout(flushConsole, CONSOLE_FLUSH_MS);
      break;
    }
    case "status":
      setStatus(event.data.serverId, event.data.status);
      break;
    case "install":
      useHearth.setState((st) => ({ install: { ...st.install, [event.data.serverId]: event.data.progress } }));
      break;
    case "trial":
      useHearth.setState((st) => ({ trial: { ...st.trial, [event.data.serverId]: event.data } }));
      break;
    case "playit":
      onPlayit(event.data);
      break;
    case "stats": {
      const { serverId, stats } = event.data;
      useHearth.setState((st) => {
        const existing = st.servers[serverId];
        if (!existing) return {};
        // Тот же замер, что ядро кладёт в историю: графики растут вживую.
        const sample: StatsSample = {
          at: Date.now(),
          heapUsedMb: stats.heapUsedMb,
          heapPeakMb: stats.heapPeakMb,
          cpuPercent: stats.cpuPercent,
          tps: stats.tps,
          online: stats.online.length,
        };
        const prev = st.history[serverId];
        const history = prev ? { ...st.history, [serverId]: [...prev, sample].slice(-HISTORY_LIMIT) } : st.history;
        return { servers: { ...st.servers, [serverId]: { ...existing, stats } }, history };
      });
      break;
    }
    case "backups": {
      const { serverId, inProgress } = event.data;
      useHearth.setState((st) => ({
        backupBusy: { ...st.backupBusy, [serverId]: inProgress },
        backupsRev: { ...st.backupsRev, [serverId]: (st.backupsRev[serverId] ?? 0) + 1 },
      }));
      break;
    }
    case "direct": {
      const { serverId, info } = event.data;
      useHearth.setState((st) => {
        const existing = st.servers[serverId];
        return existing ? { servers: { ...st.servers, [serverId]: { ...existing, direct: info } } } : {};
      });
      // Ядро могло само включить доступ (прямой или через playit): перечитываем сервер.
      if (info.state !== "opening") reloadServer(serverId);
      break;
    }
  }
}

function setMeta(meta: ServerSummary["meta"]) {
  useHearth.setState((st) => {
    const existing = st.servers[meta.id];
    return existing ? { servers: { ...st.servers, [meta.id]: { ...existing, meta } } } : {};
  });
}

function onPlayit(playit: PlayitStatus) {
  const { pendingAccess, enableFriendAccess, servers, refreshServers, playit: before } = useHearth.getState();
  useHearth.setState({ playit });
  // Аккаунт только что подключили: адрес нужен всем запущенным серверам, у которых напрямую не вышло.
  if (playit.linked && before && !before.linked) {
    for (const s of Object.values(servers)) {
      if (s.meta.id === pendingAccess || s.meta.playit || s.meta.directAccess) continue;
      if (s.status.state === "running" && s.direct?.state === "failed") void enableFriendAccess(s.meta.id);
    }
  }
  // Ядро само создаёт туннели запущенным серверам: если появился неизвестный туннель, перечитываем серверы.
  const known = new Set(Object.values(servers).map((s) => s.meta.playit?.tunnelId));
  if (playit.tunnels.some((tun) => !known.has(tun.id))) refreshServers().catch(() => {});
  if (!pendingAccess) return;
  if (playit.linked) {
    // Пользователь подтвердил подключение в браузере: сразу создаём адрес.
    useHearth.setState({ pendingAccess: null });
    void enableFriendAccess(pendingAccess);
  } else if (!playit.claimUrl) {
    // Подключение отменили или оно не удалось (ошибка видна на карточке).
    useHearth.setState({ pendingAccess: null });
  }
}

/** Сервер выбран в боковой панели. */
export function useCurrentServer(): ServerSummary | null {
  return useHearth((st) => (st.view.kind === "server" ? (st.servers[st.view.id] ?? null) : null));
}
