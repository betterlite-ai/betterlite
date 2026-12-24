import { expect, test } from "@playwright/test";
import { dashboard } from "../shared/environment";
import { sessionKey } from "../shared/session";
import { expectClean, watchPage } from "../shared/watch";
import {
  MANAGEMENT_PAGES,
  dialogNamed,
  nextCall,
  openPage,
  openPageNamed,
  recordCalls,
  signInAt,
  succeeded,
} from "./flows";

const GROUP = "Prefixed Readers";

test.describe.configure({ timeout: 300_000 });

test("keeps the six pages and a create with its readback on the discovered base and header", async ({
  page,
  context,
}) => {
  expect([dashboard.rootPath, dashboard.authHeader]).toEqual(["/gateway", "X-Betterlite-Key"]);
  const watch = watchPage(page);
  const calls = recordCalls(page);
  await signInAt(page);
  for (const entry of MANAGEMENT_PAGES) {
    await openPage(page, entry);
  }
  expect(calls.filter((entry) => !entry.path.startsWith(`${dashboard.rootPath}/`))).toEqual([]);

  await openPageNamed(page, "Access Groups");
  await page.getByRole("button", { name: "Create Access Group" }).click();
  const form = dialogNamed(page, "Create Access Group");
  await form.getByLabel("Group Name").fill(GROUP);
  const created = nextCall(page, "POST", "/v1/access_group");
  await form.getByRole("button", { name: "Create Group", exact: true }).click();
  const sent = await (await succeeded(created)).request().allHeaders();
  expect([sent[dashboard.authHeader.toLowerCase()], sent.authorization]).toEqual([
    `Bearer ${await sessionKey(context)}`,
    undefined,
  ]);

  await page.reload();
  await expect(page.getByPlaceholder(/^Search groups by name/)).toBeVisible();
  await expect(page.getByRole("row").filter({ hasText: GROUP })).toBeVisible();
  expectClean(watch);
});
