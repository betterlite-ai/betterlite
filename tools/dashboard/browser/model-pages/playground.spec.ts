import { expect, test } from "@playwright/test";
import type { Server } from "http";
import { uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";
import { member, nextCall, responseField, select, signInAt, succeeded, textField } from "../admin-pages/flows";
import { BLOCKED_WORD, CHAT_MODEL, GUARDRAIL, composer, mockBase, sendPrompt } from "./pages";
import { CHAT_REPLY, RESPONSES_REPLY, startProvider, type ProviderCall } from "./provider";

test.describe.configure({ mode: "serial", timeout: 300_000 });

const AGENT = "browser-agent";
const TRANSFORM_MODEL = "openai/gpt-4o-mini";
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
  await page.goto(uiPath("playground/"));
});

// The SDK base is the discovered proxy base, so the calls carry no /v1 prefix.
test("streams a chat reply and answers two Responses turns", async ({ page }) => {
  const watch = watchPage(page);
  await sendPrompt(page, "/v1/chat/completions", "/chat/completions", "Say pong");
  await expect(page.getByText(CHAT_REPLY.join("")).first()).toBeVisible();
  expect(calls.at(-1)).toEqual({ path: "/v1/chat/completions", model: CHAT_MODEL, stream: true });

  await sendPrompt(page, "/v1/responses", "/responses", "Name a prime number.");
  const second = nextCall(page, "POST", "/responses");
  await composer(page).fill("And the next one?");
  await composer(page).press("Enter");
  await succeeded(second);
  await expect(page.getByText(RESPONSES_REPLY)).toHaveCount(2);
  expect(calls.filter((call) => call.path === "/v1/responses")).toHaveLength(2);
  expectClean(watch);
});

test("compares two models on one prompt", async ({ page }) => {
  await page.getByRole("tab", { name: "Compare", exact: true }).click();
  const before = calls.length;
  await composer(page).fill("Which of you answers?");
  await page.getByRole("button", { name: "Send message" }).filter({ visible: true }).click();
  await expect.poll(() => calls.length - before, { message: "each panel calls the mock once" }).toBe(2);
  await expect(page.getByText(CHAT_REPLY.join(""))).toHaveCount(2);
});

test("a compliance quick test is blocked by the configured guardrail", async ({ page }) => {
  await page.getByRole("tab", { name: "Compliance", exact: true }).click();
  await page.getByRole("button", { name: "None selected" }).click();
  await page.getByRole("button", { name: GUARDRAIL }).click();
  await page.getByRole("button", { name: "1 selected" }).click();
  await page.getByPlaceholder("Enter text to test...").fill(`this prompt is ${BLOCKED_WORD}`);
  const tested = nextCall(page, "POST", "/utils/test_policies_and_guardrails");
  await page.getByRole("button", { name: "Test 1 guardrail" }).click();
  const sent: unknown = (await succeeded(tested)).request().postDataJSON();
  expect(member(sent, "guardrail_names")).toEqual([GUARDRAIL]);
  await expect(page.getByText(/^Blocked/).first()).toBeVisible();
});

test("transforms a request into the provider call without sending it", async ({ page }) => {
  await page.goto(uiPath("transform-request/"));
  // the route calls litellm itself, not the router, so the body names a provider model that OPENAI_API_BASE sends to the mock
  const request = { model: TRANSFORM_MODEL, messages: [{ role: "user", content: "hello" }] };
  await page.getByPlaceholder(/Press Cmd\/Ctrl \+ Enter to transform/).fill(JSON.stringify(request));
  const before = calls.length;
  const transformed = nextCall(page, "POST", "/utils/transform_request");
  await page.getByRole("button", { name: "Transform", exact: true }).click();
  const body: unknown = await (await succeeded(transformed)).json();
  expect(textField(body, "raw_request_api_base")).toContain(mockBase());
  await expect(page.getByText("Transformed Request")).toBeVisible();
  expect(calls.length, "the transformed request is never sent").toBe(before);
});

test("creates an agent in the agent builder, chats with it and deletes it", async ({ page }) => {
  await page.getByRole("tab", { name: "Agent Builder (Experimental)" }).click();
  await page.getByRole("button", { name: "Add agent" }).click();
  await page.getByPlaceholder("My Agent").fill(AGENT);
  await page.getByPlaceholder("You are a helpful assistant...").fill("Answer in two words.");
  await select(page, page.getByRole("combobox", { name: "Underlying LLM" }), CHAT_MODEL);
  const saved = nextCall(page, "POST", "/model/new");
  await page.getByRole("button", { name: "Save Agent" }).click();
  const agent = await succeeded(saved);
  expect(member(member(agent.request().postDataJSON(), "litellm_params"), "model")).toBe(`litellm_agent/${CHAT_MODEL}`);
  const agentId = await responseField(agent, "model_id");

  await page.getByRole("button", { name: "Test in Chat" }).click();
  const answered = nextCall(page, "POST", "/chat/completions");
  await composer(page).fill("Who are you?");
  await composer(page).press("Enter");
  expect(member((await succeeded(answered)).request().postDataJSON(), "model")).toBe(AGENT);
  await expect(page.getByText(CHAT_REPLY.join("")).first()).toBeVisible();

  await page.getByRole("tab", { name: "Configure" }).click();
  await page.getByRole("button", { name: "Delete", exact: true }).click();
  const deleted = nextCall(page, "POST", "/model/delete");
  await page.getByRole("alertdialog", { name: "Delete agent" }).getByRole("button", { name: "Delete" }).click();
  expect((await succeeded(deleted)).request().postDataJSON()).toEqual({ id: agentId });
});
