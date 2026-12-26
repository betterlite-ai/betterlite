import { expect, test, type Page, type Response } from "@playwright/test";
import type { Server } from "http";
import { proxyPath, uiPath } from "../shared/environment";
import {
  ROLE_INTERNAL_USER,
  SCOPED_PASSWORD,
  claimInvitation,
  dialogNamed,
  inviteUser,
  listField,
  member,
  nextCall,
  numberField,
  openPageNamed,
  responseField,
  sessionHeaders,
  signInAt,
  succeeded,
  type Invitation,
} from "../admin-pages/flows";
import { ADDED, CHAT_MODEL, addModel, openModels } from "./pages";
import { RESPONSES_REPLY, startProvider, type ProviderCall } from "./provider";

test.describe.configure({ mode: "serial", timeout: 300_000 });

const MEMBER = "member@example.com";
const MEMBER_KEY = "member-laptop";
const PROMPTS = ["Name a prime number.", "And the next one?"];
// The proxy writes spend rows and daily totals in batches, so the panels are reread until the turns show.
const SETTLE = { timeout: 120_000 };
const prepared: { invitation: Invitation | null; modelId: string } = { invitation: null, modelId: "" };
const calls: ProviderCall[] = [];
let provider: Server | undefined;

test.beforeAll(async () => {
  provider = await startProvider(calls);
});

test.afterAll(() => {
  provider?.close();
});

// Reloads the page until the read it sends passes the check.
const rereadUntil = async (page: Page, route: string, check: (response: Response) => Promise<void>) => {
  await expect(async () => {
    const read = nextCall(page, "GET", route);
    await page.reload();
    await check(await succeeded(read));
  }).toPass(SETTLE);
};

test("the admin turns the chat app on, adds a model and invites an internal user", async ({ page }) => {
  await signInAt(page);
  await page.goto(uiPath("admin-panel/"));
  await page.getByRole("tab", { name: "UI Settings", exact: true }).click();
  const chat = page.getByText("[BETA] Enable Chat page (page will refresh)", { exact: true }).locator("xpath=../..");
  const enabled = nextCall(page, "PATCH", "/update/ui_settings");
  await chat.getByRole("switch").click();
  expect((await succeeded(enabled)).request().postDataJSON()).toEqual({ enable_chat_ui: true });
  await page.waitForEvent("load");

  prepared.modelId = await responseField(await addModel(page, { name: ADDED.model }), "model_id");
  await openPageNamed(page, "Internal Users");
  prepared.invitation = await inviteUser(page, MEMBER, ROLE_INTERNAL_USER);
});

test("the internal user reads the model table and the proxy refuses its model write", async ({ page }) => {
  if (prepared.invitation === null) throw new Error("the admin step prepared no invitation");
  await claimInvitation(page, prepared.invitation, SCOPED_PASSWORD);
  await openModels(page, "Your Models");
  await expect(page.getByRole("tab", { name: "Add Model" })).toHaveCount(0);
  const refused = await page.request.patch(proxyPath(`/model/${prepared.modelId}/update`), {
    headers: await sessionHeaders(page),
    data: { blocked: true },
  });
  expect(refused.status(), "the same session's pause PATCH").toBe(403);

  await openPageNamed(page, "Virtual Keys");
  await page.getByTestId("create-key-button").click();
  const form = dialogNamed(page, "Create New Key");
  await form.getByLabel("Key Name").fill(MEMBER_KEY);
  const generated = nextCall(page, "POST", "/key/generate");
  await form.getByRole("button", { name: "Create Key", exact: true }).click();
  await succeeded(generated);
  await page.keyboard.press("Escape");
});

test("the internal user chats twice in /ui/chat, rotates its key and finds both turns in logs and usage", async ({
  page,
}) => {
  await signInAt(page, MEMBER, SCOPED_PASSWORD);
  await page.goto(uiPath("chat/"));
  await page
    .getByRole("button", { name: /^browser-/ })
    .first()
    .click();
  await page.getByPlaceholder("Search models...").fill(CHAT_MODEL);
  await page.getByRole("button", { name: CHAT_MODEL, exact: true }).last().click();
  for (const [index, prompt] of PROMPTS.entries()) {
    const turn = nextCall(page, "POST", "/responses");
    await page.getByPlaceholder(/^(How can I help you today\?|Send a message\.\.\.)$/).fill(prompt);
    await page.getByRole("button", { name: "Send", exact: true }).click();
    await succeeded(turn);
    await expect(page.getByText(RESPONSES_REPLY)).toHaveCount(index + 1);
  }
  const turns = calls.filter((call) => call.path === "/v1/responses");
  expect(turns.map((call) => call.stream)).toEqual([true, true]);

  await page.getByRole("button", { name: "API Keys", exact: true }).click();
  await page.getByRole("row").filter({ hasText: MEMBER_KEY }).getByRole("button", { name: "Rotate" }).click();
  const rotate = dialogNamed(page, "Rotate Key");
  const rotated = nextCall(page, "POST", /^\/key\/[^/]+\/regenerate$/);
  await rotate.getByRole("button", { name: "Rotate", exact: true }).click();
  await succeeded(rotated);
  await expect(rotate.getByRole("button", { name: "Copy Key" })).toBeVisible();
  await page.keyboard.press("Escape");

  await page.getByRole("button", { name: "Logs", exact: true }).click();
  await rereadUntil(page, "/spend/logs/ui", async (response) => {
    expect(listField(await response.json(), "data").length).toBeGreaterThanOrEqual(PROMPTS.length);
  });
  await expect(page.getByRole("row").filter({ hasText: CHAT_MODEL })).toHaveCount(PROMPTS.length);
  await page.getByRole("button", { name: "Usage", exact: true }).click();
  await rereadUntil(page, "/user/daily/activity/aggregated", async (response) => {
    const metadata = member(await response.json(), "metadata");
    expect(numberField(metadata, "total_api_requests")).toBeGreaterThanOrEqual(PROMPTS.length);
  });
  await expect(page.getByText("API Requests", { exact: true })).toBeVisible();
});
