import { expect, type Locator, type Page, type Response } from "@playwright/test";
import { dashboard, uiPath } from "../shared/environment";
import { choose, member, nextCall, succeeded } from "../admin-pages/flows";

// tools/dashboard-browser/tests/dashboard_model_pages.rs configures both chat models, the guardrail and the team.
export const CHAT_MODEL = "browser-model";
export const COMPARE_MODEL = "browser-compare";
export const GUARDRAIL = "blocked-words";
export const BLOCKED_WORD = "forbidden";
export const TEAM = { id: "research", alias: "Research" };
// The names the walk creates through the forms.
export const ADDED = {
  model: "browser-added",
  teamModel: "browser-team",
  credential: "browser-credential",
  group: "browser-group",
};
export const MOCK_KEY = "sk-browser-mock";
export const COMPOSER = "Type your message... (Shift+Enter for new line)";

// The OpenAI base the support module gave every gateway, where a spec's provider mock listens.
export const mockBase = (): string => {
  if (dashboard.providerPort === null) {
    throw new Error("DASHBOARD_PROVIDER_PORT is not set: run this spec through dashboard_model_pages");
  }
  return `http://127.0.0.1:${dashboard.providerPort}/v1`;
};

// Opens Models + Endpoints once its deployment list is in, then the named tab.
export const openModels = async (page: Page, tab: string | RegExp): Promise<void> => {
  const listed = nextCall(page, "GET", "/v2/model/info");
  await page.goto(uiPath("models-and-endpoints/"));
  await succeeded(listed);
  await page.getByRole("tab", { name: tab }).click();
};

// Types into a combobox and picks the option labelled exactly so; provider options also carry a logo and model
// options a mode line, so their accessible names hold more than the label.
export const pick = async (page: Page, input: Locator, label: string): Promise<void> => {
  await input.click();
  await input.fill(label);
  await page
    .getByRole("option")
    .filter({ has: page.getByText(label, { exact: true }) })
    .first()
    .click();
};

export interface NewModel {
  readonly name: string;
  readonly credential?: string;
  readonly team?: string;
  readonly group?: string;
}

// Fills the Add Model form for a custom OpenAI model behind the mock, runs Test Connect and saves it; the answer
// carries the new deployment's model_id.
export const addModel = async (page: Page, model: NewModel): Promise<Response> => {
  await openModels(page, "Add Model");
  await pick(page, page.getByPlaceholder("Select a provider"), "OpenAI");
  await pick(page, page.getByPlaceholder("Select models"), "Custom Model Name (Enter below)");
  await page.keyboard.press("Escape");
  await page.getByPlaceholder("Enter custom model name").fill(model.name);
  if (model.credential === undefined) {
    await page.getByLabel("API Base").fill(mockBase());
    await page.getByLabel("OpenAI API Key").fill(MOCK_KEY);
  } else {
    await pick(page, page.getByPlaceholder("Select or search for existing credentials"), model.credential);
  }
  if (model.team !== undefined) {
    await page.getByRole("switch", { name: "Team-BYOK Model" }).click();
    await choose(page, page.getByPlaceholder("Search or select a team"), model.team);
  }
  if (model.group !== undefined) {
    await page.getByPlaceholder("Select existing groups or type to create new ones").fill(`${model.group},`);
  }
  const tested = nextCall(page, "POST", "/health/test_connection");
  await page.getByTestId("test-connect-btn").click();
  expect(member(await (await succeeded(tested)).json(), "status")).toBe("success");
  await page.keyboard.press("Escape");
  const created = nextCall(page, "POST", "/model/new");
  await page.getByTestId("add-model-btn").click();
  return succeeded(created);
};

// The visible composer: the playground keeps every tab mounted, so each one holds its own hidden copy.
export const composer = (page: Page): Locator => page.getByPlaceholder(COMPOSER).filter({ visible: true });

// Picks the playground endpoint and model, sends one prompt and waits for the proxy's answer on the route.
export const sendPrompt = async (page: Page, endpoint: string, route: string, prompt: string): Promise<Response> => {
  await pick(page, page.getByPlaceholder("Select an endpoint").filter({ visible: true }), endpoint);
  await pick(page, page.getByPlaceholder("Select a Model").filter({ visible: true }), CHAT_MODEL);
  const answered = nextCall(page, "POST", route);
  await composer(page).fill(prompt);
  await composer(page).press("Enter");
  return succeeded(answered);
};
