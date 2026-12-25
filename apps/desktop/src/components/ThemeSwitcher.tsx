import { Laptop, Moon, Sun } from "lucide-react";
import { moveDirectionalFocus } from "./keyboardNavigation";
import type { ThemeMode } from "../ipc/types";
import { useAppStore } from "../store/useAppStore";

const THEME_OPTIONS: ReadonlyArray<{
  mode: ThemeMode;
  label: string;
  Icon: typeof Laptop;
}> = [
  { mode: "system", label: "随系统", Icon: Laptop },
  { mode: "light", label: "白肤", Icon: Sun },
  { mode: "dark", label: "黑肤", Icon: Moon },
];

export function ThemeSwitcher() {
  const theme = useAppStore((s) => s.settings.theme);
  const setTheme = useAppStore((s) => s.setTheme);

  return (
    <div className="ll-segmented" role="radiogroup" aria-label="外观主题"
      onKeyDown={(e) => moveDirectionalFocus(e, '[role="radio"]', true)}>
      {THEME_OPTIONS.map(({ mode, label, Icon }) => {
        const active = theme === mode;
        return (
          <button
            key={mode}
            type="button"
            role="radio"
            aria-checked={active}
            tabIndex={active ? 0 : -1}
            className={`ll-segmented-btn${active ? " is-active" : ""}`}
            onClick={() => void setTheme(mode)}
          >
            <Icon size={14} strokeWidth={1.75} aria-hidden="true" />
            <span>{label}</span>
          </button>
        );
      })}
    </div>
  );
}
