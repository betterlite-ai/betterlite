import { expect, test } from "@playwright/test";
import { uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";

test("DISABLE_ADMIN_UI keeps the login page and replaces the form with the notice", async ({ page }) => {
  const watch = watchPage(page);
  await page.goto(uiPath("login/"));
  await expect(page).toHaveTitle(/betterlite/);
  await expect(page.getByText("Admin UI Disabled")).toBeVisible();
  await expect(page.getByRole("heading", { level: 2, name: "betterlite" })).toBeVisible();
  await expect(page.getByPlaceholder("Enter your username")).toHaveCount(0);
  expectClean(watch);
});
