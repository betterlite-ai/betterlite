import { expect, test } from "@playwright/test";
import { proxyPath, uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";
import { nextCall, recordCalls, signInAt, succeeded } from "../admin-pages/flows";
import { BERLIN, LOGS, LOG_WINDOW, openLogWindow, requestIds } from "./pages";

test.use({ timezoneId: BERLIN });
test.describe.configure({ mode: "serial", timeout: 300_000 });

test.beforeEach(async ({ page }) => {
  await signInAt(page);
});

test("lists today's request, then B9741's window with its session drawer and a search", async ({ page }) => {
  const watch = watchPage(page);
  const initial = nextCall(page, "GET", LOGS, { page: "1", page_size: "25", group_by_session: "true" });
  await page.goto(uiPath("logs/"));
  const first = await succeeded(initial);
  expect(new URL(first.url()).searchParams.get("sort_by")).toBe("startTime");
  expect(await requestIds(first)).toContain("recent-one");
  await expect(page.locator('[data-row-id="recent-one"]')).toBeVisible();

  const listed = await requestIds(await openLogWindow(page));
  // grouped by session: one row stands for sess-one, and today's row is outside the window
  expect(listed).toContain("two-x");
  expect(listed.filter((id) => id.startsWith("one-"))).toHaveLength(1);
  expect(listed).not.toContain("recent-one");

  const session = nextCall(page, "GET", "/spend/logs/session/ui", { session_id: "sess-one", page_size: "100" });
  // the drawer opens on the session's latest call, read with the window's start as start_date
  const latest = nextCall(page, "GET", "/spend/logs/ui/one-b", { start_date: LOG_WINDOW.start });
  await page.locator('[data-row-id^="one-"]').click();
  expect((await requestIds(await succeeded(session))).sort()).toEqual(["one-a", "one-b"]);
  await succeeded(latest);
  const drawer = page.getByRole("dialog");
  await expect(drawer).toContainText("second question");
  await expect(drawer).toContainText("second answer");
  await expect(drawer.getByRole("button").filter({ hasText: "beta-backend" })).toContainText("12 tok");

  const earlier = nextCall(page, "GET", "/spend/logs/ui/one-a", { start_date: LOG_WINDOW.start });
  await drawer.getByRole("button").filter({ hasText: "30 tok" }).click();
  await succeeded(earlier);
  await expect(drawer).toContainText("first question");
  await expect(drawer).toContainText("first answer");
  await expect(page).toHaveURL(/log_id=one-a/);
  await page.keyboard.press("Escape");
  await expect(drawer).toBeHidden();

  const searched = nextCall(page, "GET", LOGS, { search: "two-x", start_date: LOG_WINDOW.start });
  await page.getByTestId("datatable-search").fill("two-x");
  expect(await requestIds(await succeeded(searched))).toEqual(["two-x"]);
  await expect(page.locator('[data-row-id="two-x"]')).toBeVisible();
  await expect(page.locator('[data-row-id^="one-"]')).toHaveCount(0);
  expectClean(watch);
});

test("opens a log deep link and keeps it after a reload", async ({ page }) => {
  for (const open of [() => page.goto(`${uiPath("logs/")}?log_id=recent-one`), () => page.reload()]) {
    const byId = nextCall(page, "GET", LOGS, { page: "1", page_size: "1", request_id: "recent-one" });
    await open();
    expect(await requestIds(await succeeded(byId))).toEqual(["recent-one"]);
    const drawer = page.getByRole("dialog");
    await expect(drawer).toContainText("what changed today");
    await expect(drawer).toContainText("nothing yet");
  }
});

test("shows audit history as unavailable, with no /audit request and no paid advertisement", async ({ page }) => {
  await page.goto(uiPath("logs/"));
  const calls = recordCalls(page);
  await page.getByRole("tab", { name: "Audit Logs", exact: true }).click();
  const unavailable = page.getByRole("status").filter({ hasText: "Audit log history is unavailable in this build." });
  await expect(unavailable).toBeVisible();
  await expect(page.getByRole("tabpanel").getByText(/enterprise|premium|upgrade/i)).toHaveCount(0);
  expect(calls.filter((call) => call.path === proxyPath("/audit"))).toEqual([]);
});

test("shows tracing's real 501 as its setup state, with no sample traces", async ({ page }) => {
  const probed = nextCall(page, "GET", "/v1/traces");
  await page.goto(`${uiPath("lens/")}?tab=traces`);
  expect((await probed).status()).toBe(501);
  const setup = page.getByTestId("tracing-setup-card");
  await expect(setup.getByRole("status")).toHaveText("Tracing is not enabled");
  await expect(page.getByText("Tracing enabled", { exact: true })).toHaveCount(0);
  await expect(page.getByRole("row")).toHaveCount(0);
});
