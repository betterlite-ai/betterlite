import { expect, test, type Locator, type Page } from "@playwright/test";
import { proxyPath, uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";
import { dialogNamed, member, nextCall, numberField, select, signInAt, succeeded } from "../admin-pages/flows";
import { BERLIN, pickUsageWindow } from "./pages";

test.use({ timezoneId: BERLIN });
test.describe.configure({ mode: "serial", timeout: 300_000 });

const DISCOUNTS = "/config/cost_discount_config";
const MARGINS = "/config/cost_margin_config";
const UNPRICED = "/config/block_requests_for_models_without_pricing";
const FIELD_UPDATE = "/config/field/update";

// A collapsible section's header button, opened when it is closed.
const section = async (page: Page, title: string): Promise<Locator> => {
  const header = page.getByRole("button", { name: new RegExp(`^${title}`) });
  if ((await header.getAttribute("aria-expanded")) !== "true") await header.click();
  return header.locator("..");
};

// The calculator re-estimates on every edit, so wait for the request that carries the last value typed.
const estimate = (page: Page, field: string, value: number) =>
  page.waitForResponse(
    (response) =>
      new URL(response.url()).pathname === proxyPath("/cost/estimate") &&
      member(response.request().postDataJSON(), field) === value,
  );

const pickProvider = async (page: Page, input: Locator): Promise<void> => {
  await input.fill("OpenAI");
  await page.getByRole("option", { name: "OpenAI", exact: true }).click();
};

test.beforeEach(async ({ page }) => {
  await signInAt(page);
});

// Runs before any discount or margin exists, so the estimate is ui-model's configured price alone.
test("prices ui-model in the calculator with null request counts, then per month", async ({ page }) => {
  await page.goto(uiPath("cost-tracking/"));
  const calculator = (await section(page, "Pricing Calculator")).getByRole("row").nth(1);
  await calculator.getByRole("combobox").click();
  await page.getByRole("option", { name: "ui-model", exact: true }).click();
  const counts = calculator.getByRole("spinbutton");
  const estimated = estimate(page, "output_tokens", 500);
  await counts.nth(0).fill("1000");
  await counts.nth(1).fill("500");
  const response = await succeeded(estimated);
  expect(response.request().postDataJSON()).toEqual({
    model: "ui-model",
    input_tokens: 1000,
    output_tokens: 500,
    num_requests_per_day: null,
    num_requests_per_month: null,
  });
  const single: unknown = await response.json();
  expect(numberField(single, "input_cost_per_request")).toBeCloseTo(0.002, 9);
  expect(numberField(single, "output_cost_per_request")).toBeCloseTo(0.004, 9);
  expect(member(single, "monthly_cost")).toBeNull();

  const monthly = estimate(page, "num_requests_per_month", 30);
  await counts.nth(2).fill("30");
  const perMonth: unknown = await (await succeeded(monthly)).json();
  expect(numberField(perMonth, "monthly_cost")).toBeCloseTo(0.18, 9);
});

test("saves a discount, a margin and the unpriced switch, and reads all three back after a reload", async ({
  page,
}) => {
  const watch = watchPage(page);
  await page.goto(uiPath("cost-tracking/"));
  await section(page, "Provider Discounts");
  await page.getByRole("button", { name: "+ Add Provider Discount" }).click();
  const discount = dialogNamed(page, "Add Provider Discount");
  await pickProvider(page, discount.locator("#add-provider-discount-provider"));
  await discount.locator("#add-provider-discount-percentage").fill("5");
  const discounted = nextCall(page, "PATCH", DISCOUNTS);
  await discount.getByRole("button", { name: "Add Provider Discount", exact: true }).click();
  expect((await succeeded(discounted)).request().postDataJSON()).toEqual({ openai: 0.05 });

  await section(page, "Fee/Price Margin");
  await page.getByRole("button", { name: "+ Add Provider Margin" }).click();
  const margin = dialogNamed(page, "Add Provider Margin");
  await pickProvider(page, margin.locator("#margin-provider"));
  await margin.locator("#margin-percentage").fill("10");
  const margined = nextCall(page, "PATCH", MARGINS);
  await margin.getByRole("button", { name: "Add Provider Margin", exact: true }).click();
  expect((await succeeded(margined)).request().postDataJSON()).toEqual({ openai: 0.1 });

  const unpriced = (await section(page, "Block Unpriced Models")).getByRole("switch");
  const blocked = nextCall(page, "PATCH", UNPRICED);
  await unpriced.click();
  expect((await succeeded(blocked)).request().postDataJSON()).toEqual({ enabled: true });

  const reads = [DISCOUNTS, MARGINS, UNPRICED].map((route) => nextCall(page, "GET", route));
  await page.reload();
  const [discounts, margins, switched]: unknown[] = await Promise.all(
    reads.map(async (read): Promise<unknown> => (await succeeded(read)).json()),
  );
  expect(member(discounts, "values")).toEqual({ openai: 0.05 });
  expect(member(margins, "values")).toEqual({ openai: 0.1 });
  expect(member(switched, "enabled")).toBe(true);
  await expect((await section(page, "Block Unpriced Models")).getByRole("switch")).toBeChecked();
  await expect(
    (await section(page, "Provider Discounts")).getByRole("row").filter({ hasText: "OpenAI" }),
  ).toBeVisible();
  expectClean(watch);
});

test("initializes CloudZero with dummy credentials and shows them masked after a reload", async ({ page }) => {
  await page.goto(uiPath("logging-and-alerts/"));
  await page.getByRole("tab", { name: "CloudZero Cost Tracking" }).click();
  await expect(page.getByText("No CloudZero Integration Found")).toBeVisible();
  await page.getByRole("button", { name: "Add CloudZero Integration" }).click();
  await page.getByLabel("CloudZero API Key").fill("cz-browser-dummy-key");
  await page.getByLabel("Connection ID").fill("conn-browser");
  const initialized = nextCall(page, "POST", "/cloudzero/init");
  await page.getByRole("button", { name: "Create", exact: true }).click();
  expect((await succeeded(initialized)).request().postDataJSON()).toEqual({
    connection_id: "conn-browser",
    timezone: "UTC",
    api_key: "cz-browser-dummy-key",
  });

  const settings = nextCall(page, "GET", "/cloudzero/settings");
  await page.reload();
  await page.getByRole("tab", { name: "CloudZero Cost Tracking" }).click();
  await succeeded(settings);
  await expect(page.getByText("CloudZero Configuration")).toBeVisible();
  await expect(page.getByText("conn-browser", { exact: true })).toBeVisible();
  await expect(page.getByText("cz-browser-dummy-key")).toHaveCount(0);
});

test("walks cost optimization's savings, prompt caching and shadow eval tabs", async ({ page }) => {
  await page.goto(uiPath("cost-optimization/"));
  await pickUsageWindow(page, "/user/daily/activity/aggregated", { include_current_utc_day: "true" });

  const requests = nextCall(page, "GET", "/cost_optimization/prompt_caching/requests");
  await page.getByRole("tab", { name: "Prompt Caching", exact: true }).click();
  await succeeded(requests);
  await expect(page.getByRole("table", { name: "Prompt caching requests" })).toBeVisible();
  const hits = nextCall(page, "GET", "/cost_optimization/prompt_caching/requests", { filter: "hits" });
  await page.getByRole("tab", { name: "Cache hits", exact: true }).click();
  await succeeded(hits);

  const systemFirst = page.getByRole("switch", { name: "System messages first for OpenAI" });
  const updated = nextCall(page, "POST", FIELD_UPDATE);
  await systemFirst.click();
  expect((await succeeded(updated)).request().postDataJSON()).toMatchObject({
    field_name: "openai_system_messages_first",
    field_value: true,
  });
  const caching = page.getByText("Automatic Anthropic prompt caching", { exact: true }).locator("../..");
  const enabled = nextCall(page, "POST", FIELD_UPDATE);
  await caching.getByRole("switch").click();
  await succeeded(enabled);
  const lifetime = page.getByText("Cache lifetime (TTL)", { exact: true }).locator("../..").getByRole("combobox");
  const ttl = nextCall(page, "POST", FIELD_UPDATE);
  await select(page, lifetime, "1h");
  expect(member((await succeeded(ttl)).request().postDataJSON(), "field_value")).toBe("1h");
  const reset = nextCall(page, "POST", "/config/field/delete");
  await select(page, lifetime, "5m (default)");
  expect(member((await succeeded(reset)).request().postDataJSON(), "field_name")).toBe("anthropic_prompt_caching_ttl");

  await page.getByRole("tab", { name: "Auto-Router", exact: true }).click();
  const jobs = nextCall(page, "GET", "/auto_router/shadow_eval");
  await page.getByRole("tab", { name: "Shadow Evals", exact: true }).click();
  await succeeded(jobs);
  await expect(page.getByRole("heading", { name: "Shadow eval" })).toBeVisible();
});
