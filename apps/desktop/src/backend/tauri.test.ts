import { beforeEach, describe, expect, it, vi } from "vitest";

const invoke = vi.fn();
const listen = vi.fn();
const getCurrentWindow = vi.fn();

vi.mock("@tauri-apps/api/core", () => ({ invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen }));
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow }));

const { NOTICE_EVENT, PROGRESS_EVENT, tauriBackend } = await import("./tauri");
const { BackendError } = await import("./backend");

describe("tauri backend", () => {
  beforeEach(() => {
    invoke.mockReset().mockResolvedValue(undefined);
    listen.mockReset().mockResolvedValue(() => undefined);
  });

  it("calls the Rust commands by name with camelCase arguments", async () => {
    await tauriBackend.list();
    await tauriBackend.search("fedora iso");
    await tauriBackend.diskFree();
    await tauriBackend.add("https://example.org/a.iso");
    await tauriBackend.add("https://example.org/b.iso", "/data");
    await tauriBackend.add("https://example.org/c.iso", "/data", { paused: true, first: false, connections: 4, speedLimit: null, name: null, referrer: null, cookies: null, userAgent: null });
    await tauriBackend.setOptions(3, 2, 1024);
    await tauriBackend.rename(3, "mine.iso");
    await tauriBackend.headers(3);
    await tauriBackend.torrentView(3);
    await tauriBackend.chooseFiles(3, [0, 2]);
    await tauriBackend.setHeaders(3, null, { kind: "keep" }, "Mozilla/5.0");
    await tauriBackend.chooseFolder("/data");
    await tauriBackend.pause(3);
    await tauriBackend.resume(3);
    await tauriBackend.pauseAll();
    await tauriBackend.resumeAll();
    await tauriBackend.remove(3, true);
    await tauriBackend.openFile(3);
    await tauriBackend.openWith(3);
    await tauriBackend.showInFolder(3);
    await tauriBackend.events(3);
    await tauriBackend.inspect(3);
    await tauriBackend.settings();
    const settings = { downloadDir: "/d", connections: 8, speedLimit: null, appearance: "system" as const, excludedSites: [], confirmCaptures: true, maxActive: 3, schedule: null, slowHours: null, savedViews: [], columns: [], sort: null, widths: {} };
    await tauriBackend.updateSettings(settings);
    await tauriBackend.chooseDownloadFolder();
    await tauriBackend.systemColorScheme();

    expect(invoke.mock.calls).toEqual([
      ["list_downloads", undefined],
      ["search_downloads", { query: "fedora iso" }],
      ["disk_free", undefined],
      ["add_download", { url: "https://example.org/a.iso", dir: null, options: null }],
      ["add_download", { url: "https://example.org/b.iso", dir: "/data", options: null }],
      ["add_download", { url: "https://example.org/c.iso", dir: "/data", options: { paused: true, first: false, connections: 4, speedLimit: null, name: null, referrer: null, cookies: null, userAgent: null } }],
      ["set_download_options", { id: 3, connections: 2, speedLimit: 1024 }],
      ["rename_download", { id: 3, name: "mine.iso" }],
      ["download_headers", { id: 3 }],
      ["torrent_view", { id: 3 }],
      ["choose_torrent_files", { id: 3, files: [0, 2] }],
      ["set_download_headers", { id: 3, referrer: null, cookies: { kind: "keep" }, userAgent: "Mozilla/5.0" }],
      ["choose_folder", { from: "/data" }],
      ["pause_download", { id: 3 }],
      ["resume_download", { id: 3 }],
      ["pause_all_downloads", undefined],
      ["resume_all_downloads", undefined],
      ["remove_download", { id: 3, deleteFile: true }],
      ["open_file", { id: 3 }],
      ["open_file_with", { id: 3 }],
      ["show_in_folder", { id: 3 }],
      ["download_events", { id: 3 }],
      ["inspect_download", { id: 3 }],
      ["get_settings", undefined],
      ["update_settings", { settings }],
      ["choose_download_folder", undefined],
      ["system_color_scheme", undefined],
    ]);
  });

  it("passes each progress event's payload to the listener", async () => {
    const seen: unknown[] = [];
    await tauriBackend.onProgress((batch) => seen.push(batch));
    const [event, handler] = listen.mock.calls[0] as [string, (e: { payload: unknown }) => void];
    expect(event).toBe(PROGRESS_EVENT);
    handler({ payload: { seq: 1, updates: [], settled: [], revision: 0, error: null } });
    expect(seen).toEqual([{ seq: 1, updates: [], settled: [], revision: 0, error: null }]);
  });

  it("passes each notice's message to the listener", async () => {
    const seen: string[] = [];
    await tauriBackend.onNotice((message) => seen.push(message));
    const [event, handler] = listen.mock.calls[0] as [string, (e: { payload: string }) => void];
    expect(event).toBe(NOTICE_EVENT);
    handler({ payload: "couldn't pause a download: disk full" });
    expect(seen).toEqual(["couldn't pause a download: disk full"]);
  });

  it("turns a command's error into a BackendError with its kind", async () => {
    invoke.mockRejectedValueOnce({ kind: "notFound", message: "there is no download 9" });
    const error: unknown = await tauriBackend.pause(9).catch((e: unknown) => e);
    expect(error).toBeInstanceOf(BackendError);
    expect(error).toMatchObject({ kind: "notFound", message: "there is no download 9" });
  });

  it.each([
    ["onProgress", () => tauriBackend.onProgress(() => undefined)],
    ["onNotice", () => tauriBackend.onNotice(() => undefined)],
    ["onColorScheme", () => tauriBackend.onColorScheme(() => undefined)],
    ["onCaptures", () => tauriBackend.onCaptures(() => undefined)],
    ["onFocusDownload", () => tauriBackend.onFocusDownload(() => undefined)],
  ])("turns %s's error into a BackendError", async (_, subscribe) => {
    listen.mockRejectedValueOnce("event.listen not allowed");
    const error: unknown = await subscribe().catch((e: unknown) => e);
    expect(error).toBeInstanceOf(BackendError);
    expect(error).toMatchObject({ kind: "internal", message: "event.listen not allowed" });
  });

  it.each(["minimize", "toggleMaximize", "close", "startResize", "isMaximized", "onMaximized"] as const)(
    "turns the window's %s error into a BackendError",
    async (name) => {
      const refuse = () => Promise.reject(new Error("window not allowed"));
      getCurrentWindow.mockReturnValue({ minimize: refuse, toggleMaximize: refuse, close: refuse, startResizeDragging: refuse, isMaximized: refuse, onResized: refuse });
      const controls = tauriBackend.windowControls;
      const run = {
        minimize: () => controls?.minimize(),
        toggleMaximize: () => controls?.toggleMaximize(),
        close: () => controls?.close(),
        startResize: () => controls?.startResize("North"),
        isMaximized: () => controls?.isMaximized(),
        onMaximized: () => controls?.onMaximized(() => undefined),
      }[name];
      const error: unknown = await run()?.catch((e: unknown) => e);
      expect(error).toBeInstanceOf(BackendError);
      expect(error).toMatchObject({ kind: "internal", message: "window not allowed" });
    },
  );
});
