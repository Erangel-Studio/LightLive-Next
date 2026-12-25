import { useAppStore } from "../store/useAppStore";

export function ToastBar() {
  const toast = useAppStore((s) => s.toast);
  const sharing = useAppStore((s) => s.snapshot.coord?.share.status === "active");
  const fullscreen = useAppStore((s) => s.isFullscreen);
  const drawerOpen = useAppStore((s) => s.fullscreenChatOpen);
  const statsOpen = useAppStore((s) => s.fullscreenStatsOpen);

  if (!toast) return null;

  return (
    <div
      className={`ll-toast tone-${toast.tone}${sharing ? " is-sharing" : ""}${fullscreen ? " is-fullscreen" : ""}${fullscreen && drawerOpen ? " has-chat" : ""}${fullscreen && statsOpen ? " has-stats" : ""}`}
      data-theme={fullscreen ? "dark" : undefined}
      role="status"
      aria-live="polite"
      data-testid="ll-toast"
    >
      <span>{toast.message}</span>
    </div>
  );
}
