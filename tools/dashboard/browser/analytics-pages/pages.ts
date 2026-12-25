import { expect, type Locator, type Page, type Response } from "@playwright/test";
import { readFile } from "fs/promises";
import { dashboard, uiPath } from "../shared/environment";
import {
  dialogNamed,
  listField,
  member,
  nextCall,
  numberField,
  openPageNamed,
  responseField,
  succeeded,
  textField,
  type Invitation,
} from "../admin-pages/flows";

// dashboard_analytics_pages/fixture.rs and daily.rs in tools/dashboard-browser/tests seed these values. The specs run in
// Africa/Lagos, a fixed UTC+1 with no summer time, so the July log window starts at 12:00 UTC and the usage pages
// send timezone=-60 on any date.
export const LAGOS = "Africa/Lagos";
// B9741's request logs: sess-one (one-a, one-b) and two-x on 2026-07-23 UTC, plus recent-one stored at seed time.
export const LOG_WINDOW = {
  from: "2026-07-22T13:00",
  to: "2026-07-23T13:00",
  start: "2026-07-22 12:00:00",
  end: "2026-07-23 12:00:00",
};
// B9742's daily rows: u-one 1.25 and 2.75, u-two 9.00 with one failed request, Team A and tag-a 4.00 each.
export const USAGE_WINDOW = { start_date: "2026-01-14", end_date: "2026-01-16", timezone: "-60" };
export const USAGE_TOTALS = { all: 13, team: 4, member: 9 };
export const MEMBER = { userId: "u-two", email: "two@example.org", key: "two-key" };
export const ONE_KEY = "one-key";
export const LOGS = "/spend/logs/ui";

// The request ids of one /spend/logs/ui or /spend/logs/session/ui page.
export const requestIds = async (response: Response): Promise<string[]> =>
  listField(await response.json(), "data").map((row) => textField(row, "request_id"));

// Switches the request logs to B9741's custom window and returns the page the panel reads for it.
export const openLogWindow = async (page: Page): Promise<Response> => {
  await page.getByRole("button", { name: /Last 24 Hours/ }).click();
  await page.getByRole("button", { name: "Custom Range", exact: true }).click();
  const windowed = nextCall(page, "GET", LOGS, { start_date: LOG_WINDOW.start, end_date: LOG_WINDOW.end });
  const range = page.locator('input[type="datetime-local"]');
  await range.nth(0).fill(LOG_WINDOW.from);
  await range.nth(1).fill(LOG_WINDOW.to);
  return succeeded(windowed);
};

// metadata.total_spend of a daily activity aggregate.
export const totalSpend = async (response: Response): Promise<number> =>
  numberField(member(await response.json(), "metadata"), "total_spend");

// Sets the advanced date picker that the usage and cost optimization pages share, and waits for the aggregate
// request it sends for that window.
export const pickUsageWindow = async (page: Page, route: string, query: Record<string, string> = {}) => {
  const aggregated = nextCall(page, "GET", route, { ...USAGE_WINDOW, ...query });
  await page.locator('[data-slot="advanced-date-picker-trigger"]').first().click();
  const days = page.locator('input[type="date"]');
  await days.nth(0).fill(USAGE_WINDOW.start_date);
  await days.nth(1).fill(USAGE_WINDOW.end_date);
  await page.getByRole("button", { name: "Apply", exact: true }).click();
  return succeeded(aggregated);
};

export interface Download {
  readonly name: string;
  readonly text: string;
}

// The file a click saves, read back from Playwright's download folder.
export const downloadFrom = async (page: Page, trigger: Locator): Promise<Download> => {
  const pending = page.waitForEvent("download");
  await trigger.click();
  const saved = await pending;
  return { name: saved.suggestedFilename(), text: await readFile(await saved.path(), "utf8") };
};

// The JSON events of a text/event-stream body, in order.
export const streamEvents = async (response: Response): Promise<unknown[]> =>
  (await response.text())
    .split("\n")
    .filter((line) => line.startsWith("data: "))
    .map((line): unknown => JSON.parse(line.slice("data: ".length)));

// Opens a seeded user's Reset password action and reads the link its invitation dialog shows.
export const resetLink = async (page: Page, email: string): Promise<Invitation> => {
  await openPageNamed(page, "Internal Users");
  await page.getByRole("row").filter({ hasText: email }).getByRole("button", { name: "Open user actions" }).click();
  const created = nextCall(page, "POST", "/invitation/new");
  await page.getByTestId("user-action-reset-password").click();
  const invitation = await succeeded(created);
  const sent: unknown = invitation.request().postDataJSON();
  const userId = textField(sent, "user_id");
  const id = await responseField(invitation, "id");
  const link = `${dashboard.origin}${uiPath("onboarding")}?invitation_id=${id}&action=reset_password`;
  await expect(dialogNamed(page, "Reset Password Link").getByText(link, { exact: true })).toBeVisible();
  await page.keyboard.press("Escape");
  return { userId, email, link };
};
