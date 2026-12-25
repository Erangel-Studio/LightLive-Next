import type { KeyboardEvent } from "react";

/** Arrow/Home/End navigation for custom radio groups and menu choices. */
export function moveDirectionalFocus(
  event: KeyboardEvent<HTMLElement>,
  selector: string,
  selectOnMove: boolean,
) {
  const keys = ["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End"];
  if (!keys.includes(event.key)) return;
  const items = Array.from(event.currentTarget.querySelectorAll<HTMLButtonElement>(selector))
    .filter((item) => !item.disabled && item.getAttribute("aria-disabled") !== "true");
  if (items.length === 0) return;
  const current = items.indexOf(document.activeElement as HTMLButtonElement);
  const next = event.key === "Home" ? 0 : event.key === "End" ? items.length - 1
    : event.key === "ArrowLeft" || event.key === "ArrowUp"
      ? (current < 0 ? items.length - 1 : (current - 1 + items.length) % items.length)
      : (current + 1) % items.length;
  event.preventDefault();
  items[next].focus();
  if (selectOnMove) items[next].click();
}
