// Мастер «Из сборки Hearth Launcher»: выбор сборки, раскладка модов с ручной
// правкой, создание сервера и пробный запуск с уборкой мешающих модов.

import { useEffect, useMemo, useRef, useState } from "react";
import { AlertTriangle, ArrowRight, Check, FolderOpen, Info, Package, RotateCcw, Search, ShieldCheck, Terminal } from "lucide-react";

import type { LauncherInstance } from "../../bindings/LauncherInstance";
import type { ModSort } from "../../bindings/ModSort";
import type { Reason } from "../../bindings/Reason";
import type { SortedMod } from "../../bindings/SortedMod";
import type { TrialMod } from "../../bindings/TrialMod";
import type { TrialReason } from "../../bindings/TrialReason";
import type { TrialReport } from "../../bindings/TrialReport";
import { Button, Card, inputClass, ProgressBar, Spinner, Switch } from "../../components/ui";
import { t } from "../../i18n";
import { api, errorMessage } from "../../lib/api";
import { authPluginName, formatMb, formatSize, formatWhen, isModded, loaderName, skinPluginName } from "../../lib/format";
import { useHearth } from "../../lib/store";
import { AfterErrorButton, EulaCard, StepIcon, WizardError, type StepState, type WizardForm } from "./Wizard";

const tl = t.fromLauncher;

/** Ручная правка раскладки: файл → ставить ли на сервер. */
export type Overrides = Record<string, boolean>;

export function onServer(mod: SortedMod, overrides: Overrides): boolean {
  return overrides[mod.file] ?? mod.place !== "playerOnly";
}

function instanceTitle(i: LauncherInstance): string {
  return `${loaderName(i.loader)} ${i.gameVersion}${i.loaderVersion && isModded(i.loader) ? ` (${i.loaderVersion})` : ""}`;
}

// ── Шаг 1: выбор сборки ────────────────────────────────────────────────────

export function InstancePicker({
  instances,
  value,
  onChange,
}: {
  instances: LauncherInstance[] | null;
  value: string;
  onChange: (instance: LauncherInstance) => void;
}) {
  return (
    <section aria-label={tl.instance} className="flex flex-col gap-2.5">
      <h2 className="m-0 text-base font-semibold">{tl.instance}</h2>
      {!instances ? (
        <p className="m-0 flex items-center gap-3 text-muted">
          <Spinner className="!w-5 !h-5 !border-2" />
          {tl.loadingInstances}
        </p>
      ) : instances.length === 0 ? (
        <p className="m-0 text-muted">{tl.noInstances}</p>
      ) : (
        <div className="grid gap-2.5 grid-cols-[repeat(auto-fit,minmax(300px,1fr))]">
          {instances.map((inst) => {
            const active = inst.id === value;
            return (
              <button
                key={inst.id}
                type="button"
                aria-pressed={active}
                onClick={() => onChange(inst)}
                className={`flex items-start gap-3 p-3.5 px-4 rounded-xl text-left transition ${
                  active ? "border-2 border-accent bg-[#221a13]" : "border border-line bg-card hover:bg-[#211c18]"
                }`}
              >
                <Package size={22} className={`shrink-0 mt-0.5 ${active ? "text-accent" : "text-muted"}`} aria-hidden="true" />
                <span className="flex flex-col gap-1 min-w-0">
                  <span className="font-bold truncate">{inst.name}</span>
                  <span className={`text-[13px] ${active ? "text-soft" : "text-muted"}`}>{instanceTitle(inst)}</span>
                  <span className="text-xs text-muted">
                    {isModded(inst.loader) ? tl.modCount(inst.modCount) : tl.vanillaInstance}
                    {" · "}
                    {inst.lastPlayed ? tl.lastPlayed(formatWhen(new Date(inst.lastPlayed * 1000).toISOString())) : tl.neverPlayed}
                  </span>
                </span>
              </button>
            );
          })}
        </div>
      )}
    </section>
  );
}

// ── Шаг 2: раскладка модов ─────────────────────────────────────────────────

type Filter = "all" | "server" | "player" | "unsure" | "changed";

function reasonText(r: Reason): string {
  switch (r.kind) {
    case "modrinth":
      return tl.reasonModrinth;
    case "modFile":
      return tl.reasonModFile;
    case "knownClientMod":
      return tl.reasonKnownClient;
    case "requiredBy":
      return tl.reasonRequiredBy(r.title);
    case "needsClientMod":
      return tl.reasonNeedsClient(r.title);
    case "unknown":
      return tl.reasonUnknown;
  }
}

