import { invoke } from "@tauri-apps/api/core";
import { type EventCallback, listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";

import {
  type Backend,
  BackendError,
  type CaptureAnswer,
  type ColorScheme,
  type Download,
  type DownloadEvent,
  type Headers,
  type Inspection,
  type Settings,
  type TorrentView,
} from "./backend";

export const PROGRESS_EVENT = "progress";
export const COLOR_SCHEME_EVENT = "color-scheme";
export const NOTICE_EVENT = "notice";
export const CAPTURES_EVENT = "captures";
export const FOCUS_EVENT = "focus-download";

async function guard<T>(action: () => Promise<T>): Promise<T> {
  try {
    return await action();
  } catch (error) {
    throw BackendError.from(error);
  }
}

function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  return guard(() => invoke<T>(command, args));
}

function payloadTo<T>(listener: (payload: T) => void): EventCallback<T> {
  return (event) => {
    listener(event.payload);
  };
}

export const tauriBackend: Backend = {
  list: () => call<Download[]>("list_downloads"),
  add: (url, dir, options) => call<Download>("add_download", { url, dir: dir ?? null, options: options ?? null }),
  setOptions: (id, connections, speedLimit) => call<Download>("set_download_options", { id, connections, speedLimit }),
  rename: (id, name) => call<Download>("rename_download", { id, name }),
  torrentView: (id) => call<TorrentView | null>("torrent_view", { id }),
  chooseFiles: (id, files) => call<TorrentView | null>("choose_torrent_files", { id, files }),
  headers: (id) => call<Headers>("download_headers", { id }),
  setHeaders: (id, referrer, cookies, userAgent) => call<Headers>("set_download_headers", { id, referrer, cookies, userAgent }),
  chooseFolder: (from) => call<string | null>("choose_folder", { from: from ?? null }),
  chooseTorrents: () => call<string[]>("choose_torrents"),
  search: (query) => call<number[]>("search_downloads", { query }),
  diskFree: () => call<number | null>("disk_free"),
  pause: (id) => call("pause_download", { id }),
  resume: (id) => call("resume_download", { id }),
  pauseAll: () => call("pause_all_downloads"),
  resumeAll: () => call("resume_all_downloads"),
  remove: (id, deleteFile) => call("remove_download", { id, deleteFile }),
  place: (id, place) => call("place_download", { id, place }),
  openFile: (id) => call("open_file", { id }),
  openWith: (id) => call("open_file_with", { id }),
  showInFolder: (id) => call("show_in_folder", { id }),
  events: (id) => call<DownloadEvent[]>("download_events", { id }),
  inspect: (id) => call<Inspection | null>("inspect_download", { id }),
  settings: () => call<Settings>("get_settings"),
  updateSettings: (settings) => call("update_settings", { settings }),
  chooseDownloadFolder: () => call<Settings | null>("choose_download_folder"),
  systemColorScheme: () => call<ColorScheme | null>("system_color_scheme"),
  onColorScheme: (listener) => guard(() => listen(COLOR_SCHEME_EVENT, payloadTo(listener))),
  onNotice: (listener) => guard(() => listen(NOTICE_EVENT, payloadTo(listener))),
  onProgress: (listener) => guard(() => listen(PROGRESS_EVENT, payloadTo(listener))),
  pendingCaptures: () => call<Download[]>("pending_captures"),
  answerCapture: (id, answer: CaptureAnswer) => call("answer_capture", { id, answer }),
  onCaptures: (listener) => guard(() => listen(CAPTURES_EVENT, payloadTo(listener))),
  onFocusDownload: (listener) => guard(() => listen(FOCUS_EVENT, payloadTo(listener))),
  windowControls: {
    minimize: () => guard(() => getCurrentWindow().minimize()),
    toggleMaximize: () => guard(() => getCurrentWindow().toggleMaximize()),
    close: () => guard(() => getCurrentWindow().close()),
    startResize: (edge) => guard(() => getCurrentWindow().startResizeDragging(edge)),
    isMaximized: () => guard(() => getCurrentWindow().isMaximized()),
    onMaximized: (listener) =>
      guard(() => {
        const window = getCurrentWindow();
        return window.onResized(() => {
          void window.isMaximized().then(listener, () => undefined);
        });
      }),
  },
};
