import type { Download } from "../backend/backend";
import { trimmed, withoutControls } from "./rust";

// A file link names a .torrent on this computer.
export const SCHEMES = new Set(["http:", "https:", "ftp:", "ftps:", "magnet:", "file:"]);

export type LinkCheck =
  | { kind: "ready"; input: string; href: string; name: string; host: string }
  | { kind: "duplicate"; input: string; href: string; name: string; existing: Download }
  | { kind: "scheme"; input: string; scheme: string }
  | { kind: "notTorrent"; input: string; name: string }
  | { kind: "notLink"; input: string };

const lastSegment = (url: URL) => url.pathname.split("/").filter(Boolean).at(-1) ?? "";

function decoded(segment: string): string {
  try {
    return decodeURIComponent(segment);
  } catch {
    return segment;
  }
}

export function nameOf(url: URL): string {
  if (url.protocol === "magnet:") {
    const names = url.searchParams.getAll("dn").map(withoutControls);
    return names.find((name) => trimmed(name) !== "") ?? "magnet link";
  }
  const segment = lastSegment(url);
  const name = decoded(segment);
  return trimmed(name) !== "" && name === withoutControls(name) ? name : segment || url.hostname;
}

// As Rust reads a path's extension: a name that is only ".torrent" has none.
export function isTorrentFile(url: URL): boolean {
  return url.protocol === "file:" && /.\.torrent$/is.test(decoded(lastSegment(url)));
}

// Tug adds a torrent with its own name and only the paused option.
export function isTorrent(href: string): boolean {
  return /^(magnet|file):/i.test(href);
}

function parse(input: string): URL | null {
  try {
    return new URL(input);
  } catch {
    return null;
  }
}

export function splitLinks(text: string): string[] {
  return [...new Set(text.split(/\s+/).filter((token) => token !== ""))];
}

const count = (text: string, char: string) => text.split(char).length - 1;

function trimProse(token: string): string {
  let link = token.replace(/^[^A-Za-z]+/, "");
  for (;;) {
    const last = link.at(-1);
    const unbalanced =
      (last === ")" && count(link, ")") > count(link, "(")) || (last === "]" && count(link, "]") > count(link, "["));
    if (last !== undefined && (unbalanced || `.,;:!?'">`.includes(last))) link = link.slice(0, -1);
    else return link;
  }
}

// A pasted or dropped file is a link only when it is a .torrent.
function downloadable(link: string): boolean {
  const url = parse(link);
  return url !== null && SCHEMES.has(url.protocol) && (url.protocol !== "file:" || isTorrentFile(url));
}

// A file link reads best as its file's name.
export function shownLink(href: string): string {
  const url = parse(href);
  return url !== null && url.protocol === "file:" ? nameOf(url) : href;
}

function hostOf(url: URL): string {
  if (url.protocol === "magnet:") return "torrent";
  if (url.protocol === "file:") return "torrent file";
  return url.hostname;
}

export function checkLinks(text: string, items: readonly Download[]): LinkCheck[] {
  const known = new Map(items.map((item) => [item.url, item]));
  const seen = new Set<string>();
  const checks: LinkCheck[] = [];
  for (const input of splitLinks(text)) {
    const url = parse(input);
    if (!url) {
      checks.push({ kind: "notLink", input });
      continue;
    }
    if (!SCHEMES.has(url.protocol)) {
      checks.push({ kind: "scheme", input, scheme: url.protocol.slice(0, -1) });
      continue;
    }
    if (url.protocol === "file:" && !isTorrentFile(url)) {
      checks.push({ kind: "notTorrent", input, name: nameOf(url) });
      continue;
    }
    if (seen.has(url.href)) continue;
    seen.add(url.href);
    const existing = known.get(url.href);
    checks.push(
      existing
        ? { kind: "duplicate", input, href: url.href, name: nameOf(url), existing }
        : { kind: "ready", input, href: url.href, name: nameOf(url), host: hostOf(url) },
    );
  }
  return checks;
}

export function findLinks(text: string): string[] {
  return [...new Set(splitLinks(text).map(trimProse))].filter(downloadable);
}

export function linksFromTransfer(data: DataTransfer): string[] {
  const list = data.getData("text/uri-list");
  if (list === "") return findLinks(data.getData("text/plain"));
  const entries = list
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line !== "" && !line.startsWith("#"));
  return [...new Set(entries)].filter(downloadable);
}