function placeText(mod: SortedMod, server: boolean): string {
  if (!server) return tl.placePlayerOnly;
  return mod.place === "serverOnly" ? tl.placeServerOnly : tl.placeEveryone;
}

/** Моды, которые Hearth сам ставит в пиратском режиме: если такой уже есть в сборке, свой не ставим. */
const SKIN_MOD = /skins?restorer/i;
const AUTH_MOD = /easyauth|authme/i;

function findMod(mods: SortedMod[], overrides: Overrides, re: RegExp): SortedMod | undefined {
  return mods.find((m) => onServer(m, overrides) && (re.test(m.title) || re.test(m.file) || m.modIds.some((id) => re.test(id))));
}

/** Есть ли в раскладке свой мод скинов / защиты ников. */
export function packHas(sort: ModSort | null, overrides: Overrides) {
  const mods = sort?.mods ?? [];
  return { skins: findMod(mods, overrides, SKIN_MOD), auth: findMod(mods, overrides, AUTH_MOD) };
}

export function ModsStep({
  instance,
  form,
  sort,
  setSort,
  overrides,
  setOverrides,
  onBack,
  onNext,
}: {
  instance: LauncherInstance;
  form: WizardForm;
  sort: ModSort | null;
  setSort: (s: ModSort | null) => void;
  overrides: Overrides;
  setOverrides: (f: (prev: Overrides) => Overrides) => void;
  onBack: () => void;
  onNext: () => void;
}) {
  const [error, setError] = useState<string | null>(null);
  const [reload, setReload] = useState(0);
  const [filter, setFilter] = useState<Filter>("all");
  const [query, setQuery] = useState("");

  useEffect(() => {
    if (sort) return;
    let cancelled = false;
    setError(null);
    api.sortLauncherMods(instance.id).then(
      (s) => !cancelled && setSortRef.current(s),
      (e) => !cancelled && setError(errorMessage(e)),
    );
    return () => {
      cancelled = true;
    };
  }, [instance.id, sort, reload]);

  // `setSort` создаётся заново при каждой отрисовке: в зависимостях он отменял бы запрос.
  const setSortRef = useRef(setSort);
  setSortRef.current = setSort;

  const counts = useMemo(() => {
    const mods = sort?.mods ?? [];
    const server = mods.filter((m) => onServer(m, overrides));
    return {
      all: mods.length,
      server: server.length,
      player: mods.length - server.length,
      unsure: mods.filter((m) => !m.sure && !(m.file in overrides)).length,
      changed: mods.filter((m) => m.file in overrides).length,
      bytes: server.reduce((sum, m) => sum + m.sizeBytes, 0),
    };
  }, [sort, overrides]);

  // Правок не осталось — и фильтра «Изменённые» больше нет.
  const activeFilter = filter === "changed" && counts.changed === 0 ? "all" : filter;

  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return (sort?.mods ?? []).filter((m) => {
      const server = onServer(m, overrides);
      if (activeFilter === "server" && !server) return false;
      if (activeFilter === "player" && server) return false;
      if (activeFilter === "unsure" && (m.sure || m.file in overrides)) return false;
      if (activeFilter === "changed" && !(m.file in overrides)) return false;
      return !q || m.title.toLowerCase().includes(q) || m.file.toLowerCase().includes(q);
    });
  }, [sort, overrides, activeFilter, query]);

  function toggle(mod: SortedMod, value: boolean) {
    setOverrides((prev) => {
      const next = { ...prev };
      // Совпало с предложением Hearth — это уже не правка.
      if (value === (mod.place !== "playerOnly")) delete next[mod.file];
      else next[mod.file] = value;
      return next;
    });
  }

  const has = packHas(sort, overrides);
  const filters: Array<{ value: Filter; label: string; count: number }> = [
    { value: "all", label: tl.filterAll, count: counts.all },
    { value: "server", label: tl.filterServer, count: counts.server },
    { value: "player", label: tl.filterPlayer, count: counts.player },
    { value: "unsure", label: tl.filterUnsure, count: counts.unsure },
    ...(counts.changed ? [{ value: "changed" as Filter, label: tl.filterChanged, count: counts.changed }] : []),
  ];

  if (!sort) {
    return (
      <>
        <Card label={tl.stepMods} className="flex flex-col gap-3 p-[18px] px-5">
          {error ? (
            <div role="alert" className="flex flex-wrap items-center gap-3 text-err">
              <span className="flex-1">
                <b>{tl.sortFailed}:</b> {error}
              </span>
              <Button size="sm" onClick={() => setReload((r) => r + 1)}>
                {t.actions.retry}
              </Button>
            </div>
          ) : (
            <>
              <p className="m-0 flex items-center gap-3 font-semibold">
                <Spinner />
                {tl.sorting}
              </p>
              <ProgressBar value={null} label={tl.sorting} />
              <p className="m-0 text-[13px] text-muted">{tl.sortingAbout}</p>
            </>
          )}
        </Card>
        <footer className="flex flex-wrap justify-between gap-2.5 pt-2 border-t border-line">
          <Button variant="ghost" onClick={onBack}>
            {t.actions.back}
          </Button>
        </footer>
      </>
    );
  }

  return (
    <>
      <Card label={tl.stepMods} className="flex flex-col gap-2 p-4 px-[18px]">
        <p className="m-0 font-semibold">
          {tl.summary(counts.server, counts.player)}{" "}
          <span className="font-normal text-muted">{formatSize(counts.bytes)}</span>
        </p>
        {counts.unsure > 0 && <p className="m-0 text-[13px] text-soft">{tl.summaryUnsure(counts.unsure)}</p>}
        {!sort.online && (
          <div className="flex flex-wrap gap-2 items-center text-[13px] text-warn">
            <AlertTriangle size={16} className="shrink-0" aria-hidden="true" />
            <span className="flex-1">{tl.offline}</span>
            <Button size="sm" onClick={() => setSort(null)}>
              {t.actions.retry}
            </Button>
          </div>
        )}
        {form.pirateMode && form.elySkins && has.skins && (
          <p className="m-0 flex gap-2 items-start text-[13px] text-soft">
            <Info size={16} className="shrink-0 mt-0.5 text-accent" aria-hidden="true" />
            {tl.skinsInPack(has.skins.title)}
          </p>
        )}
        {form.pirateMode && form.nickProtection && authPluginName(instance.loader) && has.auth && (
          <p className="m-0 flex gap-2 items-start text-[13px] text-soft">
            <Info size={16} className="shrink-0 mt-0.5 text-accent" aria-hidden="true" />
            {tl.authInPack(has.auth.title)}
          </p>
        )}
      </Card>

      <div className="flex flex-wrap items-center gap-2.5">
        <div role="group" aria-label={tl.filterAll} className="flex flex-wrap gap-1.5">
          {filters.map((f) => {
            const active = f.value === activeFilter;
            return (
              <button
                key={f.value}
                type="button"
                aria-pressed={active}
                onClick={() => setFilter(f.value)}
                className={`h-9 px-3 rounded-lg text-[13px] transition ${
                  active ? "bg-accent text-accent-ink font-bold" : "border border-line-strong text-ink hover:bg-hover"
                }`}
              >
                {f.label} <span className={active ? "" : "text-muted"}>{f.count}</span>
              </button>
            );
          })}
        </div>
        <label className="relative flex-[1_1_200px]">
          <Search size={16} className="absolute left-3 top-1/2 -translate-y-1/2 text-muted" aria-hidden="true" />
          <input
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder={tl.search}
            aria-label={tl.search}
            className={`${inputClass} !h-9 pl-9 text-[13px]`}
          />
        </label>
      </div>

      <Card label={tl.stepMods} className="flex flex-col max-h-[520px] overflow-y-auto">
        {shown.length === 0 && <p className="m-0 p-4 text-muted">{tl.nothingFound}</p>}
        {shown.map((mod) => {
          const server = onServer(mod, overrides);
          const changed = mod.file in overrides;
          return (
            <div key={mod.file} className="flex items-center gap-3 px-4 py-2.5 border-b border-line last:border-b-0">
              {mod.iconUrl ? (
                <img src={mod.iconUrl} alt="" className="w-8 h-8 rounded-md shrink-0 bg-chip" loading="lazy" />
              ) : (
                <span className="w-8 h-8 rounded-md shrink-0 bg-chip flex items-center justify-center text-muted">
                  <Package size={16} aria-hidden="true" />
                </span>
              )}
              <span className="flex-1 min-w-0 flex flex-col gap-0.5">
                <span className="flex flex-wrap items-center gap-x-2 gap-y-0.5">
                  <span className="font-semibold truncate">{mod.title}</span>
                  {changed ? (
                    <span className="text-[11px] font-semibold px-1.5 py-px rounded bg-accent-soft text-accent-text">{tl.changed}</span>
                  ) : (
                    !mod.sure && <span className="text-[11px] font-semibold px-1.5 py-px rounded bg-[#3a2f16] text-warn">{tl.unsure}</span>
                  )}
                </span>
                <span className="text-xs text-muted truncate" title={mod.file}>
                  {placeText(mod, server)}
                  {!changed && ` — ${reasonText(mod.reason)}`}
                </span>
              </span>
              <label className="flex items-center gap-2 text-[13px] text-soft shrink-0">
                <span className="hidden sm:inline">{tl.onServer}</span>
                <Switch checked={server} onChange={(v) => toggle(mod, v)} label={`${tl.onServer}: ${mod.title}`} />
              </label>
            </div>
          );
        })}
      </Card>

      <footer className="flex flex-wrap justify-between gap-2.5 pt-2 border-t border-line">
        <Button variant="ghost" onClick={onBack}>
          {t.actions.back}
        </Button>
        <span className="flex flex-wrap gap-2.5">
          {counts.changed > 0 && (
            <Button variant="ghost" onClick={() => setOverrides(() => ({}))}>
              <RotateCcw size={16} aria-hidden="true" />
              {tl.resetChanges}
            </Button>
          )}
          <Button variant="primary" onClick={onNext}>
            {t.actions.next}
            <ArrowRight size={16} strokeWidth={2.2} aria-hidden="true" />
          </Button>
        </span>
      </footer>
    </>
  );
}

