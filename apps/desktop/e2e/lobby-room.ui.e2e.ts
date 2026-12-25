import { expect, test } from "@playwright/test";

// Browser-only mock IPC. These tests cover real DOM interactions and layout;
// they deliberately do not claim a native WebRTC or OS permission test.
test("lobby validation, theme and room/chat exit through user entry points", async ({ page }) => {
  await page.goto("/");
  const key = page.getByLabel(/^房间密钥/);
  const join = page.getByRole("button", { name: "进入房间", exact: true });
  await expect(join).toBeVisible();
  await key.fill("123");
  await join.click();
  await expect(page.getByRole("alert")).toContainText("房间密钥至少需要 6 位字符");
  await page.getByRole("radio", { name: "黑肤" }).click();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await page.getByRole("radio", { name: "白肤" }).click();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await key.fill("SYNTHETIC-E2E");
  await join.click();
  await expect(page.getByRole("button", { name: "退出房间", exact: true })).toBeVisible();
  const chat = page.getByRole("textbox", { name: "聊天消息输入框" });
  await chat.fill("browser e2e sentinel");
  await chat.press("Enter");
  await expect(page.getByLabel("临时聊天消息列表")).toContainText("browser e2e sentinel");
  await page.getByRole("button", { name: "退出房间", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "确认退出" }).click();
  await expect(join).toBeVisible();
  await expect(key).toHaveValue("");
  await key.fill("SYNTHETIC-E2E");
  await join.click();
  await expect(page.getByLabel("临时聊天消息列表")).not.toContainText("browser e2e sentinel");
});

test("minimum-width controls remain clickable and immersive controls are not hidden by chat or keyboard idle", async ({ page }) => {
  await page.setViewportSize({ width: 960, height: 640 });
  await page.goto("/");
  const theme = page.getByRole("radio", { name: "白肤", exact: true });
  await theme.click();
  await theme.focus();
  await page.keyboard.press("ArrowRight");
  await expect(page.getByRole("radio", { name: "黑肤", exact: true })).toBeFocused();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  await page.locator("#ll-room-key-input").fill("SYNTHETIC-UI-REGRESSION-KEY");
  await page.getByRole("button", { name: "进入房间", exact: true }).click();
  await page.getByRole("button", { name: "退出房间", exact: true }).waitFor();

  // Actual hit testing proves buttons are not covered by the adjacent actions.
  const reveal = page.getByRole("button", { name: "显示房间密钥（10秒后自动隐藏）" });
  await reveal.click();
  const hide = page.getByRole("button", { name: "隐藏房间密钥", exact: true });
  const copy = page.getByRole("button", { name: "复制房间密钥", exact: true });
  for (const control of [hide, copy]) {
    expect(await control.evaluate((node) => {
      const r = node.getBoundingClientRect();
      return r.width >= 28 && r.height >= 28 &&
        node.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2));
    })).toBe(true);
  }
  await hide.click();
  await page.getByRole("button", { name: "房间工具" }).click();
  await expect(page.getByTestId("topbar-invite-btn")).toBeVisible();
  await expect(page.getByTestId("topbar-gamepad-btn")).toBeDisabled();
  await page.keyboard.press("Escape");

  const presets = page.getByRole("button", { name: "选择发送画质预设" });
  await presets.click();
  const selectedPreset = page.getByRole("menuitemradio", { checked: true });
  await selectedPreset.focus();
  await page.keyboard.press("End");
  await expect(page.getByRole("menuitemradio").last()).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("menu")).not.toBeVisible();

  await page.getByRole("button", { name: /共享屏幕 ·/ }).click();
  const selectedSource = page.getByRole("radio", { checked: true });
  await selectedSource.focus();
  await page.keyboard.press("ArrowRight");
  await expect(page.getByRole("radio").nth(1)).toBeFocused();
  await expect(page.getByRole("radio").nth(1)).toHaveAttribute("aria-checked", "true");
  await page.getByRole("button", { name: "开始共享", exact: true }).click();

  await page.getByRole("button", { name: "画面全屏 (F)", exact: true }).click();
  await page.getByTestId("fullscreen-stage-root").waitFor();
  const hud = page.getByTestId("fullscreen-hud");
  await page.mouse.move(20, 50);
  await expect(hud).toHaveClass(/is-hidden/, { timeout: 5000 });
  // Tab sees the HUD again and the focused control remains visible after idle.
  await page.keyboard.press("Tab");
  for (let i = 0; i < 10 && !(await hud.evaluate((node) => node.contains(document.activeElement))); i++) {
    await page.keyboard.press("Tab");
  }
  await expect(hud).not.toHaveClass(/is-hidden/);
  await page.waitForTimeout(2700);
  await expect(hud).not.toHaveClass(/is-hidden/);

  await page.getByRole("button", { name: "聊天", exact: true }).click();
  const exitFullscreen = page.getByRole("button", { name: "退出全屏 (F)", exact: true });
  for (const width of [960, 1280, 1920]) {
    await page.setViewportSize({ width, height: 800 });
    expect(await exitFullscreen.evaluate((node) => {
      const r = node.getBoundingClientRect();
      return node.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2));
    })).toBe(true);
  }
  await exitFullscreen.click();
  await expect(page.getByRole("button", { name: "退出房间", exact: true })).toBeVisible();
});
