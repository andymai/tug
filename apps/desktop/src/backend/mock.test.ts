import { readFileSync } from "node:fs";
import { join } from "node:path";

import { describe, expect, it } from "vitest";

import type { Category, ProgressBatch } from "./backend";
import { categoryOf, createMockBackend, EXTENSIONS } from "./mock";

const CORE = readFileSync(join(import.meta.dirname, "..", "..", "..", "..", "crates", "tug-core", "src", "category.rs"), "utf8");
const CORE_LISTS: readonly [string, Category][] = [
  ["VIDEO", "video"],
  ["AUDIO", "audio"],
  ["IMAGE", "image"],
  ["DOCUMENT", "document"],
  ["ARCHIVE", "archive"],
  ["PROGRAM", "program"],
  ["DISK_IMAGE", "disk"],
];

const MB = 1 << 20;

async function collect(backend: ReturnType<typeof createMockBackend>) {
  const batches: ProgressBatch[] = [];
  const stop = await backend.onProgress((batch) => batches.push(batch));
  return { batches, stop };
}

describe("mock backend", () => {
  it("adds a link and reports it downloading under its file name", async () => {
    const backend = createMockBackend({ now: () => 1000 });
    const added = await backend.add("https://example.org/iso/fedora.iso");
    expect(added).toMatchObject({ id: 1, name: "fedora.iso", state: "downloading", received: 0, addedMs: 1000 });
    expect(added.dir).toBe("/home/you/Downloads");
    expect(await backend.list()).toHaveLength(1);
  });

  it("streams progress with a speed and a time left, then settles the download", async () => {
    const backend = createMockBackend();
    const { id, size } = await backend.add("https://example.org/a.bin");
    const { batches } = await collect(backend);

    backend.tick();
    const first = batches.at(-1)?.updates.find((u) => u.id === id);
    expect(first?.speed).toBeGreaterThan(0);
    expect(first?.leftMs).toBeGreaterThan(0);

    for (let i = 0; i < 1000 && !batches.at(-1)?.settled.includes(id); i++) backend.tick();
    expect(batches.at(-1)?.settled).toContain(id);
    const [done] = await backend.list();
    expect(done).toMatchObject({ state: "done", received: size });
    expect(done?.finishedMs).not.toBeNull();
  });

  it("stops moving while paused and continues after resume", async () => {
    const backend = createMockBackend();
    const { id } = await backend.add("https://example.org/b.bin");
    backend.tick();
    await backend.pause(id);
    const paused = (await backend.list())[0]?.received;
    backend.tick();
    expect((await backend.list())[0]).toMatchObject({ state: "paused", received: paused });
    await backend.resume(id);
    backend.tick();
    expect((await backend.list())[0]?.received).toBeGreaterThan(paused ?? 0);
  });

  it("honours the speed limit per tick", async () => {
    const backend = createMockBackend();
    await backend.updateSettings({ downloadDir: "/d", connections: 4, speedLimit: 2 * MB, appearance: "system", excludedSites: ["example.org"], confirmCaptures: false, maxActive: 2, schedule: null, slowHours: null, savedViews: [], columns: [], sort: null, widths: {} });
    await backend.add("https://example.org/c.bin");
    backend.tick();
    expect((await backend.list())[0]?.received).toBe(Math.floor((2 * MB) / 10));
  });

  it("shares the speed limit among the running downloads", async () => {
    const backend = createMockBackend({ seed: ["https://example.org/a.bin", "https://example.org/b.bin"] });
    await backend.updateSettings({ ...(await backend.settings()), speedLimit: MB });
    const { batches } = await collect(backend);
    for (let i = 0; i < 10; i++) backend.tick();
    expect((await backend.list()).map((d) => d.received)).toEqual([MB / 2, MB / 2]);
    expect(batches.at(-1)?.updates.map((u) => u.speed)).toEqual([MB / 2, MB / 2]);
    const segments = await Promise.all((await backend.list()).map(async (d) => (await backend.inspect(d.id))?.connections ?? []));
    const total = segments.flat().reduce((sum, connection) => sum + connection.speed, 0);
    expect(total).toBeLessThanOrEqual(MB);
  });

  it.each([1, 3, 5])("moves %i bytes a second under a limit of that many", async (speedLimit) => {
    const backend = createMockBackend({ seed: ["https://example.org/a.bin"] });
    await backend.updateSettings({ ...(await backend.settings()), speedLimit });
    for (let second = 1; second <= 3; second++) {
      for (let i = 0; i < 10; i++) backend.tick();
      expect((await backend.list())[0]?.received).toBe(second * speedLimit);
    }
  });

  it("shows a speed and a time left for downloads that share less than a byte a second each", async () => {
    const seed = ["https://example.org/a.bin", "https://example.org/b.bin"].map((url) => ({ url, size: 100 }));
    const backend = createMockBackend({ seed });
    await backend.updateSettings({ ...(await backend.settings()), speedLimit: 1 });
    const { batches } = await collect(backend);
    for (let i = 0; i < 20; i++) backend.tick();
    expect(batches.at(-1)?.updates).toMatchObject([
      { received: 1, speed: 1, leftMs: 198_000 },
      { received: 1, speed: 1, leftMs: 198_000 },
    ]);
  });

  it("gives each download its share of an odd limit, also when one ends", async () => {
    const seed = [4, 100, 100].map((size, at) => ({ url: `https://example.org/${String(at)}.bin`, size }));
    const backend = createMockBackend({ seed });
    await backend.updateSettings({ ...(await backend.settings()), speedLimit: 10 });
    const received = async () => (await backend.list()).map((d) => d.received);
    for (let i = 0; i < 12; i++) backend.tick();
    expect(await received()).toEqual([4, 4, 4]);
    for (let i = 0; i < 10; i++) backend.tick();
    expect(await received()).toEqual([4, 9, 9]);
  });

  it("starts and stops downloads at the edges of the scheduled hours", async () => {
    let clock = new Date(2026, 10, 9, 0, 30).getTime();
    const backend = createMockBackend({ now: () => clock });
    await backend.updateSettings({ ...(await backend.settings()), schedule: { days: 0b111_1111, start: 60, stop: 7 * 60 } });
    const night = await backend.add("https://example.org/night.iso");
    backend.tick();
    expect((await backend.list())[0]?.state, "before the hours").toBe("queued");

    clock = new Date(2026, 10, 9, 1, 30).getTime();
    backend.tick();
    expect((await backend.list())[0]?.state, "in the hours").toBe("downloading");

    clock = new Date(2026, 10, 9, 7, 30).getTime();
    backend.tick();
    const after = (await backend.list())[0];
    expect(after?.state, "after the hours").toBe("queued");
    expect(after?.received).toBeGreaterThan(0);
    expect((await backend.events(night.id)).map((e) => e.kind)).toEqual(["added", "started", "paused"]);
  });

  it("takes the lower limit in the slower hours", async () => {
    const backend = createMockBackend({ now: () => new Date(2026, 10, 9, 12, 0).getTime() });
    const settings = await backend.settings();
    const hours = (start: number, stop: number) => ({ limit: MB, hours: { days: 0b111_1111, start, stop } });
    await backend.updateSettings({ ...settings, speedLimit: 2 * MB, slowHours: hours(9 * 60, 17 * 60) });
    await backend.add("https://example.org/c.bin");
    backend.tick();
    expect((await backend.list())[0]?.received).toBe(Math.floor(MB / 10));

    await backend.updateSettings({ ...settings, speedLimit: 2 * MB, slowHours: hours(18 * 60, 23 * 60) });
    backend.tick();
    expect((await backend.list())[0]?.received).toBe(Math.floor(MB / 10) + Math.floor((2 * MB) / 10));
  });

  it("finds words at the start of words in the name or the link, without accents", async () => {
    const backend = createMockBackend({ seed: ["https://mirror.example.org/fedora-kde-44.iso", "https://media.example.net/conférence.mp4"] });
    expect(await backend.search("fedo KDE")).toEqual([1]);
    expect(await backend.search("conference")).toEqual([2]);
    expect(await backend.search("example")).toEqual([1, 2]);
    expect(await backend.search("dora")).toEqual([]);
    expect(await backend.search(" ")).toEqual([]);
  });

  it("sorts names into the same types as tug-core", () => {
    expect(EXTENSIONS.map(([category]) => category)).toEqual(CORE_LISTS.map(([, category]) => category));
    for (const [constant, category] of CORE_LISTS) {
      const list = new RegExp(`const ${constant}: &\\[&str\\] = &\\[([^\\]]*)\\];`).exec(CORE)?.[1] ?? "";
      const extensions = [...list.matchAll(/"([^"]+)"/g)].map((match) => match[1]);
      expect(extensions.length, constant).toBeGreaterThan(0);
      expect(EXTENSIONS.find(([of]) => of === category)?.[1], constant).toEqual(extensions);
    }
    expect(["Tug-0.23.0-x86_64.AppImage", "talk.MP4", "README", "archive."].map(categoryOf)).toEqual(["program", "video", "other", "other"]);
  });

  it("refuses what is not a download link, and unknown ids", async () => {
    const backend = createMockBackend();
    await expect(backend.add("not a link")).rejects.toMatchObject({ kind: "invalid" });
    await expect(backend.add("mailto:a@example.org")).rejects.toMatchObject({ kind: "invalid" });
    await expect(backend.pause(99)).rejects.toMatchObject({ kind: "notFound" });
    const { id } = await backend.add("https://example.org/d.bin");
    await backend.remove(id, true);
    await expect(backend.remove(id, true)).rejects.toMatchObject({ kind: "notFound" });
  });

  it("stops calling a listener after it unsubscribes", async () => {
    const backend = createMockBackend();
    const { batches, stop } = await collect(backend);
    backend.tick();
    stop();
    backend.tick();
    expect(batches).toHaveLength(1);
  });

  it("opens only a finished file, and any download's folder", async () => {
    const backend = createMockBackend({
      seed: [
        { url: "https://example.org/done.zip", state: "done" },
        { url: "https://example.org/half.iso", state: "paused", progress: 0.5 },
      ],
    });
    await expect(backend.openFile(1)).resolves.toBeUndefined();
    await expect(backend.openFile(2)).rejects.toMatchObject({ kind: "invalid", message: "half.iso isn't finished yet" });
    await expect(backend.openWith(1)).resolves.toBeUndefined();
    await expect(backend.openWith(2)).rejects.toMatchObject({ kind: "invalid", message: "half.iso isn't finished yet" });
    await expect(backend.showInFolder(2)).resolves.toBeUndefined();
    await expect(backend.showInFolder(9)).rejects.toMatchObject({ kind: "notFound" });
  });

  it("keeps each download's history", async () => {
    let clock = 1000;
    const backend = createMockBackend({ now: () => clock, seed: [{ url: "https://example.org/x.zip", state: "failed", progress: 0.5, size: 100, error: "refused" }] });
    expect((await backend.events(1)).map((e) => e.kind)).toEqual(["added", "started", "failed"]);
    expect((await backend.events(1))[2]).toMatchObject({ bytes: 50, detail: "refused" });

    const { id } = await backend.add("https://example.org/a.bin");
    backend.tick();
    clock = 2000;
    await backend.pause(id);
    await backend.resume(id);
    for (let i = 0; i < 1000 && (await backend.list()).find((d) => d.id === id)?.state !== "done"; i++) backend.tick();
    const events = await backend.events(id);
    expect(events.map((e) => e.kind)).toEqual(["added", "started", "paused", "resumed", "finished"]);
    expect(events[2]).toMatchObject({ atMs: 2000 });
    await backend.remove(id, false);
    await expect(backend.events(id)).rejects.toMatchObject({ kind: "notFound" });
  });

  it("stops calling scheme listeners once disposed", async () => {
    const backend = createMockBackend();
    const seen: unknown[] = [];
    await backend.onColorScheme((scheme) => seen.push(scheme));
    backend.setColorScheme("dark");
    backend.dispose();
    backend.setColorScheme("light");
    expect(seen).toEqual(["dark"]);
  });

  it("pauses everything with the queue held, and resumes only the paused, as Library does", async () => {
    const backend = createMockBackend({
      seed: [
        { url: "https://example.org/a.iso", state: "downloading", size: 64 * MB },
        { url: "https://example.org/b.iso", state: "queued", size: 64 * MB },
        { url: "https://example.org/c.iso", state: "failed", error: "gone" },
      ],
      captures: ["https://example.org/d.iso"],
    });
    const seen: number[][] = [];
    await backend.onCaptures((captures) => seen.push(captures.map((c) => c.id)));
    await backend.pauseAll();
    const states = async () => (await backend.list()).map((d) => `${d.name} ${d.state}`);
    expect(await states()).toEqual(["a.iso paused", "b.iso paused", "c.iso failed", "d.iso paused"]);
    expect(seen, "a pause leaves the capture sheet alone").toEqual([]);

    await backend.resumeAll();
    expect(await states()).toEqual(["a.iso downloading", "b.iso downloading", "c.iso failed", "d.iso downloading"]);
    expect(seen.at(-1), "a resumed capture leaves the sheet").toEqual([]);
  });

  it("starts with the seed links", async () => {
    const backend = createMockBackend({ seed: ["https://example.org/one.zip", "https://example.org/two.zip"] });
    expect((await backend.list()).map((d) => d.name)).toEqual(["one.zip", "two.zip"]);
  });

  it("asks for captures, and answers them", async () => {
    const backend = createMockBackend({ captures: ["https://example.org/a.iso"] });
    const seen: number[][] = [];
    await backend.onCaptures((captures) => seen.push(captures.map((c) => c.id)));
    const [first] = await backend.pendingCaptures();
    expect(first?.state).toBe("paused");

    await backend.capture("https://example.org/b.iso");
    expect(seen.at(-1)).toHaveLength(2);
    await backend.answerCapture(first?.id ?? 0, "later");
    expect(seen.at(-1)).toHaveLength(1);
    expect((await backend.list()).find((d) => d.id === first?.id)?.state).toBe("paused");
  });
  it("refuses a bad name before it adds a row, and a new name brings its type", async () => {
    const backend = createMockBackend({ seed: [{ url: "https://example.org/fonts.zip", state: "done" }] });
    await expect(backend.add("https://example.org/a.iso", undefined, { paused: false, first: false, connections: null, speedLimit: null, name: "a/b", referrer: null, cookies: null, userAgent: null })).rejects.toThrow(/can't be a file name/);
    expect((await backend.list()).map((d) => d.name)).toEqual(["fonts.zip"]);
    const [fonts] = await backend.list();
    const renamed = await backend.rename(fonts?.id ?? -1, "fonts.iso");
    expect(renamed.category).toBe("disk");
  });
  it.each([
    { connections: 1.5 },
    { maxActive: 2.5 },
    { speedLimit: -1 },
    { speedLimit: 0.5 },
    { widths: { size: 120.5 } },
    { schedule: { days: 127, start: -60, stop: 120 } },
    { schedule: { days: 127, start: 60, stop: 120.5 } },
    { slowHours: { limit: -1, hours: { days: 127, start: 60, stop: 120 } } },
  ])("refuses the settings %j, which Rust can't read as whole numbers", async (patch) => {
    const backend = createMockBackend();
    const before = await backend.settings();
    await expect(backend.updateSettings({ ...before, ...patch })).rejects.toMatchObject({ kind: "internal" });
    expect(await backend.settings()).toEqual(before);
  });

  it.each([
    { connections: 1.5, speedLimit: null },
    { connections: null, speedLimit: -1 },
    { connections: null, speedLimit: 0.5 },
  ])("refuses a download's own options %j, which Rust can't read as whole numbers", async (own) => {
    const backend = createMockBackend({ seed: [{ url: "https://example.org/a.iso", state: "paused" }] });
    const options = { paused: true, first: false, name: null, referrer: null, cookies: null, userAgent: null, ...own };
    await expect(backend.setOptions(1, own.connections, own.speedLimit)).rejects.toMatchObject({ kind: "internal" });
    await expect(backend.add("https://example.org/b.iso", undefined, options)).rejects.toMatchObject({ kind: "internal" });
    expect(await backend.list()).toMatchObject([{ connections: null, speedLimit: null }]);
  });

  it("checks headers as Tug does, before it adds a row", async () => {
    const backend = createMockBackend();
    const options = { paused: false, first: false, connections: null, speedLimit: null, name: null, cookies: null, userAgent: null };
    await expect(backend.add("https://example.org/a.iso", undefined, { ...options, referrer: "ftp://example.org/" })).rejects.toThrow(/referrer/);
    await expect(backend.add("https://example.org/a.iso", undefined, { ...options, referrer: null, userAgent: "bad\u0001agent" })).rejects.toThrow(/User-Agent/);
    expect(await backend.list()).toEqual([]);
    const added = await backend.add("https://example.org/a.iso", undefined, { ...options, paused: true, referrer: " https://u:p@example.org/page#top " });
    expect(await backend.headers(added.id)).toEqual({ referrer: "https://example.org/page", userAgent: null, hasCookies: false });
  });
  it("adds a .torrent file as Tug does: once, as a torrent with its own name", async () => {
    const backend = createMockBackend();
    const file = "file:///home/you/Downloads/Fedora%2044.iso.torrent";
    // Rust gives a torrent only paused, so it never checks the rest.
    const options = { paused: true, first: true, connections: 0, speedLimit: 0, name: "other.iso", referrer: null, cookies: null, userAgent: null };
    const added = await backend.add(file, undefined, options);
    expect(added).toMatchObject({ name: "Fedora 44.iso", state: "paused" });
    expect(added.url).toMatch(/^magnet:\?xt=urn:btih:[0-9a-f]{40}&/);
    await expect(backend.add(file)).rejects.toThrow("Fedora 44.iso is in the list already");
    await expect(backend.add("file:///home/you/notes.txt")).rejects.toThrow("Tug opens only .torrent files");
    await expect(backend.add("file://server/a.torrent")).rejects.toThrow("is not a file on this computer");
    expect(await backend.list()).toHaveLength(1);
    expect(await backend.chooseTorrents()).toEqual(["file:///home/you/Downloads/debian-13.2.0-amd64-netinst.iso.torrent"]);
  });

  it("keeps a torrent's file sizes through a choice and back", async () => {
    const magnet = "magnet:?xt=urn:btih:c9e15763f722f23e98a29decdfae341b98d53056&dn=Movie";
    const backend = createMockBackend({ seed: [{ url: magnet, state: "paused", size: 1000 }] });
    const [movie] = await backend.list();
    const id = movie?.id ?? -1;
    const sizes = async () => (await backend.torrentView(id))?.files.map((file) => file.size);
    const before = await sizes();
    await backend.chooseFiles(id, [0]);
    expect((await backend.list())[0]?.size).toBe(before?.[0]);
    await backend.chooseFiles(id, [0, 1, 2]);
    expect(await sizes()).toEqual(before);
    expect((await backend.list())[0]?.size).toBe(1000);
  });
});
