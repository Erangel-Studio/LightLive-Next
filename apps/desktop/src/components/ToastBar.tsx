import { useAppStore } from "../store/useAppStore";

export function ToastBar() {
  const toast = useAppStore((s) => s.toast);

  if (!toast) return null;

  return (
    <div
      className={`ll-toast tone-${toast.tone}`}
      role="status"
      aria-live="polite"
      data-testid="ll-toast"
    >
      <span>{toast.message}</span>
    </div>
  );
}
