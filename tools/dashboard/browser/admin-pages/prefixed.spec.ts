import { expect, test } from "@playwright/test";
import { dashboard, proxyPath } from "../shared/environment";
import { sessionKey } from "../shared/session";
import { expectClean, watchPage } from "../shared/watch";
import {
  MANAGEMENT_PAGES,
  SCOPED_PASSWORD,
  VIEWER,
  denied,
  dialogNamed,
  nextCall,
  openPage,
  openPageNamed,
  openTeams,
  recordCalls,
  sessionHeaders,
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
  const sent = await (await succeeded(created, 201)).request().allHeaders();
  expect([sent[dashboard.authHeader.toLowerCase()], sent.authorization]).toEqual([
    `Bearer ${await sessionKey(context)}`,
    undefined,
  ]);

  await page.reload();
  await expect(page.getByPlaceholder(/^Search groups by name/)).toBeVisible();
  await expect(page.getByRole("row").filter({ hasText: GROUP })).toBeVisible();
  expectClean(watch);
});

// The root run claimed this viewer on the same database; openTeams proves the custom header authenticates it first.
test("the admin viewer keeps its read-only scope and the proxy refuses its create under the custom header", async ({
  page,
}) => {
  await signInAt(page, VIEWER, SCOPED_PASSWORD);
  await openTeams(page);
  await expect(page.getByTestId("create-team-button")).toHaveCount(0);
  const refused = await page.request.post(proxyPath("/v1/access_group"), {
    headers: await sessionHeaders(page),
    data: { access_group_name: "Prefixed Viewer Group" },
  });
  denied(refused.status());
});
