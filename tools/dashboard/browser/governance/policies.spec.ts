import { expect, test, type Page } from "@playwright/test";
import { dashboard, uiPath } from "../shared/environment";
import { expectClean, watchPage, type PageWatch } from "../shared/watch";
import {
  choose,
  dialogNamed,
  listField,
  nextCall,
  recordCalls,
  responseField,
  signInAt,
  succeeded,
  textField,
  type Call,
} from "../admin-pages/flows";

// dashboard_governance.rs runs this file at the root, then under /gateway on the same database: one policy per pass.
const POLICY = `care-escalation-${dashboard.rootPath === "" ? "root" : "prefixed"}`;
const DESCRIPTION = "Escalate care chats";
// The parent policy, both guardrails, the model and the aliased key come from dashboard_governance.rs.
const PARENT = "baseline";
const INHERITED = "blocked-words";
const GUARDRAIL = "secret-words";
const MODEL = "browser-model";
const KEY_ALIAS = "care-agent";
const VERSIONS = /^\/policies\/name\/[^/]+\/versions$/;
// The routes the policies page and its pickers call: a refusal there, or a server error anywhere, fails the walk.
const PAGE_ROUTES = [
  /^\/polic(y|ies)(\/|$)/,
  /^\/v2\/guardrails\/list$/,
  /^\/key\/list$/,
  /^\/team\/list$/,
  /^\/models$/,
];

// Ids the proxy generates, carried from the creating test to the later ones in this serial file.
const created = { policyId: "", attachmentId: "" };

test.describe.configure({ mode: "serial", timeout: 300_000 });

let sessionCalls: Call[] = [];
let watch: PageWatch = { problems: [] };

test.beforeEach(async ({ page }) => {
  watch = watchPage(page);
  sessionCalls = recordCalls(page);
  await signInAt(page);
});

test.afterEach(() => {
  expectClean(watch);
  const failed = sessionCalls.filter((call) => {
    const route = call.path.slice(dashboard.rootPath.length);
    return call.status >= 500 || (call.status >= 400 && PAGE_ROUTES.some((pattern) => pattern.test(route)));
  });
  const listed = failed.map((call) => `${String(call.status)} ${call.method} ${call.path}`);
  expect(listed, "refused page requests or server errors").toEqual([]);
});

const openPolicies = async (page: Page, tab: string): Promise<void> => {
  const listed = nextCall(page, "GET", "/policies/list");
  await page.getByRole("complementary").getByRole("link", { name: "Policies", exact: true }).click();
  await page.waitForURL((url) => url.pathname.replace(/\/$/, "") === uiPath("policies"));
  await succeeded(listed);
  await page.getByRole("tab", { name: tab, exact: true }).click();
};

// A multi-select keeps its options open after a pick, and they would cover the fields below it.
const closeOptions = async (page: Page, dialog: string): Promise<void> => {
  await dialogNamed(page, dialog).getByRole("heading", { name: dialog }).click();
  await expect(page.getByRole("listbox")).toBeHidden();
};

test("creates a policy with a parent, a guardrail and a model condition, then a draft version", async ({ page }) => {
  await openPolicies(page, "Policies");
  await page.getByRole("button", { name: "+ Add New Policy" }).click();
  const form = dialogNamed(page, "Create New Policy");
  // Simple Mode is preselected, so this first button only opens the simple form
  await form.getByRole("button", { name: "Create Policy", exact: true }).click();
  await form.getByLabel("Policy Name", { exact: true }).fill(POLICY);
  await form.getByLabel("Description", { exact: true }).fill(DESCRIPTION);
  await choose(page, form.getByLabel(/^Inherit From/), PARENT);
  await choose(page, form.getByLabel("Select guardrails to add", { exact: true }), GUARDRAIL);
  await closeOptions(page, "Create New Policy");
  const preview = form.getByRole("alert").filter({ hasText: "Resolved Guardrails" });
  await expect(preview).toContainText(INHERITED);
  await expect(preview).toContainText(GUARDRAIL);
  await choose(page, form.getByLabel(/^Model \(Optional\)/), MODEL);

  const posted = nextCall(page, "POST", "/policies");
  await form.getByRole("button", { name: "Create Policy", exact: true }).click();
  const policy = await succeeded(posted);
  expect(policy.request().postDataJSON()).toEqual({
    policy_name: POLICY,
    description: DESCRIPTION,
    inherit: PARENT,
    guardrails_add: [GUARDRAIL],
    guardrails_remove: [],
    condition: { model: MODEL },
  });
  created.policyId = await responseField(policy, "policy_id");
  await expect(form).toBeHidden();
  const row = page.getByRole("row").filter({ hasText: POLICY });
  await expect(row).toContainText(DESCRIPTION);
  await expect(row).toContainText(PARENT);

  await page.getByTestId(`policy-actions-${created.policyId}`).click();
  const listed = nextCall(page, "GET", VERSIONS);
  await page.getByRole("menuitem", { name: "Edit policy" }).click();
  expect(listField(await (await succeeded(listed)).json(), "versions")).toHaveLength(1);
  await expect(page.getByRole("button", { name: /^v1\s*production$/i })).toBeVisible();

  const drafted = nextCall(page, "POST", VERSIONS);
  await page.getByRole("button", { name: "+ New Version", exact: true }).click();
  const draft = await succeeded(drafted);
  // the page sends no source_policy_id, so the proxy copies the production version
  expect(draft.request().postDataJSON()).toEqual({});
  const version: unknown = await draft.json();
  expect(version).toMatchObject({ policy_name: POLICY, version_number: 2, version_status: "draft" });
  await expect(page.getByRole("button", { name: /^v2\s*draft$/i })).toBeVisible();
  await expect(page.getByRole("button", { name: "Publish", exact: true })).toBeVisible();

  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(row).toContainText("2 versions");
});

