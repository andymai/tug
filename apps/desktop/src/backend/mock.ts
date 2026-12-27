import { isTorrent, isTorrentFile, nameOf, SCHEMES } from "../lib/links";
import { byCodePoint, quoted, trimmed } from "../lib/rust";
import { openAt } from "../lib/schedule";
import { siteOf } from "../lib/sites";
import {
  type Backend,
  BackendError,
  type Category,
  type Download,
  type ColorScheme,
  type DownloadEvent,
  type DownloadState,
  type Headers,
  type Inspection,
  type Place,
  type TorrentView,
  type ProgressBatch,
  type ProgressUpdate,
  type Schedule,
  type Settings,
} from "./backend";

const MB = 1 << 20;
const GB = 1 << 30;
const TICK_MS = 100;
const TICKS_A_SECOND = 1000 / TICK_MS;
const RATE = Math.round(18.4 * MB);

export interface MockBackend extends Backend {
  tick(): void;
  capture(url: string): Promise<void>;
  focus(id: number): void;
  windowCalls: string[];
  setMaximized(maximized: boolean): void;
  setColorScheme(scheme: ColorScheme | null): void;
  notice(message: string): void;
  dispose(): void;
}

export interface SeedDownload {
  url: string;
  state?: DownloadState;
  progress?: number;
  size?: number;
  dir?: string;
  error?: string;
}

export interface MockOptions {
  autoTick?: boolean;
  seed?: readonly (string | SeedDownload)[];
  now?: () => number;
  folder?: string;
  colorScheme?: ColorScheme | null;
  captures?: readonly string[];
  diskFree?: number | null;
  // What the .torrent chooser hands back.
  torrents?: readonly string[];
}

function attempt<T>(action: () => T): Promise<T> {
  try {
    return Promise.resolve(action());
  } catch (error) {
    return Promise.reject(BackendError.from(error));
  }
}

// Rust reads these as unsigned whole numbers, so Tauri refuses any other before a command runs.
function checkWhole(...values: (number | null)[]) {
  for (const value of values) {
    if (value !== null && (!Number.isInteger(value) || value < 0)) throw new BackendError("internal", `expected a whole number, zero or more, not ${String(value)}`);
  }
}

function words(text: string): string[] {
  return text
    .normalize("NFD")
    .replace(/\p{M}/gu, "")
    .toLowerCase()
    .split(/[^\p{L}\p{N}]+/u)
    .filter((word) => word !== "");
}