// ── Шаг 3: создание и пробный запуск ───────────────────────────────────────

function trialReasonText(r: TrialReason): string {
  const tr = tl.trialReason;
  switch (r.kind) {
    case "clientOnly":
      return tr.clientOnly;
    case "missingDependency":
      return tr.missingDependency(r.dependency);
    case "incompatible":
      return tr.incompatible(r.dependency);
    case "failedToLoad":
      return tr.failedToLoad;
    case "mixinFailed":
      return tr.mixinFailed;
    case "crashed":
      return tr.crashed;
    case "neededBy":
      return tr.neededBy(r.title);
  }
}

export function LauncherInstallStep({
  instance,
  form,
  sort,
  overrides,
  createdId,
  setCreatedId,
  onBack,
}: {
  instance: LauncherInstance;
  form: WizardForm;
  sort: ModSort;
  overrides: Overrides;
  createdId: string | null;
  setCreatedId: (id: string) => void;
  /** `stale` — создать сервер не вышло, список модов сборки надо перечитать. */
  onBack: (stale: boolean) => void;
}) {
  const closeToTray = useHearth((s) => s.config?.closeToTray ?? false);
  const [accepted, setAccepted] = useState(false);
  const [working, setWorking] = useState(false);
  const [copying, setCopying] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [report, setReport] = useState<TrialReport | null>(null);
  const server = useHearth((s) => (createdId ? s.servers[createdId] : undefined));
  const progress = useHearth((s) => (createdId ? s.install[createdId] : undefined));
  const trial = useHearth((s) => (createdId ? s.trial[createdId] : undefined));
  const refreshServers = useHearth((s) => s.refreshServers);
  const openServer = useHearth((s) => s.openServer);
  const lastActive = useRef(0);
  // Строки «Убран/Добавлен…» прошлых попыток: показываем под шагом, пока идёт проверка.
  const [changes, setChanges] = useState<string[]>([]);
  const lastTrialMessage = useRef<string | null>(null);

  useEffect(() => {
    if (!trial || trial.message === lastTrialMessage.current) return;
    lastTrialMessage.current = trial.message;
    if (!trial.message.startsWith("Пробный запуск") && trial.message !== "Сервер запустился") {
      setChanges((c) => [...c, ...trial.message.split("\n")]);
    }
  }, [trial]);

  const serverMods = useMemo(() => sort.mods.filter((m) => onServer(m, overrides)).map((m) => m.file), [sort, overrides]);
  const has = packHas(sort, overrides);

  const inFlight = useRef(false);
  async function begin() {
    // Не `working`: второй щелчок может прийти раньше, чем состояние обновится.
    if (inFlight.current) return;
    inFlight.current = true;
    setWorking(true);
    setError(null);
    setReport(null);
    setChanges([]);
    try {
      let id = createdId;
      if (!id) {
        setCopying(true);
        const meta = await api.createServerFromInstance({
          instanceId: instance.id,
          serverMods,
          name: form.name.trim(),
          memoryMb: form.memoryMb,
          port: form.port,
          gameMode: form.gameMode,
          difficulty: form.difficulty,
          maxPlayers: form.maxPlayers,
          seed: form.seed.trim() || null,
          eulaAccepted: true,
          pirateMode: form.pirateMode,
          nickProtection: form.pirateMode && form.nickProtection && authPluginName(instance.loader) !== null && !has.auth,
          elySkins: form.pirateMode && form.elySkins && skinPluginName(instance.loader) !== null && !has.skins,
        });
        id = meta.id;
        setCreatedId(id);
        setCopying(false);
        await refreshServers();
      }
      setReport(await api.trialRun(id));
    } catch (e) {
      setError(errorMessage(e));
    } finally {
      setCopying(false);
      inFlight.current = false;
      setWorking(false);
    }
  }

  const state = server?.status.state;
  const started = createdId !== null || copying;

  const steps = useMemo(() => {
    // 0 — копирование, 1–3 — установка, 4 — пробный запуск, 5 — всё готово.
    const order = { resolving: 1, java: 2, server: 3, done: 4, failed: -1 } as const;
    let current = -1;
    if (copying) current = 0;
    else if (createdId) current = 1;
    if (progress) current = order[progress.stage];
    if (progress?.stage === "failed") current = lastActive.current;
    if (createdId && state !== "installing" && progress?.stage !== "failed" && trial) current = 4;
    if (report) current = report.ok ? 5 : 4;
    if (current >= 0) lastActive.current = current;
    const failed = error !== null || (report !== null && !report.ok);
    const status = (i: number): StepState => {
      if (failed && i === Math.max(current, 0)) return "failed";
      if (current > i) return "done";
      if (current === i) return working ? "active" : "pending";
      return "pending";
    };
    const bytes =
      progress && progress.downloaded !== null
        ? {
            pct: progress.total ? (progress.downloaded / progress.total) * 100 : null,
            text: progress.total ? `${formatMb(progress.downloaded)} из ${formatMb(progress.total)}` : formatMb(progress.downloaded),
          }
        : null;
    return [
      { title: tl.copyStep(serverMods.length), state: status(0) },
      { title: t.wizard.stepResolve(instanceTitle(instance)), state: status(1) },
      { title: progress?.stage === "java" ? progress.message : t.wizard.stepJava, about: t.wizard.stepJavaAbout, state: status(2), bytes: progress?.stage === "java" ? bytes : null },
      { title: progress?.stage === "server" ? progress.message : t.wizard.stepCore, state: status(3), bytes: progress?.stage === "server" ? bytes : null },
      {
        title: trial && trial.attempt > 1 ? tl.trialAttempt(trial.attempt, trial.maxAttempts) : tl.trialStep,
        about: tl.trialAbout,
        state: status(4),
        lines: changes,
      },
    ];
  }, [copying, createdId, progress, state, trial, report, error, working, serverMods.length, instance, changes]);

  const done = report?.ok === true;
  const finished = report !== null;

  return (
    <>
      <EulaCard accepted={accepted} setAccepted={setAccepted} started={started} />

      {started && (
        <Card label={t.wizard.install} className="flex flex-col gap-1 p-[18px] px-5">
          <h2 className="m-0 mb-2.5 text-base font-semibold">{t.wizard.install}</h2>
          {steps.map((s, i) => (
            <div key={i} className={`flex items-start gap-3.5 py-2.5 ${s.state === "pending" ? "text-faint" : ""}`}>
              <StepIcon state={s.state} />
              <span className="flex-1 flex flex-col gap-2 pt-0.5 min-w-0">
                <span className="flex flex-wrap justify-between gap-2">
                  <span className="font-semibold">{s.title}</span>
                  {s.bytes && <span className="text-[13px] text-soft">{s.bytes.text}</span>}
                </span>
                {s.state === "active" && s.bytes && <ProgressBar value={s.bytes.pct} label={s.title} />}
                {s.state === "active" && s.about && <span className="text-[13px] text-muted">{s.about}</span>}
                {s.lines && s.lines.length > 0 && !finished && (
                  <ul className="m-0 pl-4 text-[13px] text-soft flex flex-col gap-0.5">
                    {s.lines.map((l, j) => (
                      <li key={j}>{l}</li>
                    ))}
                  </ul>
                )}
              </span>
            </div>
          ))}
        </Card>
      )}
      {error && <WizardError text={error} />}

      {started && !finished && !error && (
        <>
          <div className="flex gap-3 items-start px-4 py-3 rounded-xl bg-accent-soft text-accent-text">
            <ShieldCheck size={20} className="shrink-0 mt-0.5" aria-hidden="true" />
            <span className="flex flex-col gap-1">
              <b>{t.wizard.firewallTitle}</b>
              <span className="text-soft">{t.wizard.firewallText}</span>
            </span>
          </div>
          {closeToTray && (
            <p className="m-0 flex gap-2.5 items-start text-muted text-[13px]">
              <Info size={18} className="shrink-0" aria-hidden="true" />
              {t.wizard.trayHint}
            </p>
          )}
        </>
      )}

      {report && createdId && <TrialResult report={report} serverId={createdId} />}

      <footer className="flex flex-wrap justify-between gap-2.5 pt-2 border-t border-line">
        <Button variant="ghost" onClick={() => onBack(error !== null)} disabled={started}>
          {t.actions.back}
        </Button>
        <span className="flex flex-wrap gap-2.5">
          {createdId && error && <AfterErrorButton serverId={createdId} console={false} />}
          {createdId && finished && !done && (
            <Button onClick={() => openServer(createdId, "console")}>
              <Terminal size={16} aria-hidden="true" />
              {tl.openConsole}
            </Button>
          )}
          {done && createdId ? (
            <Button variant="primary" onClick={() => openServer(createdId)}>
              {t.wizard.openServer}
              <ArrowRight size={16} strokeWidth={2.2} aria-hidden="true" />
            </Button>
          ) : error || finished ? (
            <Button variant="primary" onClick={begin} disabled={working || (!createdId && !accepted)}>
              {error && !createdId ? t.actions.retry : tl.tryAgain}
            </Button>
          ) : (
            <Button variant="primary" onClick={begin} disabled={!accepted || started}>
              {tl.createAndTry}
            </Button>
          )}
        </span>
      </footer>
    </>
  );
}

