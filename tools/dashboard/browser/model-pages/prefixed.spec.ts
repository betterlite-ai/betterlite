import { expect, test } from "@playwright/test";
import type { Server } from "http";
import { dashboard, uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";
import { nextCall, signInAt, succeeded } from "../admin-pages/flows";
import { CHAT_MODEL, openModels, sendPrompt } from "./pages";
import { CHAT_REPLY, startProvider, type ProviderCall } from "./provider";

test.describe.configure({ timeout: 300_000 });

const calls: ProviderCall[] = [];
let provider: Server | undefined;

test.beforeAll(async () => {
  provider = await startProvider(calls);
});

test.afterAll(() => {
  provider?.close();
});

// dashboard_model_pages.rs restarts the binary with SERVER_ROOT_PATH=/gateway on the same database.
test("the model table and a streamed playground chat stay under the root path", async ({ page }) => {
  const watch = watchPage(page);
  const outside: string[] = [];
  page.on("request", (request) => {
    const type = request.resourceType();
    const url = new URL(request.url());
    if ((type === "fetch" || type === "xhr") && !url.pathname.startsWith(`${dashboard.rootPath}/`)) {
      outside.push(`${request.method()} ${url.pathname}`);
    }
  });
  await signInAt(page);
  await openModels(page, "Deployed Models");
  const searched = nextCall(page, "GET", "/v2/model/info", { search: CHAT_MODEL });
  await page.getByTestId("datatable-search").fill(CHAT_MODEL);
  await succeeded(searched);
  await expect(page.getByRole("row").filter({ hasText: CHAT_MODEL })).toHaveCount(1);

  await page.goto(uiPath("playground/"));
  await sendPrompt(page, "/v1/chat/completions", "/chat/completions", "Say pong");
  await expect(page.getByText(CHAT_REPLY.join("")).first()).toBeVisible();
  expect(calls.map((call) => call.stream)).toEqual([true]);
  expect(outside, "every dashboard request goes under the root path").toEqual([]);
  expectClean(watch);
});
