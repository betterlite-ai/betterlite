import { expect, test } from "@playwright/test";
import { dashboard, uiPath } from "../shared/environment";
import { dialogNamed, nextCall, signInAt, succeeded, textField } from "../admin-pages/flows";
import { CHAT_MODEL } from "./pages";

test.describe.configure({ timeout: 300_000 });

// The pinned dashboard has no control for enable_public_model_hub: a sessionless /ui/model_hub_table reads
// /public/model_hub on its own, so publishing the group is what puts it on the public table.
test("publishes a model on the AI Hub and a browser without a session finds it on the public table", async ({
  page,
  browser,
}) => {
  await signInAt(page);
  const groups = nextCall(page, "GET", "/model_group/info");
  await page.goto(uiPath("model-hub-table/"));
  await succeeded(groups);
  await page.getByRole("button", { name: "Select Models to Make Public" }).click();
  const form = dialogNamed(page, "Make Models Public");
  const row = form.getByText(CHAT_MODEL, { exact: true }).locator("xpath=../../..");
  await row.getByRole("checkbox").click();
  await form.getByRole("button", { name: "Next", exact: true }).click();
  const published = nextCall(page, "POST", "/model_group/make_public");
  await form.getByRole("button", { name: "Make Public", exact: true }).click();
  expect((await succeeded(published)).request().postDataJSON()).toEqual({ model_groups: [CHAT_MODEL] });

  const visitor = await browser.newContext();
  const outside = await visitor.newPage();
  const listed = nextCall(outside, "GET", "/public/model_hub");
  await outside.goto(`${dashboard.origin}${uiPath("model_hub_table/")}`);
  const hub: unknown = await (await succeeded(listed)).json();
  if (!Array.isArray(hub)) throw new Error(`the public hub answered ${JSON.stringify(hub)}`);
  const names = hub.map((entry) => textField(entry, "model_group"));
  expect(names).toContain(CHAT_MODEL);
  // the legacy table renders an empty list when the request fails, so the published name itself must show
  await expect(outside.getByText(CHAT_MODEL, { exact: true }).first()).toBeVisible();
  await visitor.close();
});