test("previews and creates a key-alias attachment for the policy", async ({ page }) => {
  await openPolicies(page, "Attachments");
  await page.getByRole("button", { name: "+ Add New Attachment" }).click();
  const form = dialogNamed(page, "Create Policy Attachment");
  await choose(page, form.getByLabel("Policies", { exact: true }), POLICY);
  await closeOptions(page, "Create Policy Attachment");
  await form.getByRole("radio", { name: /^Specific/ }).click();
  await choose(page, form.getByLabel("Keys", { exact: true }), KEY_ALIAS);
  await closeOptions(page, "Create Policy Attachment");
  // aliases, not key hashes, and no priority or default since neither field was touched
  const body = { policy_name: POLICY, keys: [KEY_ALIAS] };

  const estimated = nextCall(page, "POST", "/policies/attachments/estimate-impact");
  await form.getByRole("button", { name: "Estimate Impact", exact: true }).click();
  const impact = await succeeded(estimated);
  expect(impact.request().postDataJSON()).toEqual(body);
  const counted: unknown = await impact.json();
  expect(counted).toMatchObject({ affected_keys_count: 1, affected_teams_count: 0, sample_keys: [KEY_ALIAS] });
  const shown = form.getByRole("alert").filter({ hasText: "Impact Preview" });
  await expect(shown).toContainText("1 key");
  await expect(shown).toContainText(KEY_ALIAS);

  const posted = nextCall(page, "POST", "/policies/attachments");
  await form.getByRole("button", { name: "Create Attachment", exact: true }).click();
  const attachment = await succeeded(posted);
  expect(attachment.request().postDataJSON()).toEqual(body);
  created.attachmentId = await responseField(attachment, "attachment_id");
  await expect(form).toBeHidden();
  const row = page.getByRole("row").filter({ hasText: created.attachmentId });
  await expect(row).toContainText(POLICY);
  await expect(row).toContainText(KEY_ALIAS);
});

test("resolves the key and model context without force_sync and shows the matched policy", async ({ page }) => {
  await openPolicies(page, "Policy Simulator");
  await choose(page, page.getByLabel("Key Alias", { exact: true }), KEY_ALIAS);
  // the policy's model condition only applies once the context names that model
  await choose(page, page.getByLabel("Model", { exact: true }), MODEL);
  const posted = nextCall(page, "POST", "/policies/resolve");
  await page.getByRole("button", { name: "Simulate", exact: true }).click();
  const resolved = await succeeded(posted);
  expect(resolved.request().postDataJSON()).toEqual({ key_alias: KEY_ALIAS, model: MODEL });
  expect([...new URL(resolved.url()).searchParams.keys()]).toEqual([]);

  const result: unknown = await resolved.json();
  const effective = listField(result, "effective_guardrails");
  expect(effective).toContain(GUARDRAIL);
  const shown = page.getByText("Effective Guardrails", { exact: true }).locator("..");
  for (const guardrail of effective) {
    await expect(shown).toContainText(String(guardrail));
  }
  const match = listField(result, "matched_policies").find((entry) => textField(entry, "policy_name") === POLICY);
  if (match === undefined) throw new Error(`${POLICY} did not match ${JSON.stringify(result)}`);
  const row = page.getByRole("row").filter({ hasText: POLICY });
  await expect(row).toContainText(textField(match, "matched_via"));
  await expect(row).toContainText(GUARDRAIL);
});

test("shows the policy, its draft and the attachment again after a reload", async ({ page }) => {
  await openPolicies(page, "Policies");
  const policies = nextCall(page, "GET", "/policies/list");
  const attachments = nextCall(page, "GET", "/policies/attachments/list");
  await page.reload();
  await succeeded(policies);
  await succeeded(attachments);

  await page.getByRole("tab", { name: "Attachments", exact: true }).click();
  const attachment = page.getByRole("row").filter({ hasText: created.attachmentId });
  await expect(attachment).toContainText(POLICY);
  await expect(attachment).toContainText(KEY_ALIAS);

  await page.getByRole("tab", { name: "Policies", exact: true }).click();
  const row = page.getByRole("row").filter({ hasText: POLICY });
  for (const value of [DESCRIPTION, PARENT, GUARDRAIL, MODEL, "2 versions"]) {
    await expect(row).toContainText(value);
  }
  const detail = nextCall(page, "GET", `/policies/${created.policyId}`);
  const resolved = nextCall(page, "GET", `/policies/${created.policyId}/resolved-guardrails`);
  await row.getByRole("button", { name: POLICY }).click();
  await succeeded(detail);
  const guardrails = listField(await (await succeeded(resolved)).json(), "resolved_guardrails");
  expect(guardrails).toContain(GUARDRAIL);
  await expect(page.getByRole("heading", { name: POLICY, exact: true })).toBeVisible();
  await expect(page.getByText(created.policyId, { exact: true })).toBeVisible();
  await expect(page.getByText(DESCRIPTION, { exact: true })).toBeVisible();
  const shown = page.getByRole("alert").filter({ hasText: "Resolved Guardrails" });
  for (const guardrail of guardrails) {
    await expect(shown).toContainText(String(guardrail));
  }
});
