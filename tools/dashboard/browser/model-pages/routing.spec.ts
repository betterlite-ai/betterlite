import { expect, test, type Page, type Response } from "@playwright/test";
import { uiPath } from "../shared/environment";
import {
  confirmDelete,
  dialogNamed,
  member,
  nextCall,
  responseField,
  select,
  signInAt,
  succeeded,
} from "../admin-pages/flows";
import { CHAT_MODEL, COMPARE_MODEL, openModels, pick } from "./pages";

test.describe.configure({ mode: "serial", timeout: 300_000 });

const ROUTER = "browser-router";
const GROUP = "browser-lane";
const ALIAS = "browser-alias";
const TIERS = ["simple", "medium", "complex", "reasoning"];
const RETRIES = "RateLimitError (429) retry count";
const created = { router: "" };

test.beforeEach(async ({ page }) => {
  await signInAt(page);
});

// The router_settings object of a /config/update the page sent.
const routerSettings = async (pending: Promise<Response>): Promise<unknown> =>
  member((await succeeded(pending)).request().postDataJSON(), "router_settings");

const openRouterSettings = async (page: Page, tab: string): Promise<void> => {
  const read = nextCall(page, "GET", "/router/settings");
  await page.goto(uiPath("router-settings/"));
  await succeeded(read);
  await page.getByRole("tab", { name: tab, exact: true }).click();
};

test("creates a complexity auto-router after routing a test prompt through its tiers", async ({ page }) => {
  await openModels(page, /^Auto-Routers/);
  await page.getByRole("button", { name: "Add Auto Router" }).click();
  const form = dialogNamed(page, "Add Auto Router");
  await form.getByPlaceholder(/smart_router/).fill(ROUTER);
  for (const tier of TIERS) {
    await pick(page, form.getByLabel(`Select model(s) for ${tier} queries`), CHAT_MODEL);
    await page.keyboard.press("Escape");
  }
  await form.getByTestId("auto-router-test-routing-btn").click();
  const routing = dialogNamed(page, "Test Routing");
  await routing.getByTestId("auto-router-routing-test-prompt").fill("Say hello");
  const routed = nextCall(page, "POST", "/auto_router/test_routing");
  await routing.getByTestId("auto-router-routing-test-send").click();
  await succeeded(routed);
  await expect(routing.getByTestId("auto-router-routing-test-routed-model")).toHaveText(CHAT_MODEL);
  await routing.getByRole("button", { name: "Close", exact: true }).click();

  const saved = nextCall(page, "POST", "/model/new");
  await form.getByRole("button", { name: "Add Auto Router", exact: true }).click();
  const response = await succeeded(saved);
  expect(member(member(response.request().postDataJSON(), "litellm_params"), "model")).toBe(
    "auto_router/complexity_router",
  );
  created.router = await responseField(response, "model_id");
  await expect(page.getByRole("button", { name: ROUTER, exact: true })).toBeVisible();
});

test("edits the auto-router's simple tier from its detail and deletes it from the list", async ({ page }) => {
  await openModels(page, /^Auto-Routers/);
  await page.getByRole("button", { name: ROUTER, exact: true }).click();
  await page.getByRole("button", { name: "Edit Auto Router" }).click();
  const edit = dialogNamed(page, "Edit Auto Router Configuration");
  await pick(page, edit.getByLabel("Select model(s) for simple queries"), COMPARE_MODEL);
  await page.keyboard.press("Escape");
  const updated = nextCall(page, "PATCH", `/model/${created.router}/update`);
  await edit.getByRole("button", { name: "Save Changes", exact: true }).click();
  expect(JSON.stringify((await succeeded(updated)).request().postDataJSON())).toContain(COMPARE_MODEL);

  await openModels(page, /^Auto-Routers/);
  await page.getByTestId(`auto-router-actions-${created.router}`).click();
  await page.getByTestId("auto-router-action-delete").click();
  const deleted = nextCall(page, "POST", "/model/delete");
  await confirmDelete(page, "Delete Auto Router");
  expect((await succeeded(deleted)).request().postDataJSON()).toEqual({ id: created.router });
  await expect(page.getByRole("button", { name: ROUTER, exact: true })).toHaveCount(0);
});

test("saves the routing strategy, a routing group, a retry policy and an alias", async ({ page }) => {
  await openRouterSettings(page, "Loadbalancing");
  await select(page, page.getByRole("tabpanel").getByRole("combobox").first(), /^least-busy/);
  const strategy = nextCall(page, "POST", "/config/update");
  await page.getByRole("tabpanel").getByRole("button", { name: "Save Changes" }).click();
  expect(member(await routerSettings(strategy), "routing_strategy")).toBe("least-busy");

  await page.getByRole("tab", { name: "Routing Groups", exact: true }).click();
  await page.getByRole("button", { name: "Create Group" }).click();
  const form = dialogNamed(page, "Create Routing Group");
  await form.getByLabel("Group Name").fill(GROUP);
  await pick(page, form.getByPlaceholder("Select models"), CHAT_MODEL);
  await page.keyboard.press("Escape");
  const grouped = nextCall(page, "POST", "/config/update");
  await form.getByRole("button", { name: "Create Group", exact: true }).click();
  expect(JSON.stringify(member(await routerSettings(grouped), "routing_groups"))).toContain(GROUP);

  await openModels(page, "Model Retry Settings");
  await page.getByLabel(RETRIES).fill("4");
  const retried = nextCall(page, "POST", "/config/update");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  expect(member(member(await routerSettings(retried), "retry_policy"), "RateLimitErrorRetries")).toBe(4);

  await page.getByRole("tab", { name: "Model Group Alias" }).click();
  await page.getByPlaceholder("e.g., gpt-4o", { exact: true }).fill(ALIAS);
  await page.getByPlaceholder("e.g., gpt-4o-mini-openai").fill(CHAT_MODEL);
  const aliased = nextCall(page, "POST", "/config/update");
  await page.getByRole("button", { name: "Add Alias" }).click();
  expect(member(await routerSettings(aliased), "model_group_alias")).toEqual({ [ALIAS]: CHAT_MODEL });
});

test("a refresh shows every saved setting, and the routing group goes once deleted", async ({ page }) => {
  await openRouterSettings(page, "Loadbalancing");
  await expect(page.getByRole("tabpanel").getByRole("combobox").first()).toContainText("least-busy");
  await page.getByRole("tab", { name: "Routing Groups", exact: true }).click();
  await page.getByTestId(`routing-group-actions-${GROUP}`).click();
  await page.getByTestId("routing-group-action-delete").click();
  const emptied = nextCall(page, "POST", "/config/update");
  await dialogNamed(page, "Delete routing group?").getByRole("button", { name: "Delete", exact: true }).click();
  expect(member(await routerSettings(emptied), "routing_groups")).toEqual([]);
  await openRouterSettings(page, "Routing Groups");
  await expect(page.getByText("No routing groups yet")).toBeVisible();

  await openModels(page, "Model Retry Settings");
  await expect(page.getByLabel(RETRIES)).toHaveValue("4");
  await page.getByRole("tab", { name: "Model Group Alias" }).click();
  await expect(page.getByRole("cell", { name: ALIAS, exact: true })).toBeVisible();
});
