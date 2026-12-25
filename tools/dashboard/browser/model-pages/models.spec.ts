import { expect, test, type Page } from "@playwright/test";
import type { Server } from "http";
import { expectClean, watchPage } from "../shared/watch";
import {
  confirmDelete,
  dialogNamed,
  member,
  nextCall,
  numberField,
  responseField,
  select,
  signInAt,
  succeeded,
} from "../admin-pages/flows";
import { ADDED, CHAT_MODEL, MOCK_KEY, TEAM, addModel, mockBase, openModels, pick } from "./pages";
import { startProvider, type ProviderCall } from "./provider";

test.describe.configure({ mode: "serial", timeout: 300_000 });

const created = { model: "", teamModel: "" };
const calls: ProviderCall[] = [];
let provider: Server | undefined;

test.beforeAll(async () => {
  provider = await startProvider(calls);
});

test.afterAll(() => {
  provider?.close();
});

test.beforeEach(async ({ page }) => {
  await signInAt(page);
});

// Opens the edit form on the model detail, types both per-million prices and returns the litellm_params it saved.
const savePrices = async (page: Page, input: string, output: string): Promise<unknown> => {
  await page.getByRole("button", { name: "Edit Settings" }).click();
  await page.getByLabel("Input Cost (per 1M tokens)").fill(input);
  await page.getByLabel("Output Cost (per 1M tokens)").fill(output);
  const saved = nextCall(page, "PATCH", `/model/${created.model}/update`);
  await page.getByRole("button", { name: "Save Changes" }).click();
  return member((await succeeded(saved)).request().postDataJSON(), "litellm_params");
};

test("creates a credential, then adds a model behind the mock and a Team-BYOK model that reuses it", async ({
  page,
}) => {
  const watch = watchPage(page);
  await openModels(page, "LLM Credentials");
  await page.getByRole("button", { name: "Add Credential" }).click();
  const form = dialogNamed(page, "Add New Credential");
  await form.getByLabel("Credential Name:").fill(ADDED.credential);
  await pick(page, form.getByPlaceholder("Select a provider"), "OpenAI");
  await form.getByLabel("API Base").fill(mockBase());
  await form.getByLabel("OpenAI API Key").fill(MOCK_KEY);
  const stored = nextCall(page, "POST", "/credentials");
  await form.getByRole("button", { name: "Add Credential", exact: true }).click();
  await succeeded(stored);
  await expect(page.getByTestId(`credential-actions-${ADDED.credential}`)).toBeVisible();

  created.model = await responseField(await addModel(page, { name: ADDED.model, group: ADDED.group }), "model_id");
  // no premium claim exists in betterlite, so the switch and the team picker stay enabled for the proxy admin
  const team = await addModel(page, { name: ADDED.teamModel, credential: ADDED.credential, team: TEAM.alias });
  const sent: unknown = team.request().postDataJSON();
  expect([
    member(member(sent, "model_info"), "team_id"),
    member(member(sent, "litellm_params"), "litellm_credential_name"),
  ]).toEqual([TEAM.id, ADDED.credential]);
  created.teamModel = await responseField(team, "model_id");
  expect(
    calls.filter((call) => !call.stream).length,
    "both Test Connect probes reached the mock",
  ).toBeGreaterThanOrEqual(2);
  expectClean(watch);
});

test("finds the added models by name search and by the team picker", async ({ page }) => {
  await openModels(page, "Deployed Models");
  const searched = nextCall(page, "GET", "/v2/model/info", { search: ADDED.model });
  await page.getByTestId("datatable-search").fill(ADDED.model);
  await succeeded(searched);
  await expect(page.getByTestId(`model-id-${created.model}`)).toBeVisible();
  await page.getByTestId("datatable-search").fill("");
  const scoped = nextCall(page, "GET", "/v2/model/info", { teamId: TEAM.id });
  await select(page, page.getByTestId("models-team-select"), TEAM.alias);
  await succeeded(scoped);
  await expect(page.getByTestId(`model-id-${created.teamModel}`)).toBeVisible();
});

test("sets and clears a price, tests the connection, then pauses and resumes the model", async ({ page }) => {
  await openModels(page, "Deployed Models");
  await page.getByTestId(`model-id-${created.model}`).click();
  await expect(page.getByRole("heading", { name: `Public Model Name: ${ADDED.model}` })).toBeVisible();
  const priced = await savePrices(page, "2", "8");
  expect([member(priced, "input_cost_per_token"), member(priced, "output_cost_per_token")]).toEqual([
    0.000002, 0.000008,
  ]);
  const cleared = await savePrices(page, "", "");
  expect([member(cleared, "input_cost_per_token"), member(cleared, "output_cost_per_token")]).toEqual([null, null]);
  const tested = nextCall(page, "POST", "/health/test_connection");
  await page.getByTestId("test-connection-button").click();
  expect(member(await (await succeeded(tested)).json(), "status")).toBe("success");

  await page.getByRole("button", { name: "Back to Models" }).click();
  const pause = page.getByTestId(`model-pause-toggle-${created.model}`);
  for (const blocked of [true, false]) {
    // the switch only flips once the list refetch brings the stored state back
    await expect(pause).toHaveAttribute("aria-label", blocked ? "Pause model" : "Resume model");
    const toggled = nextCall(page, "PATCH", `/model/${created.model}/update`);
    await pause.click();
    expect((await succeeded(toggled)).request().postDataJSON()).toEqual({ blocked });
  }
});

