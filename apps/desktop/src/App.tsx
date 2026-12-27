import { type ReactNode, useEffect } from "react";

import { AddDialog } from "./components/AddDialog";
import { CaptureSheet } from "./components/CaptureSheet";
import { CommandBar } from "./components/CommandBar";
import { ContextMenu } from "./components/ContextMenu";
import { DownloadList } from "./components/DownloadList";
import { KeyboardShortcuts } from "./components/KeyboardShortcuts";
import { LinkCapture } from "./components/LinkCapture";
import { RemoveDialog } from "./components/RemoveDialog";
import { ShortcutsDialog } from "./components/ShortcutsDialog";
import { ResizeEdges } from "./components/WindowControls";
import { SettingsPage } from "./components/SettingsPage";
import { Sidebar } from "./components/Sidebar";
import { DownloadsContext, useDownloads } from "./state/context";
import { useTheme } from "./state/theme";
import { type DownloadsStore, modalOpen } from "./state/downloads";
import { focusRow, keepsWebKitMenu } from "./lib/dom";

export function App({ store }: { store: DownloadsStore }) {
  useEffect(() => {
    let stop: (() => void) | undefined;
    let gone = false;
    void store
      .getState()
      .init()
      .then((unsubscribe) => {
        if (gone) unsubscribe();
        else stop = unsubscribe;
      });
    return () => {
      gone = true;
      stop?.();
    };
  }, [store]);

  useEffect(() => {
    const hideWebKitMenu = (event: MouseEvent) => {
      if (!keepsWebKitMenu(event)) event.preventDefault();
    };
    document.addEventListener("contextmenu", hideWebKitMenu);
    return () => {
      document.removeEventListener("contextmenu", hideWebKitMenu);
    };
  }, []);

  return (
    <DownloadsContext value={store}>
      <Frame>
        <Sidebar />
        <Page />
      </Frame>
      <ResizeEdges />
      <AddDialog />
      <RemoveDialog />
      <CommandBar />
      <ShortcutsDialog />
      <LinkCapture />
      <CaptureSheet />
      <ContextMenu />
      <RowFocus />
      <KeyboardShortcuts />
      <Theme />
    </DownloadsContext>
  );
}

// Without the window manager's frame, a thin line keeps the window's edge visible.
function Frame({ children }: { children: ReactNode }) {
  const framed = useDownloads((s) => s.framed && !s.maximized);
  return <div className={`flex h-full bg-bg text-ink ${framed ? "border border-line" : ""}`}>{children}</div>;
}

function Page() {
  const page = useDownloads((s) => s.page);
  return page === "settings" ? <SettingsPage /> : <DownloadList />;
}

// After the dialogs in App, so its effect runs after theirs close them: a dialog that
// closes gives the focus back to what had it, which would take it from the row.
function RowFocus() {
  const id = useDownloads((s) => (modalOpen(s) ? null : s.focusRequest));
  const requestFocus = useDownloads((s) => s.requestFocus);
  useEffect(() => {
    if (id === null) return;
    focusRow(id);
    requestFocus(null);
  }, [id, requestFocus]);
  return null;
}

function Theme() {
  const theme = useTheme();
  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    return () => {
      delete document.documentElement.dataset.theme;
    };
  }, [theme]);
  return null;
}
