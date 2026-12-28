// Сервер сделан из сборки Hearth Launcher: совпадают ли моды. Если обновить их
// только с одной стороны, игра не пустит на сервер. Здесь видно, что разошлось,
// и одной кнопкой моды сервера становятся как в сборке.

import { useCallback, useEffect, useRef, useState } from "react";
import { AlertTriangle, CheckCircle2, RefreshCw } from "lucide-react";

import type { InstalledMod } from "../../bindings/InstalledMod";
import type { PackDiff } from "../../bindings/PackDiff";
import type { ServerSummary } from "../../bindings/ServerSummary";
import { Button, Card, Dialog, Spinner, Switch } from "../../components/ui";
import { t } from "../../i18n";
import { api } from "../../lib/api";
import { isActive } from "../../lib/format";
import { useHearth } from "../../lib/store";

const ts = t.packSync;

/** Разница со сборкой. `null` — сервер не из сборки, её больше нет или ещё не проверили. */
export function usePackDiff(server: ServerSummary, key = ""): { diff: PackDiff | null; reload: () => void } {
  const { id, launcherInstance, gameVersion, loaderVersion } = server.meta;
  const [diff, setDiff] = useState<PackDiff | null>(null);
  const request = useRef(0);

  const reload = useCallback(() => {
    if (!launcherInstance) return;
    const current = ++request.current;
    api.packDiff(id).then(
      (d) => current === request.current && setDiff(d),
      (e) => console.warn("Не удалось сверить моды со сборкой", e),
    );
  }, [id, launcherInstance]);

  useEffect(() => {
    reload();
    // Моды могли обновить в лаунчере, пока окно Hearth было не в фокусе.
    window.addEventListener("focus", reload);
    return () => {
      request.current++;
      window.removeEventListener("focus", reload);
    };
  }, [reload, key, gameVersion, loaderVersion]);

  return { diff, reload };
}

export function differs(diff: PackDiff): boolean {
  return diff.otherGame !== null || diff.changed.length + diff.added.length + diff.removed.length > 0;
}

/** Строка на «Обзоре»: моды разошлись, вот где исправить. */
export function PackSyncBanner({ server }: { server: ServerSummary }) {
  const openServer = useHearth((s) => s.openServer);
  const { diff } = usePackDiff(server);
  if (!diff || !differs(diff)) return null;
  return (
    <div role="status" className="flex items-center gap-2.5 px-4 py-3 rounded-xl bg-warn-bg text-warn">
      <AlertTriangle size={18} className="shrink-0" aria-hidden="true" />
      <span className="flex-1">
        {diff.otherGame ? ts.otherGame(diff.instance, diff.otherGame) : ts.banner(diff.instance)}{" "}
        <button type="button" onClick={() => openServer(server.meta.id, "mods")} className="underline font-semibold">
          {ts.open}
        </button>
      </span>
    </div>
  );
}

