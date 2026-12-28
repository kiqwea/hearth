import { useEffect, useRef, useState, type KeyboardEvent, type PointerEvent as ReactPointerEvent, type ReactNode } from "react";
import { ArrowDown, ArrowUp, CircleArrowUp, Flame, Pencil, Plus, Settings } from "lucide-react";

import type { ServerSummary } from "../bindings/ServerSummary";
import { t } from "../i18n";
import { avatarColors, initial, loaderName, statusText, statusTone } from "../lib/format";
import { useHearth } from "../lib/store";
import { RenameInput, StatusDot } from "./ui";

/** Насколько надо сдвинуть мышь, чтобы нажатие стало перетаскиванием. */
const DRAG_THRESHOLD = 5;

/** Серверы в выбранном порядке; новые, которых ещё нет в порядке, — в конце по дате создания. */
function ordered(servers: Record<string, ServerSummary>, order: string[]): ServerSummary[] {
  const known = order.filter((id) => id in servers).map((id) => servers[id]);
  const rest = Object.values(servers)
    .filter((s) => !order.includes(s.meta.id))
    .sort((a, b) => a.meta.createdAt.localeCompare(b.meta.createdAt));
  return [...known, ...rest];
}

function moved(ids: string[], id: string, to: number): string[] {
  const rest = ids.filter((x) => x !== id);
  rest.splice(Math.max(0, Math.min(to, rest.length)), 0, id);
  return rest;
}