test("runs a health check, then reloads and schedules the price data", async ({ page }) => {
  await openModels(page, "Health Status");
  const row = page.getByRole("row").filter({ hasText: CHAT_MODEL });
  const checked = nextCall(page, "GET", "/health");
  await row.getByTestId("run-health-check-btn").click();
  expect(numberField(await (await succeeded(checked)).json(), "healthy_count")).toBe(1);
  await expect(row.getByText("healthy", { exact: true })).toBeVisible();

  // the support module sets LITELLM_LOCAL_MODEL_COST_MAP, so the reload reads the packaged map and nothing leaves the host
  await openModels(page, "Price Data Reload");
  await page.getByRole("button", { name: "Reload Price Data" }).click();
  const reloaded = nextCall(page, "POST", "/reload/model_cost_map");
  await page.getByRole("button", { name: "Yes", exact: true }).click();
  expect(numberField(await (await succeeded(reloaded)).json(), "models_count")).toBeGreaterThan(0);
  await page.getByRole("button", { name: "Set Up Periodic Reload" }).click();
  const periodic = dialogNamed(page, "Set Up Periodic Reload");
  await periodic.getByRole("spinbutton", { name: "Reload interval in hours" }).fill("6");
  const scheduled = nextCall(page, "POST", "/schedule/model_cost_map_reload", { hours: "6" });
  await periodic.getByRole("button", { name: "Schedule", exact: true }).click();
  await succeeded(scheduled);
  await expect(page.getByText("Scheduled every 6 hours")).toBeVisible();
  const cancelled = nextCall(page, "DELETE", "/schedule/model_cost_map_reload");
  await page.getByRole("button", { name: "Cancel Periodic Reload" }).click();
  await succeeded(cancelled);
  await expect(page.getByText("No periodic reload scheduled")).toBeVisible();
});

test("sets and clears the budget of the access group the added model carries", async ({ page }) => {
  await openModels(page, /^Model Access Group Budgets/);
  await page.getByTestId(`access-group-actions-${ADDED.group}`).click();
  await page.getByTestId("access-group-action-set-budget").click();
  const budget = dialogNamed(page, `Set budget for "${ADDED.group}"`);
  await budget.getByLabel("Max Budget (USD)").fill("25.5");
  const set = nextCall(page, "PUT", `/access_group/${ADDED.group}/budget`);
  await budget.getByRole("button", { name: "Save Budget" }).click();
  expect((await succeeded(set)).request().postDataJSON()).toEqual({ max_budget: 25.5 });
  await page.getByTestId(`access-group-actions-${ADDED.group}`).click();
  await page.getByTestId("access-group-action-clear-budget").click();
  const cleared = nextCall(page, "DELETE", `/access_group/${ADDED.group}/budget`);
  await confirmDelete(page, "Clear Budget");
  await succeeded(cleared);
  await page.getByTestId(`access-group-actions-${ADDED.group}`).click();
  await expect(page.getByTestId("access-group-action-set-budget")).toHaveText("Set budget");
});

test("deletes both added models and the credential", async ({ page }) => {
  await openModels(page, "Deployed Models");
  await select(page, page.getByTestId("models-team-select"), TEAM.alias);
  await page.getByTestId(`model-delete-${created.teamModel}`).click();
  const teamRemoved = nextCall(page, "POST", "/model/delete");
  await confirmDelete(page, "Delete Model");
  expect((await succeeded(teamRemoved)).request().postDataJSON()).toEqual({ id: created.teamModel });

  await select(page, page.getByTestId("models-team-select"), "Personal");
  await page.getByTestId(`model-id-${created.model}`).click();
  await page.getByTestId("delete-model-button").click();
  const removed = nextCall(page, "POST", "/model/delete");
  await confirmDelete(page, "Delete Model");
  expect((await succeeded(removed)).request().postDataJSON()).toEqual({ id: created.model });

  await openModels(page, "LLM Credentials");
  await page.getByTestId(`credential-actions-${ADDED.credential}`).click();
  await page.getByTestId("credential-action-delete").click();
  const dropped = nextCall(page, "DELETE", `/credentials/${ADDED.credential}`);
  await confirmDelete(page, "Delete Credential?", ADDED.credential);
  await succeeded(dropped);
  await expect(page.getByTestId(`credential-actions-${ADDED.credential}`)).toHaveCount(0);
});
