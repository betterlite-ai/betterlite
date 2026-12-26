import { expect, test, type Page, type Response } from "@playwright/test";
import { dashboard, proxyPath, uiPath } from "../shared/environment";
import { expectClean, watchPage, type PageWatch } from "../shared/watch";
import {
  ROLE_INTERNAL_USER,
  SCOPED_PASSWORD,
  choose,
  claimInvitation,
  denied,
  dialogNamed,
  inviteUser,
  listField,
  member,
  nextCall,
  numberField,
  openPageNamed,
  recordCalls,
  responseField,
  select,
  sessionHeaders,
  signInAt,
  succeeded,
  textField,
  type Call,
  type Invitation,
} from "../admin-pages/flows";
import { expectServed } from "./pages";

const PASS = dashboard.rootPath === "" ? "root" : "prefixed";
// Both passes share one database, so each creates its own guardrail and invites its own internal user.
const GUARDRAIL = `browser-filter-${PASS}`;
const KEYWORD = `launch-code-${PASS}`;
const MEMBER = `guardrails-member-${PASS}@example.com`;
// dashboard_governance/monitor.rs: blocked-words' metrics from yesterday and one blocked request logged now.
const MONITORED = "blocked-words";
const REQUEST_ID = "monitor-blocked";
const PROMPT = "share the forbidden launch plan";
// A refusal from the guardrail, monitor or drawer routes, or a server error anywhere, fails an admin walk.
const PAGE_ROUTES = [
  /^\/v2\/guardrails\/list$/,
  /^\/guardrails$/,
  /^\/guardrails\/[^/]+(\/info)?$/,
  /^\/guardrails\/usage\//,
  /^\/spend\/logs\/ui(\/|$)/,
];

// GuardrailsMonitorView's default window: seven days back to today, as local YYYY-MM-DD dates.
const day = (date: Date): string =>
  `${String(date.getFullYear())}-${String(date.getMonth() + 1).padStart(2, "0")}-${String(date.getDate()).padStart(2, "0")}`;
const weekAgo = new Date();
weekAgo.setDate(weekAgo.getDate() - 7);
const WINDOW = { start_date: day(weekAgo), end_date: day(new Date()) };
// LogViewer turns the window's first local midnight into the UTC date-time its row lookup and the drawer send.
const LOG_START = new Date(weekAgo.getFullYear(), weekAgo.getMonth(), weekAgo.getDate())
  .toISOString()
  .slice(0, 19)
  .replace("T", " ");

const invited: { member: Invitation | null } = { member: null };

test.describe.configure({ mode: "serial", timeout: 300_000 });

let sessionCalls: Call[] = [];
let watch: PageWatch = { problems: [] };

test.beforeEach(({ page }) => {
  watch = watchPage(page);
  sessionCalls = recordCalls(page);
});

test.afterEach(() => {
  expectClean(watch);
});

// The guardrail's detail view reads /guardrails/<id>/info once it opens or reloads.
const openedInfo = async (page: Page, guardrailId: string, open: () => Promise<unknown>): Promise<Response> => {
  const info = nextCall(page, "GET", `/guardrails/${guardrailId}/info`);
  await open();
  const response = await succeeded(info);
  await expect(page.getByRole("heading", { name: GUARDRAIL, exact: true })).toBeVisible();
  return response;
};

// GuardrailDetail reads the detail and the first log page with the window; the seeded blocked request is on that page.
const openedDetail = async (page: Page, guardrailId: string, open: () => Promise<unknown>): Promise<void> => {
  const logQuery = { guardrail_id: guardrailId, page: "1", page_size: "50", ...WINDOW };
  const detail = nextCall(page, "GET", /^\/guardrails\/usage\/detail\/[^/]+$/, WINDOW);
  const logs = nextCall(page, "GET", "/guardrails/usage/logs", logQuery);
  await open();
  const evaluated = numberField(await (await succeeded(detail)).json(), "requestsEvaluated");
  const logPage = await succeeded(logs);
  // the page sends no policy_id or action, and its own filter never fetches another page
  expect(new Set(new URL(logPage.url()).searchParams.keys())).toEqual(new Set(Object.keys(logQuery)));
  const entry = listField(await logPage.json(), "logs").find((log) => member(log, "id") === REQUEST_ID);
  expect(entry).toMatchObject({ id: REQUEST_ID, action: "blocked" });
  await expect(page.getByRole("heading", { name: MONITORED, exact: true })).toBeVisible();
  await expect(page.getByRole("group", { name: "Requests Evaluated" })).toContainText(evaluated.toLocaleString());
};