export function PackSyncCard({
  server,
  diff,
  mods,
  disabled,
  onSynced,
}: {
  server: ServerSummary;
  diff: PackDiff;
  mods: InstalledMod[];
  disabled: boolean;
  onSynced: () => void;
}) {
  const { meta, status } = server;
  const toast = useHearth((s) => s.toast);
  const toastError = useHearth((s) => s.toastError);
  const refreshServers = useHearth((s) => s.refreshServers);
  const [ask, setAsk] = useState(false);
  const [removeMissing, setRemoveMissing] = useState(false);
  const [working, setWorking] = useState(false);
  const active = isActive(status);

  // Поставлены только на сервер, а без них игроки не зайдут.
  const lonely = mods.filter((m) => m.clientSide === "required" && diff.onlyServer.includes(m.file)).map((m) => m.title);
  const total = diff.changed.length + diff.added.length + diff.removed.length;
  const canSync = !diff.otherGame && (total > 0 || diff.loaderVersion !== null);
  const newer = diff.changed.filter((c) => c.serverNewer).length;

  async function sync() {
    setAsk(false);
    setWorking(true);
    try {
      const r = await api.syncWithPack(meta.id, removeMissing);
      toast("success", ts.done(r.updated, r.added, r.removed));
    } catch (e) {
      toastError(e);
    } finally {
      setWorking(false);
      await refreshServers().catch(() => {});
      onSynced();
    }
  }

  if (!working && !differs(diff) && !canSync && lonely.length === 0) {
    return (
      <p className="m-0 flex items-center gap-2 text-[13px] text-ok-text">
        <CheckCircle2 size={16} className="shrink-0" aria-hidden="true" />
        {ts.same(diff.instance)}
      </p>
    );
  }

  return (
    <Card label={ts.title} className="px-5 py-4 flex flex-col gap-3">
      <div className="flex flex-wrap items-center gap-3">
        <h2 className="m-0 flex-[1_1_260px] text-base font-semibold">{ts.title}</h2>
        {canSync && (
          <Button size="sm" variant="primary" className="!h-10" disabled={active || disabled || working} onClick={() => setAsk(true)}>
            {working ? <Spinner className="!w-4 !h-4 !border-2" /> : <RefreshCw size={15} aria-hidden="true" />}
            {working ? ts.working : ts.button}
          </Button>
        )}
      </div>
      {diff.otherGame ? (
        <p className="m-0 text-warn">{ts.otherGame(diff.instance, diff.otherGame)}</p>
      ) : (
        <>
          {total > 0 && <p className="m-0 text-warn">{ts.summary(diff.instance, diff.changed.length, diff.added.length, diff.removed.length)}</p>}
          {total === 0 && diff.loaderVersion && <p className="m-0 text-soft">{ts.loader(diff.loaderVersion)}</p>}
        </>
      )}
      {lonely.length > 0 && <p className="m-0 text-[13px] text-warn">{ts.lonely(lonely)}</p>}
      {canSync && active && <p className="m-0 text-[13px] text-muted">{ts.stopFirst}</p>}

      <Dialog
        open={ask}
        onClose={() => setAsk(false)}
        wide
        title={ts.askTitle(diff.instance)}
        footer={
          <>
            <Button variant="ghost" onClick={() => setAsk(false)}>
              {t.actions.cancel}
            </Button>
            <Button variant="primary" onClick={() => void sync()}>
              {ts.button}
            </Button>
          </>
        }
      >
        <p className="m-0">{ts.askText}</p>
        {newer > 0 && <p className="m-0 text-warn">{ts.newer(newer)}</p>}
        <ul className="m-0 p-0 list-none flex flex-col gap-1.5 max-h-[260px] overflow-y-auto text-[13px]">
          {diff.loaderVersion && <li>{ts.loader(diff.loaderVersion)}</li>}
          {diff.changed.map((c) => (
            <li key={c.serverFile} className="flex flex-wrap items-baseline gap-x-2">
              <span className="font-semibold text-ink">{c.title}</span>
              <span className={`font-mono text-[12px] ${c.serverNewer ? "text-warn" : "text-muted"}`}>
                {c.serverVersion ?? c.serverFile} → {c.instanceVersion ?? c.instanceFile}
              </span>
            </li>
          ))}
          {diff.added.map((m) => (
            <li key={m.file} className="flex flex-wrap items-baseline gap-x-2">
              <span className="font-semibold text-ink">{m.title}</span>
              <span className="text-ok-text">{ts.willAdd}</span>
            </li>
          ))}
          {diff.removed.map((m) => (
            <li key={m.file} className="flex flex-wrap items-baseline gap-x-2">
              <span className="font-semibold text-ink">{m.title}</span>
              <span className="text-warn">{ts.notInPack}</span>
            </li>
          ))}
        </ul>
        {diff.removed.length > 0 && (
          <div className="flex items-center gap-3">
            <span className="flex-1 flex flex-col gap-0.5">
              <span className="font-semibold text-ink">{ts.removeMissing}</span>
              <span className="text-[13px] text-muted">{ts.removeMissingHint}</span>
            </span>
            <Switch checked={removeMissing} onChange={setRemoveMissing} label={ts.removeMissing} />
          </div>
        )}
      </Dialog>
    </Card>
  );
}
