import { ChevronRight, CircleAlert, CopyCheck, FileUp, Link, type LucideIcon } from "lucide-react";
import { type KeyboardEvent, type SubmitEvent, useEffect, useId, useMemo, useRef, useState } from "react";

import { shortDir, sentence } from "../lib/format";
import { checkLinks, isTorrent, type LinkCheck } from "../lib/links";
import { parseConnections, parseLimit } from "../lib/options";
import { ICON, STATES } from "../lib/states";
import { useDownloads } from "../state/context";
import { Button } from "./Button";

function describe(check: LinkCheck): { Icon: LucideIcon; tone: string; title: string; detail: string } {
  switch (check.kind) {
    case "ready":
      return { Icon: Link, tone: "text-ink-muted", title: check.name, detail: check.host };
    case "duplicate":
      return {
        Icon: CopyCheck,
        tone: "text-ink-muted",
        title: check.name,
        detail: `Already in your list · ${STATES[check.existing.state].word}`,
      };
    case "scheme":
      return { Icon: CircleAlert, tone: "text-state-error", title: check.input, detail: `Tug can't download ${check.scheme} links` };
    case "notTorrent":
      return { Icon: CircleAlert, tone: "text-state-error", title: check.name, detail: "Tug opens only .torrent files" };
    case "notLink":
      return { Icon: CircleAlert, tone: "text-state-error", title: check.input, detail: "Not a link" };
  }
}