export function Sidebar() {
  const servers = useHearth((s) => s.servers);
  const order = useHearth((s) => s.order);
  const view = useHearth((s) => s.view);
  const openServer = useHearth((s) => s.openServer);
  const navigate = useHearth((s) => s.navigate);
  const install = useHearth((s) => s.install);
  const openSettings = useHearth((s) => s.setAppSettingsOpen);
  const update = useHearth((s) => s.update);
  const openUpdate = useHearth((s) => s.setUpdateDialogOpen);
  const reorderServers = useHearth((s) => s.reorderServers);
  const renameServer = useHearth((s) => s.renameServer);

  const list = ordered(servers, order);
  const ids = list.map((s) => s.meta.id);
  const selectedId = view.kind === "server" ? view.id : null;

  const [renaming, setRenaming] = useState<string | null>(null);
  const [menu, setMenu] = useState<{ id: string; x: number; y: number } | null>(null);
  // Перетаскивание: какой сервер тащим и куда вставим (индекс среди остальных).
  const [drag, setDrag] = useState<{ id: string; to: number } | null>(null);
  const itemRefs = useRef(new Map<string, HTMLElement>());
  const press = useRef<{ id: string; y: number; dragging: boolean } | null>(null);
  const suppressClick = useRef(false);

  const move = (id: string, delta: number) => {
    const from = ids.indexOf(id);
    const to = from + delta;
    if (from < 0 || to < 0 || to >= ids.length) return;
    void reorderServers(moved(ids, id, to));
  };

  // Куда встанет сервер: считаем по середине строк остальных серверов.
  const insertionIndex = (id: string, y: number) => {
    let index = 0;
    for (const other of ids) {
      if (other === id) continue;
      const rect = itemRefs.current.get(other)?.getBoundingClientRect();
      if (rect && y > rect.top + rect.height / 2) index++;
    }
    return index;
  };

  useEffect(() => {
    const onMove = (e: PointerEvent) => {
      const p = press.current;
      if (!p) return;
      if (!p.dragging && Math.abs(e.clientY - p.y) < DRAG_THRESHOLD) return;
      p.dragging = true;
      setDrag({ id: p.id, to: insertionIndex(p.id, e.clientY) });
    };
    const onUp = (e: PointerEvent) => {
      const p = press.current;
      press.current = null;
      if (!p?.dragging) return;
      // Щелчок после перетаскивания (если отпустили на том же сервере) не открывает сервер.
      // Если щелчка не будет (отпустили на другом), флаг снимется сам.
      suppressClick.current = true;
      setTimeout(() => (suppressClick.current = false), 0);
      setDrag(null);
      const to = insertionIndex(p.id, e.clientY);
      const next = moved(ids, p.id, to);
      if (next.join() !== ids.join()) void reorderServers(next);
    };
    // Жест отменён (например, список стали прокручивать пальцем): это не «отпустили».
    const onCancel = () => {
      press.current = null;
      setDrag(null);
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onCancel);
    return () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
    };
  });

  useEffect(() => {
    if (!menu) return;
    const close = () => setMenu(null);
    const onKey = (e: globalThis.KeyboardEvent) => e.key === "Escape" && close();
    window.addEventListener("pointerdown", close);
    window.addEventListener("keydown", onKey);
    window.addEventListener("blur", close);
    return () => {
      window.removeEventListener("pointerdown", close);
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("blur", close);
    };
  }, [menu]);

  const onPointerDown = (e: ReactPointerEvent, id: string) => {
    if (e.button !== 0 || renaming === id || ids.length < 2) return;
    press.current = { id, y: e.clientY, dragging: false };
  };

  const onKeyDown = (e: KeyboardEvent, id: string) => {
    if (e.key === "F2") {
      e.preventDefault();
      setRenaming(id);
    } else if (e.altKey && (e.key === "ArrowUp" || e.key === "ArrowDown")) {
      e.preventDefault();
      move(id, e.key === "ArrowUp" ? -1 : 1);
    }
  };

  const menuIndex = menu ? ids.indexOf(menu.id) : -1;

  return (
    <aside className="w-[264px] shrink-0 bg-side border-r border-line px-3.5 py-5 flex flex-col gap-[18px] overflow-y-auto">
      <div className="flex items-center gap-2.5 px-2">
        <Flame size={26} strokeWidth={1.8} className="text-accent" aria-hidden="true" />
        <span className="text-xl font-bold tracking-tight">{t.app.name}</span>
      </div>

      <nav aria-label={t.app.servers} className={`flex flex-col gap-1 ${drag ? "select-none cursor-grabbing" : ""}`}>
        {list.length > 0 && (
          <div className="text-xs font-semibold text-muted uppercase tracking-[0.06em] px-2 pb-1.5">{t.app.servers}</div>
        )}
        {list.map(({ meta, status }) => {
          const selected = meta.id === selectedId;
          const colors = avatarColors(meta.id);
          const progress = install[meta.id];
          let subtitle = `${loaderName(meta.loader)} ${meta.gameVersion} · ${statusText(status).toLowerCase()}`;
          if (status.state === "installing" && progress?.total && progress.downloaded !== null) {
            subtitle = `${t.status.installing} · ${Math.round((progress.downloaded / progress.total) * 100)} %`;
          }
          const dragged = drag?.id === meta.id;
          const others = ids.filter((x) => x !== drag?.id);
          const lineBefore = drag && !dragged && others.indexOf(meta.id) === drag.to;
          const lineAfter = drag && !dragged && drag.to === others.length && others[others.length - 1] === meta.id;
          return (
            <div
              key={meta.id}
              ref={(el) => {
                if (el) itemRefs.current.set(meta.id, el);
                else itemRefs.current.delete(meta.id);
              }}
              className="relative"
            >
              {lineBefore && <DropLine className="-top-[3px]" />}
              <button
                type="button"
                aria-current={selected ? "page" : undefined}
                title={ids.length > 1 ? t.app.reorderHint : undefined}
                onPointerDown={(e) => onPointerDown(e, meta.id)}
                onClick={() => {
                  if (suppressClick.current) {
                    suppressClick.current = false;
                    return;
                  }
                  if (renaming !== meta.id) openServer(meta.id);
                }}
                onDoubleClick={(e) => {
                  if ((e.target as HTMLElement).closest("[data-server-name]")) setRenaming(meta.id);
                }}
                onContextMenu={(e) => {
                  // В поле переименования — обычное меню «Вставить».
                  if (renaming === meta.id) return;
                  e.preventDefault();
                  setMenu({ id: meta.id, x: e.clientX, y: e.clientY });
                }}
                onKeyDown={(e) => onKeyDown(e, meta.id)}
                className={`w-full flex items-center gap-3 p-2.5 rounded-[10px] text-left transition ${
                  selected ? "bg-hover" : "hover:bg-[#211c18]"
                } ${dragged ? "opacity-50 ring-1 ring-accent" : ""}`}
              >
                <span
                  className="w-9 h-9 rounded-[9px] flex items-center justify-center font-bold shrink-0"
                  style={{ background: colors.bg, color: colors.fg }}
                >
                  {initial(meta.name)}
                </span>
                <span className="flex flex-col gap-0.5 min-w-0 flex-1">
                  {renaming === meta.id ? (
                    <RenameInput
                      value={meta.name}
                      label={t.app.renameField}
                      className="h-7 font-semibold w-full"
                      onSave={async (name) => {
                        const ok = await renameServer(meta.id, name);
                        if (ok) setRenaming(null);
                        return ok;
                      }}
                      onCancel={() => setRenaming(null)}
                    />
                  ) : (
                    <span data-server-name className="font-semibold leading-snug line-clamp-2 break-words" title={meta.name}>
                      {meta.name}
                    </span>
                  )}
                  <span className={`text-xs truncate ${status.state === "installing" ? "text-link" : "text-muted"}`}>{subtitle}</span>
                </span>
                <StatusDot tone={statusTone(status)} />
              </button>
              {lineAfter && <DropLine className="-bottom-[3px]" />}
            </div>
          );
        })}
      </nav>

      {menu && (
        <div
          role="menu"
          aria-label={t.app.serverMenu(servers[menu.id]?.meta.name ?? "")}
          onPointerDown={(e) => e.stopPropagation()}
          className="fixed z-50 min-w-[250px] py-1.5 bg-card border border-line-strong rounded-[10px] shadow-xl"
          style={{ left: Math.min(menu.x, window.innerWidth - 266), top: Math.min(menu.y, window.innerHeight - 140) }}
        >
          <MenuItem
            autoFocus
            icon={<Pencil size={16} />}
            label={t.app.rename}
            hint="F2"
            onClick={() => {
              setRenaming(menu.id);
              setMenu(null);
            }}
          />
          <MenuItem
            icon={<ArrowUp size={16} />}
            label={t.app.moveUp}
            hint="Alt+↑"
            disabled={menuIndex <= 0}
            onClick={() => {
              move(menu.id, -1);
              setMenu(null);
            }}
          />
          <MenuItem
            icon={<ArrowDown size={16} />}
            label={t.app.moveDown}
            hint="Alt+↓"
            disabled={menuIndex < 0 || menuIndex >= ids.length - 1}
            onClick={() => {
              move(menu.id, 1);
              setMenu(null);
            }}
          />
        </div>
      )}

      <div className="mt-auto flex flex-col gap-2">
        {update && (
          <button
            type="button"
            onClick={() => openUpdate(true)}
            className="flex items-center gap-2.5 p-2.5 rounded-[10px] bg-ok-bg text-ok-text text-left hover:brightness-110 transition"
          >
            <CircleArrowUp size={20} className="shrink-0" aria-hidden="true" />
            <span className="flex flex-col min-w-0">
              <span className="text-[13px] font-semibold">{t.update.available(update.version)}</span>
              <span className="text-xs underline">{t.update.button}</span>
            </span>
          </button>
        )}
        <button
          type="button"
          onClick={() => navigate({ kind: "wizard" })}
          className={`flex items-center justify-center gap-2 h-11 rounded-[10px] font-bold transition ${
            view.kind === "wizard"
              ? "border-2 border-accent bg-accent-soft text-accent-text"
              : "bg-accent text-accent-ink hover:brightness-110"
          }`}
        >
          <Plus size={18} strokeWidth={2.2} aria-hidden="true" />
          {t.app.newServer}
        </button>
        <button
          type="button"
          onClick={() => openSettings(true)}
          className="flex items-center gap-2.5 h-11 px-3 rounded-[10px] text-muted hover:text-ink hover:bg-[#211c18] transition"
        >
          <Settings size={18} strokeWidth={1.8} aria-hidden="true" />
          {t.app.appSettings}
        </button>
      </div>
    </aside>
  );
}

function DropLine({ className }: { className: string }) {
  return <div aria-hidden="true" className={`absolute left-1 right-1 h-[3px] rounded-full bg-accent pointer-events-none ${className}`} />;
}

function MenuItem({
  icon,
  label,
  hint,
  disabled,
  autoFocus,
  onClick,
}: {
  icon: ReactNode;
  label: string;
  hint: string;
  disabled?: boolean;
  autoFocus?: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      role="menuitem"
      autoFocus={autoFocus}
      disabled={disabled}
      onClick={onClick}
      className="w-full flex items-center gap-2.5 px-3 h-9 text-left text-[14px] text-ink hover:bg-hover focus:bg-hover outline-none disabled:opacity-40 disabled:hover:bg-transparent"
    >
      <span className="text-soft shrink-0" aria-hidden="true">
        {icon}
      </span>
      <span className="flex-1 whitespace-nowrap">{label}</span>
      <span className="text-xs text-faint whitespace-nowrap pl-4">{hint}</span>
    </button>
  );
}
