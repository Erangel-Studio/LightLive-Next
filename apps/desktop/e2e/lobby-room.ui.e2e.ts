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
