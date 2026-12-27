import { describe, expect, it, vi } from "vitest";

import { BackendError, type DownloadEvent, type Headers, type Inspection, type Settings, type TorrentView } from "../backend/backend";
import { createMockBackend } from "../backend/mock";
import { countFor, createDownloadsStore, savedViewOf, visibleItems } from "./downloads";

const MB = 1 << 20;

const showcase = [
  { url: "https://example.org/fedora.iso", state: "downloading", progress: 0.5, size: 64 * MB },
  { url: "https://example.org/blender.tar.xz", state: "queued" },
  { url: "https://example.org/talk.mp4", state: "paused", progress: 0.38 },
  { url: "https://example.org/fonts.zip", state: "done" },
  { url: "https://example.org/shard.parquet", state: "failed", error: "Couldn't reach mirror.example.org" },
] as const;

async function ready() {
  const backend = createMockBackend({ seed: showcase });
  const store = createDownloadsStore(backend);
  const stop = await store.getState().init();
  return { backend, store, stop };
}

describe("downloads store", () => {
  it("loads the list and counts each view", async () => {
    const { store } = await ready();
    const { items, status } = store.getState();
    expect(status).toBe("ready");
    expect([countFor(items, "all"), countFor(items, "active"), countFor(items, "done"), countFor(items, "failed")]).toEqual([5, 3, 1, 1]);
  });

  it("filters by view and clears the selection when the view changes", async () => {
    const { store } = await ready();
    store.getState().select(1);
    store.getState().setView("active");
    expect(store.getState().selected).toBeNull();
    expect(visibleItems(store.getState()).map((d) => d.name)).toEqual(["fedora.iso", "blender.tar.xz", "talk.mp4"]);
  });

  it("shows one type in a type view, and goes to All when an add lands outside it", async () => {
    const { store } = await ready();
    store.getState().setView("archive");
    expect(visibleItems(store.getState()).map((d) => d.name)).toEqual(["blender.tar.xz", "fonts.zip"]);
    expect(countFor(store.getState().items, "disk")).toBe(1);
    await store.getState().addLinks(["https://example.org/new.iso"]);
    expect(store.getState().view).toBe("all");
  });

  it("puts the newest download first", async () => {
    const { backend, store } = await ready();
    await backend.add("https://example.org/new.img");
    await store.getState().reload();
    expect(visibleItems(store.getState())[0]?.name).toBe("new.img");
  });

  it("applies live progress and reloads when a download settles", async () => {
    const { backend, store } = await ready();
    backend.tick();
    const fedora = store.getState().items.find((d) => d.name === "fedora.iso");
    expect(fedora && store.getState().live[fedora.id]?.speed).toBeGreaterThan(0);

    for (let i = 0; i < 100; i++) backend.tick();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(store.getState().items.find((d) => d.name === "fedora.iso")?.state).toBe("done");
  });

  it("reloads when a download starts or changes outside a tick, not on each tick of a running one", async () => {
    const backend = createMockBackend({ seed: showcase });
    let lists = 0;
    const store = createDownloadsStore({
      ...backend,
      list: () => {
        lists += 1;
        return backend.list();
      },
    });
    await store.getState().init();
    const id = (state: string) => store.getState().items.find((d) => d.state === state)?.id ?? -1;
    const update = (of: number) => ({ id: of, phase: "downloading" as const, received: MB, total: null, speed: MB, leftMs: null, connections: 1 });
    const before = lists;

    const batch = (seq: number, of: string, revision: number) => ({ seq, updates: [update(id(of))], settled: [], revision, error: null });

    store.getState().applyBatch(batch(1, "downloading", 4));
    expect(lists, "the first batch brings a revision to compare").toBe(before + 1);
    store.getState().applyBatch(batch(2, "downloading", 4));
    expect(lists).toBe(before + 1);
    store.getState().applyBatch(batch(3, "queued", 4));
    expect(lists, "a waiting download started").toBe(before + 2);
    store.getState().applyBatch(batch(4, "downloading", 6));
    expect(lists, "something changed, also in a batch the window never saw").toBe(before + 3);
  });

  it("shows a browser download that waits in the queue after the next tick", async () => {
    const { backend, store } = await ready();
    await backend.updateSettings({ ...(await backend.settings()), confirmCaptures: false, maxActive: 1 });
    backend.tick();
    await new Promise((resolve) => setTimeout(resolve, 0));
    await backend.capture("https://example.org/later.iso");
    expect(store.getState().items.some((d) => d.name === "later.iso")).toBe(false);

    backend.tick();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(store.getState().items.find((d) => d.name === "later.iso")?.state).toBe("queued");
  });

  it("keeps only the newest search's answer", async () => {
    const backend = createMockBackend({ seed: showcase });
    const answers: ((ids: number[]) => void)[] = [];
    const store = createDownloadsStore({
      ...backend,
      search: () =>
        new Promise<number[]>((resolve) => {
          answers.push(resolve);
        }),
    });
    await store.getState().init();
    store.getState().setSearch("fed");
    store.getState().setSearch("fedora");
    answers[1]?.([1]);
    answers[0]?.([1, 2, 3]);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(visibleItems(store.getState()).map((d) => d.id)).toEqual([1]);

    store.getState().setSearch("  ");
    expect(store.getState().matches).toBeNull();
  });

  it("searches again after a reload, also while the first answer is on its way", async () => {
    const backend = createMockBackend({ seed: showcase });
    const asked: string[] = [];
    const store = createDownloadsStore({
      ...backend,
      search: (query) => {
        asked.push(query);
        return new Promise<number[]>(() => undefined);
      },
    });
    await store.getState().init();
    store.getState().setSearch("fedora");
    await store.getState().reload();
    expect(asked).toEqual(["fedora", "fedora"]);
  });

  it("clears a search that hides the download it goes to", async () => {
    const { store } = await ready();
    store.getState().setSearch("fedora");
    await new Promise((resolve) => setTimeout(resolve, 0));
    const talk = store.getState().items.find((d) => d.name === "talk.mp4")?.id ?? -1;
    store.getState().reveal(talk);
    expect(store.getState()).toMatchObject({ search: "", matches: null, selected: talk, focusRequest: talk });

    store.getState().setSearch("talk");
    await new Promise((resolve) => setTimeout(resolve, 0));
    store.getState().reveal(talk);
    expect(store.getState().search, "a search that shows it stays").toBe("talk");
  });

  it("clears a search for a jump while the search's answer is on its way", async () => {
    const backend = createMockBackend({ seed: showcase });
    const answers: ((ids: number[]) => void)[] = [];
    const store = createDownloadsStore({
      ...backend,
      search: (query) =>
        query === "talk"
          ? backend.search(query)
          : new Promise<number[]>((resolve) => {
              answers.push(resolve);
            }),
    });
    await store.getState().init();
    const talk = store.getState().items.find((d) => d.name === "talk.mp4")?.id ?? -1;

    store.getState().setSearch("fedora");
    store.getState().reveal(talk);
    answers[0]?.([1]);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(store.getState()).toMatchObject({ search: "", matches: null });
    expect(visibleItems(store.getState()).map((d) => d.id)).toContain(talk);

    store.getState().setSearch("talk");
    await new Promise((resolve) => setTimeout(resolve, 0));
    store.getState().setSearch("fedora");
    store.getState().reveal(talk);
    answers[1]?.([1]);
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(store.getState().search, "an older answer that showed it doesn't count").toBe("");
  });

  it("saves a search once, and opens a view the window doesn't know as All", async () => {
    const { backend, store } = await ready();
    store.getState().setView("done");
    store.getState().setSearch("  fonts ");
    store.getState().saveView();
    store.getState().saveView();
    await vi.waitFor(async () => {
      expect((await backend.settings()).savedViews).toEqual([{ name: "fonts", view: "done", query: "fonts" }]);
    });
    expect(savedViewOf(store.getState())?.name).toBe("fonts");

    store.getState().openView({ name: "old", view: "gone", query: "iso" });
    expect(store.getState()).toMatchObject({ view: "all", search: "iso" });
    expect(savedViewOf(store.getState())).toBeNull();
  });

  it("saves a long search under a shorter name, and stops at the most views", async () => {
    const { backend, store } = await ready();
    const long = `fedora ${"x".repeat(80)}`;
    store.getState().setSearch(` ${long.replace(" ", "\t  ")} `);
    store.getState().saveView();
    await vi.waitFor(async () => {
      expect((await backend.settings()).savedViews).toHaveLength(1);
    });
    const [saved] = (await backend.settings()).savedViews;
    expect(saved?.query).toBe(long);
    expect(saved?.name).toBe(long.slice(0, 60));

    const full = Array.from({ length: 50 }, (_, n) => ({ name: `v${String(n)}`, view: "all", query: `q${String(n)}` }));
    await store.getState().saveSettings({ savedViews: full });
    store.getState().setSearch("one more");
    store.getState().saveView();
    expect(store.getState().notice).toMatch(/at most 50 saved views/);
    expect((await backend.settings()).savedViews).toHaveLength(50);
  });

  it("knows a saved search however its spaces are typed", async () => {
    const { backend, store } = await ready();
    store.getState().setSearch(" report  june ");
    store.getState().saveView();
    await vi.waitFor(async () => {
      expect((await backend.settings()).savedViews.map((v) => v.query)).toEqual(["report june"]);
    });
    expect(savedViewOf(store.getState())?.query).toBe("report june");
  });

  it("says why a view didn't save, and a failed save doesn't take the next one down", async () => {
    const backend = createMockBackend({ seed: showcase });
    let fail = true;
    const store = createDownloadsStore({
      ...backend,
      updateSettings: (next) => {
        if (fail) {
          fail = false;
          return Promise.reject(new Error("the disk is full"));
        }
        return backend.updateSettings(next);
      },
    });
    await store.getState().init();
    store.getState().setSearch("fedora");
    store.getState().saveView();
    store.getState().setSearch("talk");
    store.getState().saveView();
    await vi.waitFor(async () => {
      expect((await backend.settings()).savedViews.map((v) => v.query)).toEqual(["talk"]);
    });
    expect(store.getState().notice).toBe("couldn't save the view: the disk is full");
  });

  it("keeps one total speed a second, newest last, for a minute", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    try {
      const { store } = await ready();
      const batch = (speed: number) => ({
        seq: 1,
        updates: [{ id: 1, phase: "downloading" as const, received: 0, total: null, speed, leftMs: null, connections: 1 }],
        settled: [],
        revision: 0,
        error: null,
      });
      store.getState().applyBatch(batch(5));
      store.getState().applyBatch(batch(7));
      vi.setSystemTime(Date.now() + 1000);
      store.getState().applyBatch(batch(9));
      expect(store.getState().speeds).toEqual([5, 9]);
      for (let at = 0; at < 70; at++) {
        vi.setSystemTime(Date.now() + 1000);
        store.getState().applyBatch(batch(at));
      }
      expect(store.getState().speeds).toHaveLength(60);
      expect(store.getState().speeds.at(-1)).toBe(69);
    } finally {
      vi.useRealTimers();
    }
  });

  it("retries a failed download", async () => {
    const { store } = await ready();
    const failed = store.getState().items.find((d) => d.state === "failed");
    expect(failed).toBeDefined();
    await store.getState().resume(failed?.id ?? -1);
    expect(store.getState().items.find((d) => d.id === failed?.id)?.state).toBe("downloading");
  });

  it("loads the list even when progress can't be followed, and says why", async () => {
    const backend = createMockBackend({ seed: showcase });
    const store = createDownloadsStore({
      ...backend,
      onProgress: () => Promise.reject(new Error("the event bus is closed")),
    });
    const stop = await store.getState().init();
    expect(store.getState()).toMatchObject({ status: "ready", loadError: null, notice: "the event bus is closed" });
    expect(store.getState().items).toHaveLength(5);
    expect(() => {
      stop();
    }).not.toThrow();
  });

  it("keeps both reasons when the subscription and the list fail", async () => {
    const store = createDownloadsStore({
      ...createMockBackend(),
      onProgress: () => Promise.reject(new Error("the event bus is closed")),
      list: () => Promise.reject(new Error("the library is locked")),
    });
    await store.getState().init();
    expect(store.getState()).toMatchObject({
      status: "error",
      loadError: "the library is locked",
      notice: "the event bus is closed",
    });
  });

  it("keeps a batch's warning through the reload that a settled download starts", async () => {
    const { store } = await ready();
    const done = store.getState().items.find((d) => d.state === "done");
    store.getState().applyBatch({ seq: 9, updates: [], settled: [done?.id ?? -1], revision: 1, error: "couldn't save progress" });
    await store.getState().reload();
    expect(store.getState().notice).toBe("couldn't save progress");
    store.getState().dismissNotice();
    expect(store.getState().notice).toBeNull();
  });

  it("loads the settings, saves them, and says why a save failed", async () => {
    const { store } = await ready();
    const settings = store.getState().settings;
    expect(settings?.downloadDir).toBe("/home/you/Downloads");
    if (settings === null) return;

    await store.getState().saveSettings({ connections: 16 });
    expect(store.getState().settings?.connections).toBe(16);

    await store.getState().saveSettings({ connections: 0 });
    expect(store.getState().settings?.connections).toBe(16);
    expect(store.getState().settingsError).toMatch(/between 1 and 32/);
  });

  function gated(backend: ReturnType<typeof createMockBackend>) {
    const writes: Settings[] = [];
    let release: () => void = () => undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const store = createDownloadsStore({
      ...backend,
      updateSettings: async (next) => {
        await gate;
        writes.push(next);
        return backend.updateSettings(next);
      },
    });
    return { store, writes, release };
  }

  it("keeps two quick changes, saved in order", async () => {
    const backend = createMockBackend();
    const { store, writes, release } = gated(backend);
    await store.getState().init();
    const first = store.getState().saveSettings({ connections: 12 });
    const second = store.getState().saveSettings({ speedLimit: 1 << 20 });
    expect(store.getState().settings).toMatchObject({ connections: 12, speedLimit: 1 << 20 });
    release();
    await Promise.all([first, second]);
    expect(writes.map((w) => [w.connections, w.speedLimit])).toEqual([
      [12, null],
      [12, 1 << 20],
    ]);
    expect(await backend.settings()).toMatchObject({ connections: 12, speedLimit: 1 << 20 });
  });

  it("drops a refused change and keeps a later one that saved", async () => {
    const backend = createMockBackend();
    const { store, release } = gated(backend);
    await store.getState().init();
    const refused = store.getState().saveSettings({ connections: 0 });
    const saved = store.getState().saveSettings({ speedLimit: 1 << 20 });
    release();
    await Promise.all([refused, saved]);
    expect(store.getState().settings).toMatchObject({ connections: 8, speedLimit: 1 << 20 });
    expect(await backend.settings()).toMatchObject({ connections: 8, speedLimit: 1 << 20 });
    expect(store.getState().settingsError).toMatch(/between 1 and 32/);
  });

  it("clears the chooser's failure when a retry succeeds, and keeps a refused change's reason", async () => {
    const backend = createMockBackend({ folder: "/data/iso" });
    let fail = true;
    const store = createDownloadsStore({
      ...backend,
      chooseDownloadFolder: () => (fail ? Promise.reject(new Error("the folder chooser failed: no portal")) : backend.chooseDownloadFolder()),
    });
    await store.getState().init();
    await store.getState().chooseFolder();
    expect(store.getState().settingsError).toMatch(/no portal/);
    fail = false;
    await store.getState().chooseFolder();
    expect(store.getState().settingsError).toBeNull();
    expect(store.getState().settings?.downloadDir).toBe("/data/iso");

    await store.getState().saveSettings({ connections: 0 });
    await store.getState().chooseFolder();
    expect(store.getState().settingsError).toMatch(/between 1 and 32/);

    fail = true;
    const failed = store.getState().chooseFolder();
    const refused = store.getState().saveSettings({ connections: 0 });
    await Promise.all([failed, refused]);
    fail = false;
    await store.getState().chooseFolder();
    expect(store.getState().settingsError, "a change refused after the chooser failed").toMatch(/between 1 and 32/);
  });

  it("keeps a chosen folder when a change was queued after it", async () => {
    const backend = createMockBackend({ folder: "/data/iso" });
    const { store, release } = gated(backend);
    await store.getState().init();
    const slow = store.getState().saveSettings({ connections: 4 });
    const folder = store.getState().chooseFolder();
    const after = store.getState().saveSettings({ connections: 16 });
    release();
    await Promise.all([slow, folder, after]);
    expect(await backend.settings()).toMatchObject({ downloadDir: "/data/iso", connections: 16 });
    expect(store.getState().settings).toMatchObject({ downloadDir: "/data/iso", connections: 16 });
  });

  it("puts the chosen .torrent files only in the dialog that asked for them", async () => {
    let answer: (files: string[]) => void = () => undefined;
    const store = createDownloadsStore({
      ...createMockBackend(),
      chooseTorrents: () =>
        new Promise<string[]>((resolve) => {
          answer = resolve;
        }),
    });
    store.getState().openAdd("https://example.org/a.iso");
    const late = store.getState().chooseTorrents();
    store.getState().closeAdd();
    store.getState().openAdd("https://example.org/b.iso");
    answer(["file:///home/you/a.torrent"]);
    await late;
    expect(store.getState().adding.text).toBe("https://example.org/b.iso");

    const chosen = store.getState().chooseTorrents();
    answer(["file:///home/you/a.torrent", "file:///home/you/b.torrent"]);
    await chosen;
    expect(store.getState().adding.text).toBe("https://example.org/b.iso\nfile:///home/you/a.torrent\nfile:///home/you/b.torrent");

    const failing = createDownloadsStore({ ...createMockBackend(), chooseTorrents: () => Promise.reject(new Error("the file chooser failed: no portal")) });
    failing.getState().openAdd();
    await failing.getState().chooseTorrents();
    expect(failing.getState().notice).toMatch(/no portal/);
    expect(failing.getState().adding.text).toBe("");
  });

  it("takes the folder the person chooses, and leaves settings alone on cancel", async () => {
    const backend = createMockBackend({ folder: "/data/iso" });
    const store = createDownloadsStore(backend);
    await store.getState().init();
    await store.getState().chooseFolder();
    expect(store.getState().settings?.downloadDir).toBe("/data/iso");

    const cancelled = createDownloadsStore({ ...backend, chooseDownloadFolder: () => Promise.resolve(null) });
    await cancelled.getState().init();
    await cancelled.getState().chooseFolder();
    expect(cancelled.getState().settings?.downloadDir).toBe("/data/iso");
  });

  it("leaves the settings page when a view is chosen", async () => {
    const { store } = await ready();
    store.getState().setPage("settings");
    store.getState().setView("done");
    expect(store.getState().page).toBe("downloads");
  });

  it("opens the add dialog, and adds to the text when it is already open", async () => {
    const { store } = await ready();
    store.getState().openAdd("https://example.org/a.iso");
    store.getState().openAdd("https://example.org/b.iso");
    expect(store.getState().adding).toMatchObject({ open: true, text: "https://example.org/a.iso\nhttps://example.org/b.iso" });
    store.getState().closeAdd();
    store.getState().openAdd();
    expect(store.getState().adding.text).toBe("");
  });

  it("adds links, closes the dialog, marks them fresh and shows them", async () => {
    const { store } = await ready();
    store.getState().setView("done");
    store.getState().openAdd();
    await store.getState().addLinks(["https://example.org/a.iso", "https://example.org/b.iso"]);
    const { adding, fresh, items, view } = store.getState();
    expect(adding.open).toBe(false);
    expect(view).toBe("all");
    expect(fresh).toHaveLength(2);
    expect(items.filter((d) => fresh.includes(d.id)).map((d) => d.name)).toEqual(["a.iso", "b.iso"]);
    store.getState().settleFresh(fresh[0] ?? -1);
    expect(store.getState().fresh).toHaveLength(1);
  });

  it("keeps the dialog open when nothing could be added, and says why", async () => {
    const backend = createMockBackend();
    const store = createDownloadsStore({ ...backend, add: () => Promise.reject(new Error("the disk is full")) });
    store.getState().openAdd();
    await store.getState().addLinks(["https://example.org/a.iso"]);
    expect(store.getState().adding).toMatchObject({
      open: true,
      busy: false,
      error: "couldn't add https://example.org/a.iso: the disk is full",
    });
    await store.getState().addLinks(["file:///home/you/My%20Torrents/Fedora%2044.torrent"]);
    expect(store.getState().adding.error, "a file link reads as its file's name").toBe("couldn't add Fedora 44.torrent: the disk is full");
  });

  it("closes the dialog and leaves a notice when only some links fail", async () => {
    const backend = createMockBackend();
    const store = createDownloadsStore({
      ...backend,
      add: (url, dir) => (url.endsWith("bad.iso") ? Promise.reject(new Error("the server said no")) : backend.add(url, dir)),
    });
    store.getState().openAdd();
    await store.getState().addLinks(["https://example.org/good.iso", "https://example.org/bad.iso"]);
    expect(store.getState().adding.open).toBe(false);
    expect(store.getState().notice).toBe("couldn't add https://example.org/bad.iso: the server said no");
    expect(store.getState().items.map((d) => d.name)).toEqual(["good.iso"]);
  });

  it("leaves a dialog opened during an earlier add alone", async () => {
    const backend = createMockBackend();
    let finish: () => void = () => undefined;
    const store = createDownloadsStore({
      ...backend,
      add: async (url, dir) => {
        await new Promise<void>((resolve) => {
          finish = resolve;
        });
        return backend.add(url, dir);
      },
    });
    store.getState().openAdd("https://example.org/slow.iso");
    const pending = store.getState().addLinks(["https://example.org/slow.iso"]);
    store.getState().closeAdd();
    store.getState().openAdd("https://example.org/next.iso");
    finish();
    await pending;
    expect(store.getState().adding).toMatchObject({ open: true, busy: false, text: "https://example.org/next.iso" });
    expect(store.getState().items.map((d) => d.name)).toEqual(["slow.iso"]);
  });

  it("keeps a link that comes in while the dialog adds others", async () => {
    const backend = createMockBackend();
    let finish: () => void = () => undefined;
    const store = createDownloadsStore({
      ...backend,
      add: async (url, dir) => {
        await new Promise<void>((resolve) => {
          finish = resolve;
        });
        return backend.add(url, dir);
      },
    });
    store.getState().openAdd("https://example.org/slow.iso");
    const { session } = store.getState().adding;
    const pending = store.getState().addLinks(["https://example.org/slow.iso"]);
    store.getState().openAdd("https://example.org/dropped.iso");
    const dropped = { open: true, busy: false, text: "https://example.org/dropped.iso", session: session + 1 };
    expect(store.getState().adding).toMatchObject(dropped);
    finish();
    await pending;
    expect(store.getState().adding).toMatchObject(dropped);
    expect(store.getState().items.map((d) => d.name)).toEqual(["slow.iso"]);
  });

  it("tells of a link that failed, and leaves the form that took its place", async () => {
    const backend = createMockBackend();
    const finish: (() => void)[] = [];
    const store = createDownloadsStore({
      ...backend,
      add: async (url, dir) => {
        await new Promise<void>((resolve) => finish.push(resolve));
        if (url.endsWith("good.iso")) return backend.add(url, dir);
        throw new Error("the folder isn't there");
      },
    });
    const [good, bad, dropped] = ["good", "bad", "dropped"].map((name) => `https://example.org/${name}.iso`) as [
      string,
      string,
      string,
    ];
    store.getState().openAdd(`${good}\n${bad}`);
    const pending = store.getState().addLinks([good, bad]);
    store.getState().openAdd(dropped);
    finish[0]?.();
    await vi.waitFor(() => {
      expect(finish).toHaveLength(2);
    });
    finish[1]?.();
    await pending;
    const { adding, notice } = store.getState();
    expect(adding).toMatchObject({ open: true, busy: false, text: dropped });
    expect(adding.error, "the form covers the list").toContain("bad.iso: the folder isn't there");
    expect(notice).toBe(adding.error);
    expect(store.getState().items.map((d) => d.name)).toEqual(["good.iso"]);
  });

  it("keeps the newer form's own error when an older add fails after it", async () => {
    const backend = createMockBackend();
    let failOld: (reason: Error) => void = () => undefined;
    const store = createDownloadsStore({
      ...backend,
      add: (url) =>
        url.endsWith("old.iso")
          ? new Promise((_resolve, reject) => {
              failOld = reject;
            })
          : Promise.reject(new Error("the folder isn't there")),
    });
    store.getState().openAdd("https://example.org/old.iso");
    const old = store.getState().addLinks(["https://example.org/old.iso"]);
    store.getState().openAdd("https://example.org/new.iso");
    await store.getState().addLinks(["https://example.org/new.iso"]);
    failOld(new Error("the disk is full"));
    await old;
    expect(store.getState().adding.error).toContain("new.iso: the folder isn't there");
    expect(store.getState().notice).toContain("old.iso: the disk is full");
  });

  it("loads the history of the selected download only", async () => {
    const { store } = await ready();
    const fedora = store.getState().items.find((d) => d.name === "fedora.iso");
    store.getState().select(fedora?.id ?? null);
    await store.getState().loadHistory(fedora?.id ?? -1);
    expect(store.getState().history?.data.map((e) => e.kind)).toEqual(["added", "started"]);

    store.getState().select(null);
    await store.getState().loadHistory(fedora?.id ?? -1);
    expect(store.getState().history?.id).toBe(fedora?.id);
    store.getState().select(2);
    await store.getState().loadHistory(fedora?.id ?? -1);
    expect(store.getState().history?.id).toBe(fedora?.id);
  });

  it("keeps the newest history when an older answer arrives last", async () => {
    const backend = createMockBackend({ seed: showcase });
    const answers: ((events: DownloadEvent[]) => void)[] = [];
    const store = createDownloadsStore({
      ...backend,
      events: () =>
        new Promise<DownloadEvent[]>((resolve) => {
          answers.push(resolve);
        }),
    });
    store.getState().select(1);
    const older = store.getState().loadHistory(1);
    const newer = store.getState().loadHistory(1);
    const event = (kind: DownloadEvent["kind"]): DownloadEvent => ({ kind, atMs: 0, bytes: null, detail: null });
    answers[1]?.([event("added"), event("paused")]);
    await newer;
    answers[0]?.([event("added")]);
    await older;
    expect(store.getState().history?.data.map((e) => e.kind)).toEqual(["added", "paused"]);
  });

  it("checks the disk once at a time, and once more for a request made during a check", async () => {
    const backend = createMockBackend({ seed: showcase });
    const answers: ((free: number) => void)[] = [];
    const store = createDownloadsStore({
      ...backend,
      diskFree: () =>
        new Promise<number>((resolve) => {
          answers.push(resolve);
        }),
    });
    const first = store.getState().checkDisk();
    void store.getState().checkDisk();
    void store.getState().checkDisk();
    expect(answers).toHaveLength(1);
    answers[0]?.(100);
    await vi.waitFor(() => {
      expect(answers).toHaveLength(2);
    });
    answers[1]?.(200);
    await first;
    expect(store.getState().diskFree).toBe(200);
    expect(answers).toHaveLength(2);
  });

  it("keeps the newest inspection of the selected download, quiet when it went", async () => {
    const backend = createMockBackend({ seed: showcase });
    const answers: { resolve: (seen: Inspection | null) => void; reject: (error: unknown) => void }[] = [];
    const store = createDownloadsStore({
      ...backend,
      inspect: () =>
        new Promise<Inspection | null>((resolve, reject) => {
          answers.push({ resolve, reject });
        }),
    });
    const seen = (text: string): Inspection => ({ segments: [], connections: [], server: null, log: [{ seq: 1, atMs: 0, text }] });
    store.getState().select(1);
    const older = store.getState().inspect(1);
    const newer = store.getState().inspect(1);
    answers[1]?.resolve(seen("newer"));
    await newer;
    answers[0]?.resolve(seen("older"));
    await older;
    expect(store.getState().inspection?.data?.log[0]?.text).toBe("newer");

    store.getState().select(2);
    const other = store.getState().inspect(1);
    answers[2]?.resolve(seen("not shown"));
    await other;
    expect(store.getState().inspection?.data?.log[0]?.text).toBe("newer");

    const gone = store.getState().inspect(2);
    answers[3]?.reject(new BackendError("notFound", "there is no download 2"));
    await gone;
    expect(store.getState().notice).toBeNull();
    const broken = store.getState().inspect(2);
    answers[4]?.reject(new BackendError("internal", "the run lock is poisoned"));
    await broken;
    expect(store.getState().notice).toBe("the run lock is poisoned");
  });

  it("pauses and resumes a whole view, past the view and the search on screen", async () => {
    const { store } = await ready();
    store.getState().setView("done");
    store.getState().setSearch("fonts");
    await store.getState().pauseIn("active");
    const state = (name: string) => store.getState().items.find((d) => d.name === name)?.state;
    expect(["fedora.iso", "blender.tar.xz", "talk.mp4"].map(state)).toEqual(["paused", "paused", "paused"]);
    await store.getState().resumeIn("all", "failed");
    expect(state("shard.parquet")).not.toBe("failed");
    expect(state("talk.mp4"), "a retry leaves the paused alone").toBe("paused");
    await store.getState().resumeIn("active", "paused");
    expect(["fedora.iso", "blender.tar.xz", "talk.mp4"].map(state)).not.toContain("paused");
  });

  it("names a failed Pause all or Resume all, after it reloads what did change", async () => {
    const backend = createMockBackend({ seed: showcase });
    const store = createDownloadsStore(backend);
    await store.getState().init();
    const reload = vi.spyOn(store.getState(), "reload");
    backend.pauseAll = () => Promise.reject(new BackendError("internal", "the disk is full"));
    backend.resumeAll = () => Promise.reject(new BackendError("internal", "the run lock is poisoned"));
    await store.getState().pauseAll();
    expect(store.getState().notice).toBe("couldn't pause every download: the disk is full");
    await store.getState().resumeAll();
    expect(store.getState().notice).toBe("couldn't resume every download: the run lock is poisoned");
    expect(reload).toHaveBeenCalledTimes(2);
  });

  it("leaves a menu that opened during a slow bulk action open", async () => {
    const { backend, store } = await ready();
    let settle: () => void = () => undefined;
    const real = createMockBackend({ seed: showcase });
    backend.pause = (id) =>
      new Promise((resolve) => {
        settle = () => {
          void real.pause(id).then(resolve);
        };
      });
    const pausing = store.getState().pauseIn("archive");
    store.getState().openMenu({ x: 1, y: 2 }, { kind: "status" });
    settle();
    await pausing;
    expect(store.getState().menu?.on, "the late answer leaves the newer menu").toEqual({ kind: "status" });
  });

  it("pauses and resumes All and Active with the library's own Pause all and Resume all", async () => {
    const { backend, store } = await ready();
    const pauseAll = vi.spyOn(backend, "pauseAll");
    const resumeAll = vi.spyOn(backend, "resumeAll");
    await store.getState().pauseIn("archive");
    expect(pauseAll, "a type pauses its own, one by one").not.toHaveBeenCalled();
    await store.getState().pauseIn("all");
    await store.getState().pauseIn("active");
    expect(pauseAll).toHaveBeenCalledTimes(2);
    await store.getState().resumeIn("all", "failed");
    expect(resumeAll, "Resume all leaves the failed").not.toHaveBeenCalled();
    await store.getState().resumeIn("active", "paused");
    expect(resumeAll).toHaveBeenCalledTimes(1);
  });

  it("closes only a menu of the kinds it names", async () => {
    const { store } = await ready();
    store.getState().openMenu({ x: 1, y: 2 }, { kind: "view", view: "done" });
    store.getState().closeMenu(["rows", "columns"]);
    expect(store.getState().menu?.on).toEqual({ kind: "view", view: "done" });
    store.getState().closeMenu(["view"]);
    expect(store.getState().menu).toBeNull();
    store.getState().openMenu({ x: 1, y: 2, end: true }, { kind: "status" });
    store.getState().closeMenu();
    expect(store.getState().menu).toBeNull();
  });

  it("marks with Ctrl, a range with Shift and all, and a plain select takes one", async () => {
    const { store } = await ready();
    const id = (name: string) => store.getState().items.find((d) => d.name === name)?.id ?? -1;
    const names = () => {
      const { items, marked } = store.getState();
      return marked.map((m) => items.find((d) => d.id === m)?.name);
    };
    store.getState().select(id("fedora.iso"));
    store.getState().toggleMark(id("talk.mp4"));
    expect(names()).toEqual(["fedora.iso", "talk.mp4"]);
    expect(store.getState().selected).toBe(id("talk.mp4"));

    store.getState().markTo(id("shard.parquet"));
    expect(names()).toEqual(["talk.mp4", "fonts.zip", "shard.parquet"]);
    store.getState().toggleMark(id("fonts.zip"));
    expect(names()).toEqual(["talk.mp4", "shard.parquet"]);
    expect(store.getState().selected).toBe(id("shard.parquet"));

    store.getState().select(id("fedora.iso"));
    store.getState().step(1, true);
    store.getState().step(1, true);
    expect(names()).toEqual(["fedora.iso", "blender.tar.xz", "talk.mp4"]);
    store.getState().step(-1);
    expect(names()).toEqual(["blender.tar.xz"]);

    store.getState().markAll();
    expect(names()).toHaveLength(5);
    store.getState().setView("done");
    expect(store.getState().marked).toEqual([]);
  });

  it("pauses the waiting ones first, moves the queue in order, and words the failures", async () => {
    const queue = [
      { url: "https://example.org/run.iso", state: "downloading" as const, progress: 0.2 },
      { url: "https://example.org/q1.iso", state: "queued" as const },
      { url: "https://example.org/q2.iso", state: "queued" as const },
      { url: "https://example.org/q3.iso", state: "queued" as const },
    ];
    const backend = createMockBackend({ seed: queue });
    const paused: number[] = [];
    const store = createDownloadsStore({
      ...backend,
      pause: (id) => {
        paused.push(id);
        return backend.pause(id);
      },
      resume: (id) => Promise.reject(new BackendError("engine", `download ${String(id)} can't resume`)),
    });
    await store.getState().init();
    const id = (name: string) => store.getState().items.find((d) => d.name === name)?.id ?? -1;
    const queued = () =>
      store
        .getState()
        .items.filter((d) => d.state === "queued")
        .sort((a, b) => a.position - b.position)
        .map((d) => d.name);

    await store.getState().moveMany([id("q2.iso"), id("q3.iso")], "first");
    expect(queued()).toEqual(["q2.iso", "q3.iso", "q1.iso"]);
    await store.getState().moveMany([id("q2.iso"), id("run.iso")], "last");
    expect(queued()).toEqual(["q3.iso", "q1.iso", "q2.iso"]);

    await store.getState().moveNextTo([id("q1.iso"), id("q2.iso")], id("q3.iso"), false);
    expect(queued()).toEqual(["q1.iso", "q2.iso", "q3.iso"]);
    await store.getState().moveNextTo([id("q1.iso"), id("q2.iso")], id("q3.iso"), true);
    expect(queued()).toEqual(["q3.iso", "q1.iso", "q2.iso"]);
    await store.getState().moveOne(id("q2.iso"), "up");
    expect(queued()).toEqual(["q3.iso", "q2.iso", "q1.iso"]);

    await store.getState().pauseMany([id("run.iso"), id("q1.iso")]);
    expect(paused).toEqual([id("q1.iso"), id("run.iso")]);

    await store.getState().resumeMany([id("run.iso"), id("q1.iso")]);
    expect(store.getState().notice).toBe(`couldn't resume 2 downloads: download ${String(id("run.iso"))} can't resume`);
  });

  it("removes only the marked downloads that the view shows, with their files when asked", async () => {
    const { backend, store } = await ready();
    const removed: [number, boolean][] = [];
    const remove = backend.remove.bind(backend);
    const watched = createDownloadsStore({
      ...backend,
      remove: (id, deleteFile) => {
        removed.push([id, deleteFile]);
        return remove(id, deleteFile);
      },
    });
    await watched.getState().init();
    const id = (name: string) => store.getState().items.find((d) => d.name === name)?.id ?? -1;
    watched.getState().select(id("fedora.iso"));
    watched.getState().toggleMark(id("fonts.zip"));
    watched.getState().setSearch("fonts");
    await vi.waitFor(() => {
      expect(watched.getState().matches).not.toBeNull();
    });
    watched.getState().askRemove(watched.getState().marked);
    expect(watched.getState().removing).toHaveLength(2);

    await watched.getState().removeMany(watched.getState().marked, true);
    expect(removed).toEqual([[id("fonts.zip"), true]]);
    expect(watched.getState().removing).toBeNull();
    expect(watched.getState().marked).toEqual([]);
    expect(watched.getState().items.map((d) => d.name)).not.toContain("fonts.zip");
  });

  it("keeps a panel answer only for the download on screen, and a save leaves another's load", async () => {
    const backend = createMockBackend({ seed: showcase });
    const headers: ((headers: Headers) => void)[] = [];
    const views: ((view: TorrentView | null) => void)[] = [];
    const store = createDownloadsStore({
      ...backend,
      headers: () =>
        new Promise<Headers>((resolve) => {
          headers.push(resolve);
        }),
      torrentView: () =>
        new Promise<TorrentView | null>((resolve) => {
          views.push(resolve);
        }),
      chooseFiles: () => Promise.resolve(null),
    });
    await store.getState().init();
    const id = (name: string) => store.getState().items.find((d) => d.name === name)?.id ?? -1;
    const [a, b] = [id("blender.tar.xz"), id("talk.mp4")];

    store.getState().select(a);
    const loadA = store.getState().loadHeaders(a);
    store.getState().select(b);
    headers[0]?.({ referrer: "https://a.example/", userAgent: null, hasCookies: false });
    await loadA;
    expect(store.getState().headers, "A is not on screen any more").toBeNull();

    const loadB = store.getState().loadTorrent(b);
    await store.getState().chooseFiles(a, [0]);
    const view: TorrentView = { files: [], peers: [], uploaded: 0, peersLive: 0, peersSeen: 0 };
    views[0]?.(view);
    await loadB;
    expect(store.getState().torrent, "a save for A leaves B's load").toEqual({ id: b, data: view });
  });

  it("steps through the visible downloads and stops at the ends", async () => {
    const { store } = await ready();
    const names = () => store.getState().items.find((d) => d.id === store.getState().selected)?.name;
    store.getState().setView("active");
    store.getState().step(1);
    expect(names()).toBe("fedora.iso");
    store.getState().step(1);
    store.getState().step(1);
    store.getState().step(1);
    expect(names()).toBe("talk.mp4");
    store.getState().step(-1);
    expect(names()).toBe("blender.tar.xz");
    store.getState().select(null);
    store.getState().step(-1);
    expect(names()).toBe("talk.mp4");
  });

  it("keeps a scheme change that arrives while the first read is pending", async () => {
    const backend = createMockBackend({ colorScheme: "light" });
    let answer: (scheme: "light" | "dark" | null) => void = () => undefined;
    let asked: () => void = () => undefined;
    const reading = new Promise<void>((resolve) => {
      asked = resolve;
    });
    const store = createDownloadsStore({
      ...backend,
      systemColorScheme: () =>
        new Promise((resolve) => {
          answer = resolve;
          asked();
        }),
    });
    const started = store.getState().init();
    await reading;
    backend.setColorScheme("dark");
    answer("light");
    await started;
    expect(store.getState().systemScheme).toBe("dark");
  });

  it("shows a notice the backend sends, until it stops listening", async () => {
    const { backend, store, stop } = await ready();
    backend.notice("couldn't resume a download: the server refused");
    expect(store.getState().notice).toBe("couldn't resume a download: the server refused");
    store.getState().dismissNotice();
    stop();
    backend.notice("another");
    expect(store.getState().notice).toBeNull();
  });

  it("says why notices can't be followed, and still loads", async () => {
    const backend = createMockBackend({ seed: showcase });
    const store = createDownloadsStore({ ...backend, onNotice: () => Promise.reject(new Error("the event bus is closed")) });
    await store.getState().init();
    expect(store.getState()).toMatchObject({ status: "ready", notice: "the event bus is closed" });
  });

  it("records an error instead of throwing when the backend refuses", async () => {
    const { store } = await ready();
    await store.getState().resume(999);
    expect(store.getState().notice).toMatch(/no download 999/);
  });
});
