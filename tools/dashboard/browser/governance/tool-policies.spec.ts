import { expect, test, type Locator, type Page } from "@playwright/test";
import { dashboard, uiPath } from "../shared/environment";
import { expectClean, watchPage, type PageWatch } from "../shared/watch";
import { listField, member, nextCall, recordCalls, select, signInAt, succeeded, type Call } from "../admin-pages/flows";
import { expectServed } from "./pages";

// dashboard_governance.rs seeds one tool per pass, untrusted input and trusted output, since both passes share a database.
const TOOL = `notes_read_${dashboard.rootPath === "" ? "root" : "prefixed"}`;
// The tool list and the policy write: a refusal there, or a server error anywhere, fails the walk.
const PAGE_ROUTES = [/^\/v1\/tool\//];

let sessionCalls: Call[] = [];
let watch: PageWatch = { problems: [] };

test.beforeEach(async ({ page }) => {
  watch = watchPage(page);
  sessionCalls = recordCalls(page);
  await signInAt(page);
});

test.afterEach(() => {
  expectClean(watch);
  expectServed(sessionCalls, PAGE_ROUTES);
});

// The table row's two dropdowns, input policy first.
const policies = (page: Page): Locator => page.getByRole("row").filter({ hasText: TOOL }).getByRole("combobox");

// ToolPoliciesPanel lists every tool with one GET and no query once the page loads; returns this pass's listed tool.
const listedTool = async (page: Page, load: (opened: Page) => Promise<unknown>): Promise<unknown> => {
  const listed = nextCall(page, "GET", "/v1/tool/list");
  await load(page);
  const response = await succeeded(listed);
  expect(new URL(response.url()).search, "the tool list sends no query").toBe("");
  return listField(await response.json(), "tools").find((tool) => member(tool, "tool_name") === TOOL);
};

test("changes one tool's input policy alone, and a reload keeps both policies", async ({ page }) => {
  const seeded = await listedTool(page, (opened) => opened.goto(uiPath("tool-policies/")));
  expect(seeded).toMatchObject({ tool_name: TOOL, input_policy: "untrusted", output_policy: "trusted" });
  await expect(page.getByRole("heading", { name: "Tool Policies", exact: true })).toBeVisible();
  await expect(policies(page).nth(0)).toHaveText("untrusted");
  await expect(policies(page).nth(1)).toHaveText("trusted");

  const posted = nextCall(page, "POST", "/v1/tool/policy");
  await select(page, policies(page).nth(0), "blocked");
  const write = await succeeded(posted);
  // the input dropdown posts only its own policy: no output policy, team, key hash or key alias
  expect(write.request().postDataJSON()).toEqual({ tool_name: TOOL, input_policy: "blocked" });
  await expect(policies(page).nth(0)).toHaveText("blocked");

  const reloaded = await listedTool(page, (opened) => opened.reload());
  expect(reloaded).toMatchObject({ tool_name: TOOL, input_policy: "blocked", output_policy: "trusted" });
  await expect(policies(page).nth(0)).toHaveText("blocked");
  await expect(policies(page).nth(1)).toHaveText("trusted");
});