function AddForm({ titleId }: { titleId: string }) {
  const adding = useDownloads((s) => s.adding);
  const items = useDownloads((s) => s.items);
  const downloadDir = useDownloads((s) => s.settings?.downloadDir ?? null);
  const setAddText = useDownloads((s) => s.setAddText);
  const closeAdd = useDownloads((s) => s.closeAdd);
  const addLinks = useDownloads((s) => s.addLinks);
  const pickFolder = useDownloads((s) => s.pickFolder);
  const chooseTorrents = useDownloads((s) => s.chooseTorrents);
  const tugConnections = useDownloads((s) => s.settings?.connections ?? null);
  const [again, setAgain] = useState(false);
  const [more, setMore] = useState(false);
  const [folder, setFolder] = useState<string | null>(null);
  const [connections, setConnections] = useState("");
  const [limit, setLimit] = useState("");
  const [paused, setPaused] = useState(false);
  const [first, setFirst] = useState(false);
  const [name, setName] = useState("");
  const [referrer, setReferrer] = useState("");
  const [cookies, setCookies] = useState("");
  const [userAgent, setUserAgent] = useState("");
  const referrerId = useId();
  const cookiesId = useId();
  const userAgentId = useId();
  const [problem, setProblem] = useState<string | null>(null);
  const fieldId = useId();
  const nameId = useId();
  const optionsId = useId();
  const folderId = useId();
  const connectionsId = useId();
  const limitId = useId();
  const into = folder ?? downloadDir;
  const savesTo = into === null || into.trim() === "" ? downloadDir : into.trim();

  const checks = useMemo(() => checkLinks(adding.text, items), [adding.text, items]);
  const duplicates = checks.filter((check) => check.kind === "duplicate");
  const hrefs = checks.flatMap((check) =>
    check.kind === "ready" || (check.kind === "duplicate" && again) ? [check.href] : [],
  );
  const label = hrefs.length > 1 ? `Add ${String(hrefs.length)} links` : "Add";
  // A torrent keeps its own name.
  const named = hrefs.length === 1 && hrefs[0] !== undefined && !isTorrent(hrefs[0]);

  const submit = (event: SubmitEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (hrefs.length === 0 || adding.busy) return;
    const own = parseConnections(connections);
    const cap = parseLimit(limit);
    const dir = folder?.trim() ?? "";
    const where = dir === "" || dir.startsWith("/") ? null : "Enter a full path, like /home/you/Downloads.";
    if (!own.ok || !cap.ok || where !== null) {
      setMore(true);
      setProblem(where ?? (own.ok ? (cap.ok ? null : cap.problem) : own.problem));
      return;
    }
    setProblem(null);
    const one = named && name.trim() !== "" ? name.trim() : null;
    const header = (text: string) => (text.trim() === "" ? null : text.trim());
    const add = { paused, first, connections: own.value, speedLimit: cap.value, name: one, referrer: header(referrer), cookies: header(cookies), userAgent: header(userAgent) };
    void addLinks(hrefs, dir === "" || dir === downloadDir ? { add } : { dir, add });
  };

  const submitOnCtrlEnter = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
      event.preventDefault();
      event.currentTarget.form?.requestSubmit();
    }
  };

  return (
    <form onSubmit={submit} className="flex flex-col gap-4">
      <h2 id={titleId} className="text-heading text-ink">
        Add downloads
      </h2>
      <div className="flex flex-col gap-1.5">
        <label htmlFor={fieldId} className="text-label text-ink-muted">
          Links
        </label>
        <textarea
          id={fieldId}
          // eslint-disable-next-line jsx-a11y/no-autofocus -- the dialog exists to take a link
          autoFocus
          rows={4}
          spellCheck={false}
          readOnly={adding.busy}
          value={adding.text}
          placeholder="Paste one link per line"
          onChange={(event) => {
            setAddText(event.target.value);
          }}
          onKeyDown={submitOnCtrlEnter}
          className="resize-none rounded-sm border border-control-border bg-surface px-3 py-2 text-body text-ink placeholder:text-ink-faint"
        />
      </div>
      {checks.length > 0 && (
        <ul aria-label="Links found" className="flex max-h-40 flex-col gap-1 overflow-y-auto">
          {checks.map((check) => {
            const { Icon, tone, title, detail } = describe(check);
            return (
              <li key={check.input} className="flex min-w-0 items-center gap-2 text-small">
                <Icon {...ICON} className={`shrink-0 ${tone}`} />
                <span className="truncate text-ink">{title}</span>
                <span className="shrink-0 text-ink-muted">· {detail}</span>
              </li>
            );
          })}
        </ul>
      )}
      {duplicates.length > 0 && (
        <label className="flex items-center gap-2 text-small text-ink">
          <input
            type="checkbox"
            checked={again}
            onChange={(event) => {
              setAgain(event.target.checked);
            }}
            className="size-4 accent-primary"
          />
          {duplicates.length === 1 ? "Download it again" : "Download them again"}
        </label>
      )}
      <div className="flex flex-col gap-3">
        {/* After the field, which has to take the dialog's first focus. */}
        <div className="flex items-center justify-between gap-3">
          <button
            type="button"
            aria-expanded={more}
            aria-controls={optionsId}
            onClick={() => {
              setMore(!more);
            }}
            className="flex w-fit items-center gap-1 rounded-xs text-small font-medium text-ink-muted hover:text-ink"
          >
            <ChevronRight {...ICON} size={14} className={more ? "rotate-90" : undefined} />
            Options
          </button>
          <button
            type="button"
            disabled={adding.busy}
            onClick={() => {
              void chooseTorrents();
            }}
            className="flex items-center gap-1 rounded-xs text-small font-medium text-ink-muted enabled:hover:text-ink disabled:cursor-default disabled:text-ink-faint"
          >
            <FileUp {...ICON} size={14} />
            Choose .torrent files…
          </button>
        </div>
        {more && (
          <div id={optionsId} className="grid grid-cols-[auto_minmax(0,1fr)] items-center gap-x-3 gap-y-2 text-small">
            {named && (
              <>
                <label htmlFor={nameId} className="text-ink-muted">
                  Name
                </label>
                <input
                  id={nameId}
                  spellCheck={false}
                  value={name}
                  placeholder={checks.find((check) => check.kind === "ready")?.name ?? ""}
                  onChange={(event) => {
                    setName(event.target.value);
                  }}
                  className="h-[30px] min-w-0 rounded-sm border border-control-border bg-surface px-2 text-body text-ink placeholder:text-ink-faint"
                />
              </>
            )}
            <label htmlFor={folderId} className="text-ink-muted">
              Folder
            </label>
            <div className="flex min-w-0 gap-2">
              <input
                id={folderId}
                spellCheck={false}
                value={into ?? ""}
                onChange={(event) => {
                  setFolder(event.target.value);
                }}
                className="h-[30px] min-w-0 flex-1 rounded-sm border border-control-border bg-surface px-2 text-body text-ink"
              />
              <Button
                onClick={() => {
                  void pickFolder(into ?? undefined).then((chosen) => {
                    if (chosen !== null) setFolder(chosen);
                  });
                }}
              >
                Choose…
              </Button>
            </div>
            <label htmlFor={connectionsId} className="text-ink-muted">
              Connections
            </label>
            <div className="flex items-center gap-2">
              <input
                id={connectionsId}
                inputMode="numeric"
                value={connections}
                placeholder={tugConnections === null ? "" : String(tugConnections)}
                onChange={(event) => {
                  setConnections(event.target.value);
                }}
                className="h-[30px] w-16 rounded-sm border border-control-border bg-surface px-2 text-right text-mono text-ink placeholder:text-ink-faint"
              />
              <span className="text-ink-muted">Empty takes Tug's setting.</span>
            </div>
            <label htmlFor={limitId} className="text-ink-muted">
              Speed limit
            </label>
            <div className="flex items-center gap-2">
              <input
                id={limitId}
                inputMode="decimal"
                value={limit}
                placeholder="None"
                onChange={(event) => {
                  setLimit(event.target.value);
                }}
                className="h-[30px] w-16 rounded-sm border border-control-border bg-surface px-2 text-right text-mono text-ink placeholder:text-ink-faint"
              />
              <span className="text-mono text-ink-muted">MB/s</span>
            </div>
            <label htmlFor={referrerId} className="text-ink-muted">
              Referrer
            </label>
            <input
              id={referrerId}
              spellCheck={false}
              value={referrer}
              placeholder="None"
              onChange={(event) => {
                setReferrer(event.target.value);
              }}
              className="h-[30px] min-w-0 rounded-sm border border-control-border bg-surface px-2 text-body text-ink placeholder:text-ink-faint"
            />
            <label htmlFor={cookiesId} className="text-ink-muted">
              Cookies
            </label>
            <input
              id={cookiesId}
              type="password"
              autoComplete="off"
              value={cookies}
              placeholder="None"
              onChange={(event) => {
                setCookies(event.target.value);
              }}
              className="h-[30px] min-w-0 rounded-sm border border-control-border bg-surface px-2 text-body text-ink placeholder:text-ink-faint"
            />
            <label htmlFor={userAgentId} className="text-ink-muted">
              User agent
            </label>
            <input
              id={userAgentId}
              spellCheck={false}
              value={userAgent}
              placeholder="Tug's own"
              onChange={(event) => {
                setUserAgent(event.target.value);
              }}
              className="h-[30px] min-w-0 rounded-sm border border-control-border bg-surface px-2 text-body text-ink placeholder:text-ink-faint"
            />
            <span />
            <div className="flex flex-wrap gap-x-4 gap-y-1 text-ink">
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={paused}
                  onChange={(event) => {
                    setPaused(event.target.checked);
                  }}
                  className="size-4 accent-primary"
                />
                Start paused
              </label>
              <label className="flex items-center gap-2">
                <input
                  type="checkbox"
                  checked={first}
                  onChange={(event) => {
                    setFirst(event.target.checked);
                  }}
                  className="size-4 accent-primary"
                />
                First in the queue
              </label>
            </div>
          </div>
        )}
      </div>
      {problem !== null && (
        <p role="alert" className="flex items-center gap-2 text-small text-ink">
          <CircleAlert {...ICON} className="shrink-0 text-state-error" />
          {problem}
        </p>
      )}
      {adding.error !== null && (
        <p role="alert" className="flex items-center gap-2 text-small text-ink">
          <CircleAlert {...ICON} className="shrink-0 text-state-error" />
          {sentence(adding.error)}
        </p>
      )}
      <div className="flex items-center justify-between gap-3">
        <p className="min-w-0 truncate text-small text-ink-muted">
          {savesTo !== null && `Saves to ${shortDir(savesTo)}`}
        </p>
        <div className="flex gap-2">
          <Button onClick={closeAdd}>Cancel</Button>
          <Button type="submit" variant="primary" disabled={hrefs.length === 0 || adding.busy}>
            {label}
          </Button>
        </div>
      </div>
    </form>
  );
}

export function AddDialog() {
  const open = useDownloads((s) => s.adding.open);
  const session = useDownloads((s) => s.adding.session);
  const closeAdd = useDownloads((s) => s.closeAdd);
  const ref = useRef<HTMLDialogElement>(null);
  const titleId = useId();

  useEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;
    if (open && !dialog.open) dialog.showModal();
    if (!open && dialog.open) dialog.close();
  }, [open]);

  return (
    <dialog
      ref={ref}
      aria-labelledby={titleId}
      onClose={() => {
        if (open) closeAdd();
      }}
      className="m-auto w-[min(560px,calc(100vw-48px))] rounded-lg border border-line bg-surface-raised p-6 text-ink shadow-dialog"
    >
      {open && <AddForm key={session} titleId={titleId} />}
    </dialog>
  );
}