// The same lists as tug_core::Category; a test reads category.rs to keep them equal.
export const EXTENSIONS: readonly [Category, readonly string[]][] = [
  ["video", ["3gp", "avi", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg", "mpg", "mts", "ogv", "webm", "wmv"]],
  ["audio", ["aac", "aiff", "alac", "ape", "flac", "m4a", "mka", "mp3", "oga", "ogg", "opus", "wav", "wma"]],
  ["image", ["avif", "bmp", "gif", "heic", "heif", "ico", "jpeg", "jpg", "jxl", "png", "psd", "svg", "tif", "tiff", "webp", "xcf"]],
  ["document", ["azw3", "csv", "djvu", "doc", "docx", "epub", "md", "mobi", "odp", "ods", "odt", "pdf", "ppt", "pptx", "rtf", "txt", "xls", "xlsx"]],
  ["archive", ["7z", "bz2", "cab", "gz", "lz", "lz4", "lzma", "rar", "tar", "tbz2", "tgz", "txz", "tzst", "xz", "zip", "zst"]],
  ["program", ["apk", "appimage", "deb", "exe", "flatpak", "flatpakref", "jar", "msi", "rpm", "run", "sh", "snap"]],
  ["disk", ["dmg", "img", "iso", "qcow2", "vdi", "vhd", "vhdx", "vmdk"]],
];

export function categoryOf(name: string): Category {
  const dot = name.lastIndexOf(".");
  if (dot < 0) return "other";
  const extension = name.slice(dot + 1).toLowerCase();
  return EXTENSIONS.find(([, extensions]) => extensions.includes(extension))?.[0] ?? "other";
}

function sizeOf(url: URL): number {
  let hash = 0;
  for (const char of url.href) hash = (hash * 31 + char.charCodeAt(0)) >>> 0;
  return (16 + (hash % 240)) * MB;
}

// Rust keeps a .torrent's download under the magnet link that the file makes. A hash
// of the path stands in for its info hash, and the file's name for the name inside.
function magnetOf(file: URL): URL {
  if (file.host !== "") throw new BackendError("invalid", `${file.href} is not a file on this computer`);
  if (!isTorrentFile(file)) throw new BackendError("invalid", "Tug opens only .torrent files");
  let hash = "";
  for (let round = 0; hash.length < 40; round += 1) {
    let part = round;
    for (const char of file.href) part = (part * 31 + char.charCodeAt(0)) >>> 0;
    hash += part.toString(16).padStart(8, "0");
  }
  const name = nameOf(file).replace(/\.torrent$/i, "");
  return new URL(`magnet:?xt=urn:btih:${hash.slice(0, 40)}&dn=${encodeURIComponent(name)}`);
}

// As Rust reads it: 40 hex digits, also when the link gives 32 base32 letters.
function infoHash(url: URL): string | null {
  const given = url.searchParams
    .getAll("xt")
    .find((xt) => xt.startsWith("urn:btih:"))
    ?.slice("urn:btih:".length);
  if (given?.length === 40 && /^[0-9a-f]+$/i.test(given)) return given.toLowerCase();
  if (given?.length !== 32) return null;
  let bits = 0;
  let held = 0;
  let hex = "";
  for (const char of given) {
    const value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".indexOf(/[a-z]/.test(char) ? char.toUpperCase() : char);
    if (value < 0) return null;
    bits = ((bits << 5) | value) & 0xfff;
    held += 5;
    if (held >= 8) {
      held -= 8;
      hex += ((bits >> held) & 0xff).toString(16).padStart(2, "0");
    }
  }
  return hex;
}

export function createMockBackend(options: MockOptions = {}): MockBackend {
  const now = options.now ?? (() => Date.now());
  const downloads = new Map<number, Download>();
  const history = new Map<number, DownloadEvent[]>();
  const origins = new Map<number, { referrer: string | null; cookies: string | null; userAgent: string | null }>();
  const chosenFiles = new Map<number, number[]>();
  // The whole torrent's size, apart from the chosen files' size the row shows.
  const fullSizes = new Map<number, number>();
  // A torrent of three files, the first most of it, as many are.
  const torrentFiles = (download: Download) => {
    if (!fullSizes.has(download.id)) fullSizes.set(download.id, download.size ?? 0);
    const size = fullSizes.get(download.id) ?? 0;
    const stem = download.name.replace(/\.[^.]+$/, "");
    return [
      { index: 0, path: `${stem}.mkv`, size: Math.round(size * 0.97) },
      { index: 1, path: "Subtitles/en.srt", size: Math.round(size * 0.02) },
      { index: 2, path: "README.txt", size: size - Math.round(size * 0.97) - Math.round(size * 0.02) },
    ];
  };
  const torrentOf = (download: Download): TorrentView | null => {
    if (!download.url.startsWith("magnet:")) return null;
    const chosen = chosenFiles.get(download.id) ?? [0, 1, 2];
    const files = torrentFiles(download);
    const wanted = files.filter((file) => chosen.includes(file.index)).reduce((sum, file) => sum + file.size, 0);
    const share = wanted === 0 ? 0 : download.received / wanted;
    const running = download.state === "downloading";
    const clients = ["qBittorrent 5.1", "Transmission 4.0", "Deluge 2.2", null];
    return {
      files: files.map((file) => ({ ...file, chosen: chosen.includes(file.index), done: chosen.includes(file.index) ? Math.min(file.size, Math.round(file.size * share)) : 0 })),
      peers: running
        ? clients.map((client, at) => ({
            address: `203.0.113.${String(20 + at)}:6881`,
            client,
            received: Math.round(download.received / (at + 2)),
            sent: at === 0 ? 4 * 1024 * 1024 : 0,
            transport: at % 2 === 0 ? "tcp" : "utp",
          }))
        : [],
      uploaded: running ? 4 * 1024 * 1024 : 0,
      peersLive: running ? clients.length : 0,
      peersSeen: running ? 23 : 0,
    };
  };
  const headersOf = (id: number): Headers => {
    const origin = origins.get(id);
    return { referrer: origin?.referrer ?? null, userAgent: origin?.userAgent ?? null, hasCookies: (origin?.cookies ?? null) !== null };
  };
  // As tug_core::Origin::new: trimmed, an http(s) referrer without its fragment
  // or credentials, and values a header can carry.
  const originOf = (referrer: string | null, cookies: string | null, userAgent: string | null) => {
    const present = (value: string | null) => {
      const plain = value === null ? "" : trimmed(value);
      return plain === "" ? null : plain;
    };
    // As http's HeaderValue: no control characters but tab; other bytes past ASCII are fine.
    const header = (value: string | null, message: string) => {
      const plain = present(value);
      const control = (char: string) => (char < " " && char !== "\t") || char === "\x7f";
      if (plain !== null && Array.from(plain).some(control)) throw new BackendError("invalid", message);
      return plain;
    };
    let page = present(referrer);
    if (page !== null) {
      let url: URL;
      try {
        url = new URL(page);
      } catch {
        throw new BackendError("invalid", "the referrer isn't a web address");
      }
      if (url.protocol !== "http:" && url.protocol !== "https:") throw new BackendError("invalid", "the referrer isn't a web address");
      url.hash = "";
      url.username = "";
      url.password = "";
      page = url.href;
    }
    return {
      referrer: page,
      cookies: header(cookies, "the cookies can't be sent as a header"),
      userAgent: header(userAgent, "the User-Agent can't be sent as a header"),
    };
  };
  const log = (id: number, kind: DownloadEvent["kind"], atMs: number, bytes: number | null = null, detail: string | null = null) => {
    history.set(id, [...(history.get(id) ?? []), { kind, atMs, bytes, detail }]);
  };
  const listeners = new Set<(batch: ProgressBatch) => void>();
  let settings: Settings = { downloadDir: "/home/you/Downloads", connections: 8, speedLimit: null, appearance: "system", excludedSites: [], confirmCaptures: true, maxActive: 3, schedule: null, slowHours: null, savedViews: [], columns: [], sort: null, widths: {} };
  let scheme = options.colorScheme ?? null;
  const schemeListeners = new Set<(scheme: ColorScheme | null) => void>();
  const noticeListeners = new Set<(message: string) => void>();
  const captureListeners = new Set<(captures: Download[]) => void>();
  const focusListeners = new Set<(id: number) => void>();
  const maximizedListeners = new Set<(maximized: boolean) => void>();
  const windowCalls: string[] = [];
  let maximized = false;
  const setMaximized = (next: boolean) => {
    maximized = next;
    for (const listener of maximizedListeners) listener(next);
  };
  let waiting: number[] = [];
  let nextId = 1;
  let seq = 0;
  let revision = 0;

  const find = (id: number): Download => {
    const download = downloads.get(id);
    if (!download) throw new BackendError("notFound", `there is no download ${String(id)}`);
    return download;
  };

  // As finished_file in Rust.
  const finished = (download: Download) => {
    if (download.state !== "done") throw new BackendError("invalid", `${download.name} isn't finished yet`);
  };

  const addNow = (link: string, dir?: string): Download => {
    let url: URL;
    try {
      url = new URL(trimmed(link));
    } catch {
      throw new BackendError("invalid", `${link} is not a link`);
    }
    if (!SCHEMES.has(url.protocol)) {
      throw new BackendError("invalid", `Tug can't download ${url.protocol.slice(0, -1)} links`);
    }
    if (url.protocol === "file:") url = magnetOf(url);
    if (url.protocol === "magnet:") {
      const hash = infoHash(url);
      if (hash === null) throw new BackendError("invalid", "this is not a magnet link or a .torrent file");
      const twin = [...downloads.values()].find((d) => d.state !== "done" && d.url.startsWith("magnet:") && infoHash(new URL(d.url)) === hash);
      if (twin) throw new BackendError("invalid", `${twin.name} is in the list already`);
    }
    const download: Download = {
      id: nextId++,
      url: url.href,
      name: nameOf(url),
      category: categoryOf(nameOf(url)),
      dir: dir ?? settings.downloadDir,
      file: null,
      state: "queued",
      size: sizeOf(url),
      received: 0,
      error: null,
      addedMs: now(),
      finishedMs: null,
      position: Math.max(0, ...[...downloads.values()].map((d) => d.position)) + 1,
      connections: null,
      speedLimit: null,
    };
    downloads.set(download.id, download);
    log(download.id, "added", download.addedMs);
    return download;
  };

  const checkOwn = (connections: number | null, speedLimit: number | null) => {
    if (connections !== null && (connections < 1 || connections > 32)) {
      throw new BackendError("invalid", `connections must be between 1 and 32, not ${String(connections)}`);
    }
    if (speedLimit === 0) throw new BackendError("invalid", "a speed limit must be above zero");
  };

  const fileName = (name: string) => {
    const plain = trimmed(name);
    if (plain === "" || plain === "." || plain === ".." || /[/\0]/.test(plain) || new TextEncoder().encode(plain).length > 255) {
      throw new BackendError("invalid", `${quoted(plain)} can't be a file name`);
    }
    return plain;
  };

  const queue = () =>
    [...downloads.values()].filter((d) => d.state === "queued").sort((a, b) => a.position - b.position);

  // Uneven, as real connections are; like Tug, a stopped download keeps its last map and log.
  const inspection = (download: Download): Inspection | null => {
    const { size, received, state } = download;
    if (size === null || received === 0 || (state !== "downloading" && state !== "paused" && state !== "failed")) return null;
    const count = settings.connections;
    const share = Math.ceil(size / count);
    const pace = (at: number) => 0.7 + ((at * 7) % 5) * 0.15;
    const segments = Array.from({ length: count }, (_, at) => {
      const start = Math.min(size, at * share);
      const end = Math.min(size, start + share);
      return { start, cursor: Math.min(end, start + Math.round((received / count) * pace(at))), end };
    }).filter((segment) => segment.end > segment.start);
    const rate = rateEach() / count;
    const host = new URL(download.url).hostname;
    const connections =
      state === "downloading"
        ? segments.map((segment, at) => {
            const number = at + 1;
            if (segment.cursor === segment.end) return { number, received: segment.cursor - segment.start, speed: 0, status: { kind: "finished" as const } };
            if (number === 3) return { number, received: segment.cursor - segment.start, speed: 0, status: { kind: "retrying" as const, error: "the server closed the connection" } };
            return { number, received: segment.cursor - segment.start, speed: Math.round(rate * pace(at)), status: { kind: "receiving" as const } };
          })
        : [];
    const at = download.addedMs;
    const log = [
      { seq: 1, atMs: at, text: `Connected to ${host} (203.0.113.24), size ${String(size)} bytes` },
      ...segments.slice(1).map((segment, index) => ({ seq: index + 2, atMs: at + 1000, text: `Connection ${String(index + 2)}: from byte ${String(segment.start)}` })),
    ];
    if (connections.some((connection) => connection.status.kind === "retrying")) {
      log.push({ seq: log.length + 1, atMs: at + 20_000, text: "Connection 3: the server closed the connection; retrying" });
    }
    if (state === "paused") log.push({ seq: log.length + 1, atMs: at + 20_000, text: "Stopped" });
    if (state === "failed") log.push({ seq: log.length + 1, atMs: at + 20_000, text: `Connection 1: ${download.error ?? "failed"}` });
    return { segments, connections, server: { ip: "203.0.113.24", rttMs: 38, proxied: false, cdn: "Fastly" }, log };
  };

  // Like Tug, a place that frees up goes to the next queued download; the seed keeps its states.
  const fill = () => {
    if (settings.schedule !== null && !openAt(settings.schedule, new Date(now()))) return;
    let running = [...downloads.values()].filter((d) => d.state === "downloading").length;
    for (const download of queue()) {
      if (running >= settings.maxActive) return;
      download.state = "downloading";
      if (download.received > 0) log(download.id, "resumed", now(), download.received);
      else log(download.id, "started", now());
      running += 1;
    }
  };

  const place = (id: number, where: Place) => {
    const waiting = queue();
    const at = waiting.findIndex((d) => d.id === id);
    if (at < 0) return;
    const mine = waiting[at];
    if (mine === undefined) return;
    if (typeof where === "object") {
      const other = "before" in where ? where.before : where.after;
      const anchor = waiting.find((d) => d.id === other);
      if (anchor === undefined || other === id) return;
      const to = "before" in where ? anchor.position : anchor.position + 1;
      for (const d of downloads.values()) if (d.position >= to && d.id !== id) d.position += 1;
      mine.position = to;
      return;
    }
    const positions = [...downloads.values()].map((d) => d.position);
    if (where === "first") mine.position = Math.min(...positions) - 1;
    else if (where === "last") mine.position = Math.max(...positions) + 1;
    else {
      const other = waiting[where === "up" ? at - 1 : at + 1];
      if (other === undefined) return;
      [mine.position, other.position] = [other.position, mine.position];
    }
  };

  const limitNow = () => {
    const slow = settings.slowHours;
    if (slow === null || !openAt(slow.hours, new Date(now()))) return settings.speedLimit;
    return Math.min(slow.limit, settings.speedLimit ?? slow.limit);
  };

  const moving = () => [...downloads.values()].filter((d) => d.state === "downloading" && d.size !== null);

  // One limit holds for all the running downloads together.
  const rateEach = () => {
    const limit = limitNow();
    return limit === null ? RATE : limit / Math.max(1, moving().length);
  };

  // What the last tick left over, in whole parts of a byte: a second's ticks make one.
  // Fractions would lose a byte to rounding.
  let owed = 0;
  let turn = 0;

  // The bytes that a tick gives each running download. One that can't be shared goes to each in turn.
  const shares = (count: number) => {
    if (count === 0) return [];
    owed += limitNow() ?? RATE * count;
    const bytes = Math.floor(owed / TICKS_A_SECOND);
    owed %= TICKS_A_SECOND;
    const each = Array.from({ length: count }, () => Math.floor(bytes / count));
    for (let rest = bytes % count; rest > 0; rest--) {
      turn = (turn + 1) % count;
      each[turn] = (each[turn] ?? 0) + 1;
    }
    return each;
  };

  // Only a schedule moves downloads on a tick, so without one the seeded states stay for the screenshots.
  const keepHours = () => {
    if (settings.schedule === null) return 0;
    if (openAt(settings.schedule, new Date(now()))) {
      fill();
      return 0;
    }
    let stopped = 0;
    for (const download of downloads.values()) {
      if (download.state !== "downloading") continue;
      download.state = "queued";
      log(download.id, "paused", now(), download.received);
      stopped += 1;
    }
    return stopped;
  };

  const tick = () => {
    revision += keepHours();
    const rate = rateEach();
    // A speed is a whole number, as in Rust, and a download that moves has one.
    const speed = Math.max(1, Math.round(rate));
    const updates: ProgressUpdate[] = [];
    const settled: number[] = [];
    const running = moving();
    const steps = shares(running.length);
    for (const [at, download] of running.entries()) {
      if (download.size === null) continue;
      download.received += Math.min(steps[at] ?? 0, download.size - download.received);
      download.file ??= `${download.dir}/${download.name}`;
      if (download.received >= download.size) {
        download.state = "done";
        download.finishedMs = now();
        origins.delete(download.id);
        log(download.id, "finished", download.finishedMs, download.size);
        settled.push(download.id);
      } else {
        updates.push({
          id: download.id,
          phase: "downloading",
          received: download.received,
          total: download.size,
          speed,
          leftMs: Math.ceil(((download.size - download.received) / rate) * 1000),
          connections: settings.connections,
        });
      }
    }
    if (settled.length > 0) fill();
    revision += settled.length;
    const batch: ProgressBatch = { seq: ++seq, updates, settled, revision, error: null };
    for (const listener of listeners) listener(batch);
  };

  (options.seed ?? []).forEach((entry, index) => {
    const spec = typeof entry === "string" ? { url: entry } : entry;
    const download = addNow(spec.url, spec.dir);
    const size = Math.round(spec.size ?? download.size ?? 0);
    const state = spec.state ?? "downloading";
    download.size = size;
    download.state = state;
    download.addedMs -= (index + 1) * 60_000;
    download.received = state === "done" ? size : Math.min(size, Math.ceil(size * (spec.progress ?? 0)));
    if (download.received > 0) download.file = `${download.dir}/${download.name}`;
    if (state === "done") download.finishedMs = download.addedMs + 30_000;
    if (state === "failed") download.error = spec.error ?? "the server closed the connection";
    const start = download.addedMs;
    history.set(download.id, []);
    log(download.id, "added", start);
    if (state === "queued") return;
    log(download.id, "started", start);
    if (state === "paused") log(download.id, "paused", start + 20_000, download.received);
    if (state === "done") log(download.id, "finished", start + 30_000, size);
    if (state === "failed") log(download.id, "failed", start + 20_000, download.received, download.error);
  });
  const pending = () =>
    waiting.flatMap((id) => {
      const download = downloads.get(id);
      return download?.state === "paused" ? [{ ...download }] : [];
    });
  const announce = () => {
    const captures = pending();
    for (const listener of captureListeners) listener(captures);
  };
  const ask = (url: string) => {
    const download = addNow(url);
    download.state = "paused";
    history.set(download.id, []);
    log(download.id, "added", download.addedMs);
    waiting.push(download.id);
  };
  for (const url of options.captures ?? []) ask(url);
  const timer = options.autoTick ? setInterval(tick, TICK_MS) : undefined;

  return {
    list: () => Promise.resolve([...downloads.values()].map((d) => ({ ...d }))),
    diskFree: () => Promise.resolve(options.diskFree === undefined ? 412 * GB : options.diskFree),
    search: (query) => {
      const asked = words(query);
      if (asked.length === 0) return Promise.resolve([]);
      const found = [...downloads.values()].filter((d) => {
        const own = [...words(d.name), ...words(d.url)];
        return asked.every((word) => own.some((w) => w.startsWith(word)));
      });
      return Promise.resolve(found.map((d) => d.id));
    },
    add: (url, dir, options) =>
      attempt(() => {
        checkWhole(options?.connections ?? null, options?.speedLimit ?? null);
        const torrent = isTorrent(trimmed(url));
        // A torrent takes only paused, as in Rust.
        if (!torrent) checkOwn(options?.connections ?? null, options?.speedLimit ?? null);
        const named = options?.name == null || torrent ? null : fileName(options.name);
        const origin = options === undefined ? null : originOf(options.referrer, options.cookies, options.userAgent);
        if (dir !== undefined && !dir.startsWith("/")) {
          throw new BackendError("invalid", `the folder must be a full path, like /home/you/Downloads, not ${dir}`);
        }
        const download = addNow(url, dir);
        if (!torrent) {
          if (origin !== null && (origin.referrer ?? origin.cookies ?? origin.userAgent) !== null) origins.set(download.id, origin);
          download.connections = options?.connections ?? null;
          download.speedLimit = options?.speedLimit ?? null;
          if (named !== null) {
            download.name = named;
            download.category = categoryOf(named);
          }
          if (options?.first === true) place(download.id, "first");
        }
        if (options?.paused === true) download.state = "paused";
        else fill();
        return { ...download };
      }),
    setOptions: (id, connections, speedLimit) =>
      attempt(() => {
        checkWhole(connections, speedLimit);
        checkOwn(connections, speedLimit);
        const download = find(id);
        download.connections = connections;
        download.speedLimit = speedLimit;
        revision += 1;
        return { ...download };
      }),
    rename: (id, name) =>
      attempt(() => {
        const download = find(id);
        const plain = fileName(name);
        const notStarted = download.file === null && download.state !== "downloading";
        if (download.url.startsWith("magnet:") || !(notStarted || download.state === "done")) {
          throw new BackendError("invalid", "Tug renames a download before it starts or after it finishes");
        }
        const taken = [...downloads.values()].some((d) => d.id !== id && d.dir === download.dir && d.name === plain && d.state === "done");
        if (download.state === "done" && taken) throw new BackendError("invalid", `${plain} is in that folder already`);
        download.name = plain;
        download.category = categoryOf(plain);
        if (download.file !== null) download.file = `${download.dir}/${plain}`;
        revision += 1;
        return { ...download };
      }),
    headers: (id) =>
      attempt(() => {
        find(id);
        return headersOf(id);
      }),
    setHeaders: (id, referrer, cookies, userAgent) =>
      attempt(() => {
        const download = find(id);
        if (download.state === "done" || download.url.startsWith("magnet:")) {
          throw new BackendError("invalid", "a finished download or a torrent sends no headers");
        }
        const kept = origins.get(id)?.cookies ?? null;
        const next = originOf(referrer, cookies.kind === "keep" ? kept : cookies.kind === "clear" ? null : cookies.value, userAgent);
        if (next.referrer === null && next.cookies === null && next.userAgent === null) origins.delete(id);
        else origins.set(id, next);
        return headersOf(id);
      }),
    torrentView: (id) => attempt(() => torrentOf(find(id))),
    chooseFiles: (id, files) =>
      attempt(() => {
        checkWhole(...files);
        const download = find(id);
        if (!download.url.startsWith("magnet:")) throw new BackendError("invalid", "this is not a magnet link or a .torrent file");
        if (download.state === "done") throw new BackendError("invalid", "a finished torrent's files are there already");
        const chosen = [...new Set(files)].sort((a, b) => a - b);
        if (chosen.length === 0 || chosen.some((index) => index < 0 || index > 2)) throw new BackendError("invalid", "choose at least one of the torrent's files");
        chosenFiles.set(id, chosen);
        download.size = torrentFiles(download).filter((file) => chosen.includes(file.index)).reduce((sum, file) => sum + file.size, 0);
        revision += 1;
        return torrentOf(download);
      }),
    chooseFolder: () => Promise.resolve(options.folder ?? "/home/you/Media/Downloads"),
    chooseTorrents: () => Promise.resolve([...(options.torrents ?? ["file:///home/you/Downloads/debian-13.2.0-amd64-netinst.iso.torrent"])]),
    pause: (id) =>
      attempt(() => {
        const download = find(id);
        if (download.state === "downloading" || download.state === "queued") {
          download.state = "paused";
          log(id, "paused", now(), download.received);
          fill();
        }
      }),
    resume: (id) =>
      attempt(() => {
        const download = find(id);
        if (waiting.includes(id)) {
          waiting = waiting.filter((entry) => entry !== id);
          announce();
        }
        if (download.state === "paused" || download.state === "failed") {
          download.state = "queued";
          download.error = null;
          fill();
        }
      }),
    // As Library::pause_all: the queue holds too, so no freed place starts a waiting one.
    pauseAll: () =>
      attempt(() => {
        for (const download of downloads.values()) {
          if (download.state !== "downloading" && download.state !== "queued") continue;
          download.state = "paused";
          log(download.id, "paused", now(), download.received);
        }
      }),
    // As Library::resume_all: only the paused ones; a failed one waits for its own Retry.
    resumeAll: () =>
      attempt(() => {
        const resumed = new Set([...downloads.values()].filter((d) => d.state === "paused").map((d) => d.id));
        for (const id of resumed) find(id).state = "queued";
        if (waiting.some((id) => resumed.has(id))) {
          waiting = waiting.filter((id) => !resumed.has(id));
          announce();
        }
        fill();
      }),
    remove: (id) =>
      attempt(() => {
        find(id);
        downloads.delete(id);
        history.delete(id);
        fill();
      }),
    openFile: (id) =>
      attempt(() => {
        finished(find(id));
      }),
    openWith: (id) =>
      attempt(() => {
        finished(find(id));
      }),
    events: (id) =>
      attempt(() => {
        find(id);
        return (history.get(id) ?? []).map((event) => ({ ...event }));
      }),
    showInFolder: (id) =>
      attempt(() => {
        find(id);
      }),
    inspect: (id) => attempt(() => inspection(find(id))),
    settings: () => Promise.resolve({ ...settings }),
    updateSettings: (patch) =>
      attempt(() => {
        const hours = [patch.schedule, patch.slowHours?.hours ?? null].flatMap((entry) => (entry === null ? [] : [entry.days, entry.start, entry.stop]));
        checkWhole(patch.connections, patch.maxActive, patch.speedLimit, patch.slowHours?.limit ?? null, ...hours, ...Object.values(patch.widths));
        // As SettingsDto::apply, then Settings::validate, in its order.
        const next: Settings = { ...patch, excludedSites: patch.excludedSites.map((entry) => siteOf(entry) ?? entry) };
        const invalid = (message: string) => new BackendError("invalid", message);
        if (next.connections < 1 || next.connections > 32) throw invalid(`connections must be between 1 and 32, not ${String(next.connections)}`);
        if (next.maxActive < 1 || next.maxActive > 16) throw invalid(`downloads at once must be between 1 and 16, not ${String(next.maxActive)}`);
        const checkHours = ({ days, start, stop }: Schedule) => {
          if ((days & 0b111_1111) === 0 || (days & ~0b111_1111) !== 0) throw invalid("a schedule needs at least one day");
          for (const minute of [start, stop]) if (minute >= 1440) throw invalid(`${String(minute)} minutes is past the end of a day`);
          if (start === stop) throw invalid("a schedule must start and stop at different times");
        };
        if (next.schedule !== null) checkHours(next.schedule);
        if (next.slowHours !== null) {
          if (next.slowHours.limit === 0) throw invalid("a speed limit must be above zero");
          checkHours(next.slowHours.hours);
        }
        if (next.speedLimit === 0) throw invalid("a speed limit must be above zero");
        if (!next.downloadDir.startsWith("/")) throw invalid(`the download folder must be an absolute path, not ${next.downloadDir}`);
        for (const [at, site] of next.excludedSites.entries()) {
          if (siteOf(site) !== site) throw invalid(`${quoted(site)} isn't a site, like example.org`);
          if (next.excludedSites.indexOf(site) !== at) throw invalid(`${site} is in the list twice`);
        }
        const column = (text: string) => /^[a-z]{1,20}$/.test(text);
        if (next.columns.length > 24) throw invalid(`${quoted(next.columns.join(" "))} isn't a column`);
        for (const [at, name] of next.columns.entries()) {
          if (!column(name) || next.columns.indexOf(name) !== at) throw invalid(`${quoted(name)} isn't a column`);
        }
        if (next.sort !== null && !column(next.sort.replace(/^-/, ""))) throw invalid(`${quoted(next.sort)} isn't a sort`);
        const widths = Object.keys(next.widths).sort(byCodePoint);
        if (widths.length > 24) throw invalid(`${quoted(widths.join(" "))} isn't a column`);
        for (const name of widths) {
          const px = next.widths[name] ?? 0;
          if (!column(name)) throw invalid(`${quoted(name)} isn't a column`);
          if (px < 40 || px > 800) throw invalid(`a column is between 40 and 800 pixels wide, not ${String(px)} (${name})`);
        }
        if (next.savedViews.length > 50) throw invalid("Tug keeps at most 50 saved views");
        for (const [at, saved] of next.savedViews.entries()) {
          const plain = (text: string) => trimmed(text) !== "" && !/\p{Cc}/u.test(text);
          if (!plain(saved.name) || !plain(saved.query) || !/^[a-z]+$/.test(saved.view) || Array.from(saved.name).length > 60) {
            throw invalid(`${quoted(saved.name)} can't be a saved view`);
          }
          if (next.savedViews.slice(0, at).some((other) => other.view === saved.view && other.query === saved.query)) {
            throw invalid(`${quoted(saved.name)} is saved twice`);
          }
        }
        settings = next;
        fill();
      }),
    chooseDownloadFolder: () =>
      attempt(() => {
        settings = { ...settings, downloadDir: options.folder ?? "/home/you/Media/Downloads" };
        return { ...settings };
      }),
    systemColorScheme: () => Promise.resolve(scheme),
    onColorScheme: (listener) => {
      schemeListeners.add(listener);
      return Promise.resolve(() => {
        schemeListeners.delete(listener);
      });
    },
    onNotice: (listener) => {
      noticeListeners.add(listener);
      return Promise.resolve(() => {
        noticeListeners.delete(listener);
      });
    },
    notice: (message) => {
      for (const listener of noticeListeners) listener(message);
    },
    setColorScheme: (next) => {
      scheme = next;
      for (const listener of schemeListeners) listener(next);
    },
    onProgress: (listener) => {
      listeners.add(listener);
      return Promise.resolve(() => {
        listeners.delete(listener);
      });
    },
    pendingCaptures: () => Promise.resolve(pending()),
    answerCapture: (id, answer) =>
      attempt(() => {
        const download = find(id);
        waiting = waiting.filter((entry) => entry !== id);
        if (answer === "download") {
          download.state = "queued";
          fill();
        } else if (answer === "cancel") {
          downloads.delete(id);
          history.delete(id);
          }
        announce();
      }),
    onCaptures: (listener) => {
      captureListeners.add(listener);
      return Promise.resolve(() => {
        captureListeners.delete(listener);
      });
    },
    onFocusDownload: (listener) => {
      focusListeners.add(listener);
      return Promise.resolve(() => {
        focusListeners.delete(listener);
      });
    },
    windowControls: {
      minimize: () => {
        windowCalls.push("minimize");
        return Promise.resolve();
      },
      toggleMaximize: () => {
        windowCalls.push("toggleMaximize");
        setMaximized(!maximized);
        return Promise.resolve();
      },
      close: () => {
        windowCalls.push("close");
        return Promise.resolve();
      },
      startResize: (edge) => {
        windowCalls.push(`resize ${edge}`);
        return Promise.resolve();
      },
      isMaximized: () => Promise.resolve(maximized),
      onMaximized: (listener) => {
        maximizedListeners.add(listener);
        return Promise.resolve(() => {
          maximizedListeners.delete(listener);
        });
      },
    },
    windowCalls,
    setMaximized,
    place: (id, where) =>
      attempt(() => {
        find(id);
        place(id, where);
      }),
    focus: (id) => {
      for (const listener of focusListeners) listener(id);
    },
    capture: (url) =>
      attempt(() => {
        revision += 1;
        if (!settings.confirmCaptures) {
          addNow(url);
          fill();
          return;
        }
        ask(url);
        announce();
      }),
    tick,
    dispose: () => {
      if (timer !== undefined) clearInterval(timer);
      listeners.clear();
      schemeListeners.clear();
      noticeListeners.clear();
      captureListeners.clear();
      focusListeners.clear();
      maximizedListeners.clear();
    },
  };
}
