import { expect, test, type Page } from "@playwright/test";
import { uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";
import { choose, dialogNamed, member, nextCall, select, signInAt, succeeded } from "../admin-pages/flows";
import { ANSWER, startProvider, type ProviderCall } from "./provider";
import {
  BERLIN,
  MEMBER,
  ONE_KEY,
  USAGE_TOTALS,
  USAGE_WINDOW,
  downloadFrom,
  pickUsageWindow,
  streamEvents,
  totalSpend,
} from "./pages";

test.use({ timezoneId: BERLIN });
test.describe.configure({ mode: "serial", timeout: 300_000 });

// The usage views after Global Usage, each with the entity its daily aggregate is read for.
const ENTITY_VIEWS = [
  { label: "Team Usage", entity: "team" },
  { label: "Tag Usage", entity: "tag" },
  { label: "Organization Usage", entity: "organization" },
  { label: "Customer Usage", entity: "customer" },
  { label: "Agent Usage (A2A)", entity: "agent" },
  { label: "User Usage", entity: "user" },
];

const openUsage = async (page: Page) => {
  await page.goto(uiPath("usage/"));
  const totals = await pickUsageWindow(page, "/user/daily/activity/aggregated");
  expect(new URL(totals.url()).searchParams.has("include_current_utc_day")).toBe(false);
  return totals;
};

test.beforeEach(async ({ page }) => {
  await signInAt(page);
});

test("reads the seeded totals, opens the top key and walks the six entity views", async ({ page }) => {
  const watch = watchPage(page);
  expect(await totalSpend(await openUsage(page))).toBeCloseTo(USAGE_TOTALS.all);
  const topKeys = page.getByText("Top Virtual Keys", { exact: true }).locator("..");
  const topRow = topKeys.getByRole("row").filter({ hasText: MEMBER.key });
  await expect(topRow).toBeVisible();
  const opened = nextCall(page, "GET", "/key/info");
  await topRow.getByRole("button").first().click();
  await succeeded(opened);
  await expect(page.getByRole("heading", { name: MEMBER.key })).toBeVisible();
  await page.keyboard.press("Escape");

  let current = "Global Usage";
  for (const view of ENTITY_VIEWS) {
    const aggregated = nextCall(page, "GET", `/${view.entity}/daily/activity/aggregated`, USAGE_WINDOW);
    await select(page, page.getByRole("combobox").filter({ hasText: current }), view.label);
    await succeeded(aggregated);
    current = view.label;
  }

  await select(page, page.getByRole("combobox").filter({ hasText: current }), "Team Usage");
  const filtered = nextCall(page, "GET", "/team/daily/activity/aggregated", { ...USAGE_WINDOW, team_ids: "team-a" });
  await choose(page, page.getByPlaceholder("Search teams by alias..."), "Team A");
  expect(await totalSpend(await succeeded(filtered))).toBeCloseTo(USAGE_TOTALS.team);
  expectClean(watch);
});

test("downloads a populated daily CSV and a JSON export split by model", async ({ page }) => {
  await openUsage(page);
  await page.getByRole("button", { name: "Export Data" }).click();
  const form = dialogNamed(page, "Export Usage Data");
  const csv = nextCall(page, "GET", "/user/daily/activity/export", { export_type: "daily", format: "csv" });
  const daily = await downloadFrom(page, form.getByRole("button", { name: "Export CSV" }));
  await succeeded(csv);
  expect(daily.name).toBe("user_usage_daily_2026-01-14_2026-01-16.csv");
  // one line per seeded day: u-one's 1.25 on the 14th, u-one's 2.75 and u-two's 9.00 on the 15th
  expect(
    daily.text
      .split("\n")
      .filter((line) => line.includes("2026-01-14"))
      .join(),
  ).toContain("1.25");
  expect(daily.text).toContain("2026-01-15");

  await page.getByRole("button", { name: "Export Data" }).click();
  await form.getByRole("radio", { name: /^Day-by-day by user and model/ }).click();
  await select(page, form.getByRole("combobox"), "JSON (includes metadata)");
  const json = nextCall(page, "GET", "/user/daily/activity/export", {
    export_type: "daily_with_models",
    format: "json",
  });
  const byModel = await downloadFrom(page, form.getByRole("button", { name: "Export JSON" }));
  await succeeded(json);
  expect(byModel.name).toBe("user_usage_daily_with_models_2026-01-14_2026-01-16.json");
  const exported: unknown = JSON.parse(byModel.text);
  const flat = JSON.stringify(exported);
  for (const value of ["ui-model", "ui-review", "2026-01-15", "2.75"]) {
    expect(flat).toContain(value);
  }
});

test("old usage loads its spend summaries and filters customers by a key", async ({ page }) => {
  const logs = nextCall(page, "GET", "/global/spend/logs");
  const keys = nextCall(page, "GET", "/global/spend/keys", { limit: "5" });
  const customers = nextCall(page, "POST", "/global/spend/end_users");
  await page.goto(uiPath("old-usage/"));
  const spend: unknown = await (await succeeded(logs)).json();
  expect(Array.isArray(spend) && spend.length > 0, "monthly spend rows from the seeded logs").toBe(true);
  await succeeded(keys);
  expect((await succeeded(customers)).request().postDataJSON()).toEqual({});
  await expect(page.getByText("Top Virtual Keys", { exact: true })).toBeVisible();

  await page.getByRole("tab", { name: "Customer Usage", exact: true }).click();
  const filtered = nextCall(page, "POST", "/global/spend/end_users");
  await select(page, page.getByRole("combobox").filter({ hasText: "All Keys" }), ONE_KEY);
  const sent: unknown = (await succeeded(filtered)).request().postDataJSON();
  expect(typeof member(sent, "api_key")).toBe("string");
  expect(String(member(sent, "startTime"))).toMatch(/^\d{4}-\d{2}-\d{2}T/);
  expect(String(member(sent, "endTime"))).toMatch(/^\d{4}-\d{2}-\d{2}T/);
});

test("streams a usage chat answer with its tool step through the real server", async ({ page }) => {
  const calls: ProviderCall[] = [];
  const provider = await startProvider(calls);
  try {
    await openUsage(page);
    await page.getByRole("button", { name: "Ask AI" }).click();
    const panel = page.getByTestId("usage-ai-chat-panel");
    await choose(page, panel.getByLabel("Select a model (optional, defaults to gpt-4o-mini)"), "gpt-4o-mini");
    await panel.getByPlaceholder("Ask about your usage...").fill("Who spent the most?");
    const streamed = nextCall(page, "POST", "/usage/ai/chat");
    await panel.getByRole("button", { name: "Send" }).click();
    const response = await succeeded(streamed);
    expect(response.request().postDataJSON()).toEqual({
      messages: [{ role: "user", content: "Who spent the most?" }],
      model: "gpt-4o-mini",
    });
    const events = await streamEvents(response);
    expect(events.map((event) => [member(event, "type"), member(event, "status") ?? member(event, "message")])).toEqual(
      [
        ["status", "Thinking..."],
        ["tool_call", "running"],
        ["tool_call", "complete"],
        ["status", "Analyzing results..."],
        ["chunk", undefined],
        ["chunk", undefined],
        ["done", undefined],
      ],
    );
    await expect(panel).toContainText("global usage data");
    await expect(panel).toContainText(`${USAGE_WINDOW.start_date} \u2192 ${USAGE_WINDOW.end_date}`);
    await expect(panel).toContainText(ANSWER.join(""));
    await expect(panel.getByText("Thinking...")).toHaveCount(0);
    // the admin gets all three tools; the follow-up streams without tools, the tool result after the assistant's call
    expect(calls.map((call) => [call.path, call.stream, call.tools])).toEqual([
      ["/v1/chat/completions", false, 3],
      ["/v1/chat/completions", true, 0],
    ]);
    expect(calls[1]?.roles).toEqual(["system", "user", "assistant", "tool"]);
  } finally {
    provider.close();
  }
});