function TrialResult({ report, serverId }: { report: TrialReport; serverId: string }) {
  const tone = report.ok ? "bg-ok-bg text-ok-text" : report.cancelled ? "bg-raised text-ink" : "bg-err-bg text-err";
  const title = report.ok ? tl.resultOk : report.cancelled ? tl.resultCancelled : tl.resultFailed;
  return (
    <Card label={title} className="flex flex-col gap-3 p-[18px] px-5">
      <div className={`flex items-start gap-3 p-3.5 rounded-xl font-semibold ${tone}`}>
        {report.ok ? (
          <Check size={20} strokeWidth={2.6} className="shrink-0" aria-hidden="true" />
        ) : (
          <AlertTriangle size={20} className="shrink-0" aria-hidden="true" />
        )}
        <span className="flex flex-col gap-1">
          {title}
          <span className="font-normal text-[13px] opacity-90 selectable">
            {report.problem && `${report.problem}. `}
            {tl.resultAttempts(report.attempts)}
          </span>
        </span>
      </div>
      {report.removed.length > 0 && (
        <ModList title={tl.removed} about={tl.removedAbout} mods={report.removed} />
      )}
      {report.added.length > 0 && <ModList title={tl.added} mods={report.added} />}
      {report.removed.length > 0 && (
        <Button size="sm" className="w-fit" onClick={() => void api.openFolder(serverId)}>
          <FolderOpen size={15} aria-hidden="true" />
          {tl.openFolder}
        </Button>
      )}
    </Card>
  );
}

function ModList({ title, about, mods }: { title: string; about?: string; mods: TrialMod[] }) {
  return (
    <div className="flex flex-col gap-1.5">
      <h3 className="m-0 text-[15px] font-semibold">{title}</h3>
      {about && <p className="m-0 text-[13px] text-muted">{about}</p>}
      <ul className="m-0 p-0 list-none flex flex-col gap-1">
        {mods.map((m) => (
          <li key={m.file} className="flex flex-col px-3 py-2 rounded-lg bg-raised">
            <span className="font-semibold">{m.title}</span>
            <span className="text-[13px] text-soft">
              {trialReasonText(m.reason)}
              {!m.sure && <span className="text-warn"> — {tl.removedGuess}</span>}
            </span>
          </li>
        ))}
      </ul>
    </div>
  );
}
