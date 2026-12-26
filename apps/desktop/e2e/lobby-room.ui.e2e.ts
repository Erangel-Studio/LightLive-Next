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
  const toast = page.getByTestId("ll-toast");
  await expect(toast).toContainText("屏幕共享已开启");
  expect(await toast.evaluate((node) => {
    const rect = node.getBoundingClientRect();
    const hudRect = document.querySelector(".ll-fullscreen-hud")!.getBoundingClientRect();
    return rect.bottom <= hudRect.top && getComputedStyle(node).pointerEvents === "none"
      && node.getAttribute("data-theme") === "dark";
  })).toBe(true);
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

test("chat history returns to latest and unread notice stays inside the list; failed thumbnail is actionable", async ({ page }) => {
  await page.setViewportSize({ width: 960, height: 640 });
  await page.goto("/");
  await page.locator("#ll-room-key-input").fill("SYNTHETIC-CHAT-UI");
  await page.getByRole("button", { name: "进入房间", exact: true }).click();
  const input = page.getByRole("textbox", { name: "聊天消息输入框" });
  await input.waitFor();
  const list = page.getByRole("log", { name: "临时聊天消息列表" });
  for (let i = 0; i < 15; i++) {
    await input.fill(`Synthetic chat ${i} — ${"long body ".repeat(20)}`);
    await input.press("Enter");
    await expect(input).toHaveValue("");
  }
  const bottomDistance = () => list.evaluate((node) => node.scrollHeight - node.clientHeight - node.scrollTop);
  await expect.poll(bottomDistance).toBeLessThan(3);
  await page.getByRole("button", { name: "收起右侧协作栏", exact: true }).click();
  await page.getByRole("button", { name: "展开右侧协作栏", exact: true }).click();
  await expect.poll(bottomDistance).toBeLessThan(3);

  await list.evaluate((node) => { node.scrollTop = 0; });
  await expect.poll(() => list.evaluate((node) => node.scrollTop)).toBe(0);
  // Wait for the browser scroll event before sending another message.
  await page.waitForTimeout(100);
  await input.fill("a new message while reading history");
  await input.press("Enter");
  const unread = page.getByRole("button", { name: /有 1 条新消息/ });
  await expect(unread).toBeVisible();
  expect(await unread.evaluate((node) => {
    const rect = node.getBoundingClientRect();
    const listRect = node.parentElement!.getBoundingClientRect();
    const composer = document.querySelector(".ll-chat-composer")!.getBoundingClientRect();
    return rect.bottom <= composer.top && rect.bottom <= listRect.bottom &&
      node.contains(document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2));
  })).toBe(true);
  await unread.click();
  await expect.poll(bottomDistance).toBeLessThan(3);

  // The browser mock stores only metadata, so its native thumbnail URI intentionally fails.
  // This tests the real visual fallback without contacting a room or sending a real image.
  await page.locator("input[type=file]").setInputFiles({
    name: "synthetic.png",
    mimeType: "image/png",
    buffer: Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9WlZ9kAAAAAASUVORK5CYII=", "base64"),
  });
  const image = page.getByRole("button", { name: /查看大图：/ });
  await expect(image).toBeVisible();
  await expect(page.getByText("缩略图暂不可用，点击查看原图")).toBeVisible();
  expect(await image.evaluate((node) => {
    const r = node.getBoundingClientRect();
    return r.width >= 28 && r.height >= 28 && r.height <= 180;
  })).toBe(true);
  await image.click();
  await expect(page.getByRole("dialog")).toBeVisible();
  await expect(page.getByText("暂时无法加载图片预览")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).not.toBeVisible();
});

test("denied recording permission is recoverable from the source picker without accidental sharing", async ({ page }) => {
  await page.setViewportSize({ width: 960, height: 640 });
  // This is a macOS permission scenario, even when the browser test runs on
  // Linux CI. The browser IPC mock derives its platform from navigator.platform.
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "platform", { value: "MacIntel", configurable: true });
  });
  await page.goto("/");
  // Test-only browser IPC seam: all inputs and outputs are synthetic. This
  // checks actual rendered interactions, not a macOS TCC or capture result.
  await page.evaluate(async () => {
    const modulePath = "/src/ipc/client.ts";
    const { ipcClient } = await import(modulePath);
    let allowed = false;
    ipcClient.permCheckAll = async () => ({ mic: "granted", accessibility: "unknown", screen: allowed ? "granted" : "denied" });
    ipcClient.permRequestScreen = async () => {
      allowed = true;
      return "granted";
    };
  });

  await page.locator("#ll-room-key-input").fill("SYNTHETIC-PERMISSION-E2E");
  await page.getByRole("button", { name: "进入房间", exact: true }).click();
  await page.getByRole("button", { name: /共享屏幕 ·/ }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("alert")).toContainText("当前运行的 LightLive 未获得屏幕录制权限");
  const start = dialog.getByRole("button", { name: "开始共享", exact: true });
  const request = dialog.getByRole("button", { name: "申请屏幕录制权限", exact: true });
  await expect(start).toBeDisabled();
  await expect(dialog.getByRole("radio")).toHaveCount(0);
  await expect(dialog.getByText(/完全退出应用后重新打开/)).toBeVisible();
  for (const control of [request, dialog.getByRole("button", { name: "前往系统设置" }), dialog.getByRole("button", { name: "重新检测权限" })]) {
    expect(await control.evaluate((node) => {
      const r = node.getBoundingClientRect();
      return r.width > 0 && r.height > 0 &&
        node.contains(document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2));
    })).toBe(true);
  }
  await request.click();
  await expect(dialog.getByRole("radio", { checked: true })).toBeVisible();
  await expect(start).toBeEnabled();
  await expect(dialog).toBeVisible(); // granting permissions never starts sharing
  await start.click();
  await expect(page.getByRole("button", { name: "停止共享", exact: true })).toBeVisible();
});

test("active sender can switch 4K, 1440p and 1080p without leaving room", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto("/");
  await page.locator("#ll-room-key-input").fill("SYNTHETIC-SENDER-PRESET");
  await page.getByRole("button", { name: "进入房间", exact: true }).click();
  await page.getByRole("button", { name: /共享屏幕 ·/ }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("radio", { checked: true })).toBeVisible();
  await dialog.getByRole("button", { name: "开始共享", exact: true }).click();
  const sender = page.getByRole("combobox", { name: "当前发送画质" });
  await expect(sender).toBeVisible();
  for (const [preset, geometry] of [
    ["ultra_4k60", "3840×2160 · 60fps"],
    ["high_1440p60", "2560×1440 · 60fps"],
    ["game_1080p60", "1920×1080 · 60fps"],
  ]) {
    await sender.selectOption(preset);
    await expect(sender).toHaveValue(preset);
    await expect(page.getByText(geometry, { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "停止共享", exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "退出房间", exact: true })).toBeVisible();
  }
});