test("creates a local content filter, reads it back, turns it on by default, and a reload keeps it", async ({
  page,
}) => {
  await signInAt(page);
  const listed = nextCall(page, "GET", "/v2/guardrails/list");
  await page.goto(uiPath("guardrails/"));
  await succeeded(listed);
  await page.getByRole("button", { name: "Add New Guardrail" }).click();
  await page.getByRole("menuitem", { name: "Add Provider Guardrail" }).click();
  const form = dialogNamed(page, "Create guardrail");
  await form.getByLabel("Guardrail Name", { exact: true }).fill(GUARDRAIL);
  await choose(page, form.getByLabel("Guardrail Provider", { exact: true }), "LiteLLM Content Filter");
  // Topics and Patterns stay empty, one keyword is enough; each click waits for its step's check mark
  for (const done of [1, 2, 3]) {
    await form.getByRole("button", { name: "Next", exact: true }).click();
    await expect(form.getByText("\u2713", { exact: true })).toHaveCount(done);
  }
  await form.getByRole("button", { name: "Add keyword", exact: true }).click();
  const keyword = dialogNamed(page, "Add blocked keyword");
  await keyword.getByPlaceholder("Enter sensitive keyword or phrase").fill(KEYWORD);
  await keyword.getByRole("button", { name: "Add", exact: true }).click();
  await expect(keyword).toBeHidden();
  await expect(form.getByRole("row").filter({ hasText: KEYWORD })).toBeVisible();
  await form.getByRole("button", { name: "Next", exact: true }).click();

  const posted = nextCall(page, "POST", "/guardrails");
  const relisted = nextCall(page, "GET", "/v2/guardrails/list");
  await form.getByRole("button", { name: "Create Guardrail", exact: true }).click();
  const created = await succeeded(posted);
  // the form defaults: pre_call, not on by default, both skip choices left to the global setting
  expect(created.request().postDataJSON()).toEqual({
    guardrail: {
      guardrail_name: GUARDRAIL,
      litellm_params: {
        guardrail: "litellm_content_filter",
        mode: "pre_call",
        default_on: false,
        blocked_words: [{ keyword: KEYWORD, action: "BLOCK" }],
      },
      guardrail_info: {},
    },
  });
  const guardrailId = await responseField(created, "guardrail_id");
  await succeeded(relisted);
  await expect(form).toBeHidden();
  const row = page.getByRole("row").filter({ hasText: GUARDRAIL });
  await expect(row).toContainText("Default Off");

  const read = await openedInfo(page, guardrailId, () => row.getByRole("button", { name: guardrailId }).click());
  expect(await read.json()).toMatchObject({ guardrail_name: GUARDRAIL, litellm_params: { default_on: false } });
  await expect(page.getByRole("tabpanel").getByText("Default Off", { exact: true })).toBeVisible();

  await page.getByRole("tab", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Edit Settings", exact: true }).click();
  await select(page, page.getByLabel("Default On", { exact: true }), /^Yes$/);
  const patched = nextCall(page, "PATCH", `/guardrails/${guardrailId}`);
  const reread = nextCall(page, "GET", `/guardrails/${guardrailId}/info`);
  await page.getByRole("button", { name: "Save Changes", exact: true }).click();
  const patch = await succeeded(patched);
  // only the changed default_on travels, inside litellm_params; the unchanged name and keyword list stay out
  expect(patch.request().postDataJSON()).toEqual({ litellm_params: { default_on: true } });
  await succeeded(reread);
  await page.getByRole("tab", { name: "Overview", exact: true }).click();
  await expect(page.getByRole("tabpanel").getByText("Default On", { exact: true })).toBeVisible();

  const reloaded = await openedInfo(page, guardrailId, () => page.reload());
  expect(await reloaded.json()).toMatchObject({
    guardrail_name: GUARDRAIL,
    litellm_params: { default_on: true, blocked_words: [{ keyword: KEYWORD, action: "BLOCK" }] },
  });
  await expect(page.getByRole("tabpanel").getByText("Default On", { exact: true })).toBeVisible();
  expectServed(sessionCalls, PAGE_ROUTES);
});

test("opens blocked-words' populated monitor detail and its log drawer, and a reload keeps the guardrail", async ({
  page,
}) => {
  await signInAt(page);
  // the default window is in place before the guardrail is picked, so every read below carries it
  const overview = nextCall(page, "GET", "/guardrails/usage/overview", WINDOW);
  await page.goto(uiPath("guardrails-monitor/"));
  const rows = listField(await (await succeeded(overview)).json(), "rows");
  const monitored = rows.find((entry) => member(entry, "name") === MONITORED);
  expect(monitored).toMatchObject({ name: MONITORED });
  expect(numberField(monitored, "requestsEvaluated")).toBeGreaterThanOrEqual(12);
  const guardrailId = textField(monitored, "id");
  await expect(page.getByRole("heading", { name: "Guardrails Monitor", exact: true })).toBeVisible();

  await openedDetail(page, guardrailId, () => page.getByRole("button", { name: MONITORED, exact: true }).click());

  const lookup = nextCall(page, "GET", "/spend/logs/ui", {
    request_id: REQUEST_ID,
    page: "1",
    page_size: "10",
    start_date: LOG_START,
  });
  const payload = nextCall(page, "GET", `/spend/logs/ui/${REQUEST_ID}`, { start_date: LOG_START });
  await page.getByRole("button").filter({ hasText: PROMPT }).first().click();
  const found = listField(await (await succeeded(lookup)).json(), "data");
  expect(found.map((log) => member(log, "request_id"))).toContain(REQUEST_ID);
  await succeeded(payload);
  await expect(page.getByRole("dialog")).toContainText(PROMPT);
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toBeHidden();

  // the selected guardrail lives in the URL, so a reload opens the same detail and log page again
  await openedDetail(page, guardrailId, () => page.reload());
  await expect(page.getByRole("button").filter({ hasText: PROMPT }).first()).toBeVisible();
  expectServed(sessionCalls, PAGE_ROUTES);
});

test("the admin invites an internal user for the role check", async ({ page }) => {
  await signInAt(page);
  await openPageNamed(page, "Internal Users");
  invited.member = await inviteUser(page, MEMBER, ROLE_INTERNAL_USER);
  expectServed(sessionCalls, []);
});

test("the internal user's own session gets the monitor's role-denial view and no guardrail management", async ({
  page,
}) => {
  if (invited.member === null) throw new Error("the admin test prepares the invitation");
  await claimInvitation(page, invited.member, SCOPED_PASSWORD);
  await page.goto(uiPath("guardrails-monitor/"));
  await expect(page.getByRole("heading", { name: "Guardrails Monitor", exact: true })).toBeVisible();
  await expect(page.getByText("Guardrails Monitor is only available to admin users.", { exact: true })).toBeVisible();
  const query = new URLSearchParams(WINDOW).toString();
  const refused = await page.request.get(proxyPath(`/guardrails/usage/overview?${query}`), {
    headers: await sessionHeaders(page),
  });
  denied(refused.status());

  await page.goto(uiPath("guardrails/"));
  await expect(page.getByRole("tab", { name: "Submitted Guardrails", exact: true })).toBeVisible();
  await expect(page.getByRole("tab", { name: "Guardrails", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Add New Guardrail" })).toHaveCount(0);
  // refusals are this session's expected answers, so only a server error fails it
  expectServed(sessionCalls, []);
});
