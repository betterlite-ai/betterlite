import { expect, test, type Page } from "@playwright/test";
import { readFile } from "fs/promises";
import { uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";
import {
  MANAGEMENT_PAGES,
  ROLE_INTERNAL_USER,
  addTeamMember,
  choose,
  confirmDelete,
  createTeam,
  dialogNamed,
  inviteUser,
  listField,
  nextCall,
  openPage,
  openPageNamed,
  openTeam,
  recordCalls,
  responseField,
  select,
  signInAt,
  statusesOf,
  succeeded,
  textField,
  type Call,
} from "./flows";

const ORGANIZATION = "Browser Org";
const ORGANIZATION_RENAMED = "Browser Org Renamed";
const TEAM = "Browser Team";
const TEAM_RENAMED = "Browser Team Renamed";
const GROUP = "Browser Readers";
const GROUP_DESCRIPTION = "Reads the browser models";
const KEY = "browser-key";
const KEY_RENAMED = "browser-key-renamed";
const USER_EMAIL = "member@example.com";
const USER_ALIAS = "Browser Member";

// Ids the proxy generates, carried from the creating test to the later ones in this serial file.
const created = { organizationId: "", teamId: "", groupId: "", userId: "", keyHash: "" };

test.describe.configure({ mode: "serial", timeout: 300_000 });

// The landing page loads the key list before a test body runs, so its calls are recorded from the first request on.
let sessionCalls: Call[] = [];

test.beforeEach(async ({ page }) => {
  sessionCalls = recordCalls(page);
  await signInAt(page);
});

const openKey = async (page: Page, alias: string) => {
  await openPageNamed(page, "Virtual Keys");
  await page.getByRole("button", { name: alias }).first().click();
  await expect(page.getByRole("heading", { name: alias })).toBeVisible();
};

const keyAction = async (page: Page, item: string, dialog: string, confirm: string) => {
  await page.getByRole("button", { name: "More key actions" }).click();
  await page.getByRole("menuitem", { name: item }).click();
  await dialogNamed(page, dialog).getByRole("button", { name: confirm, exact: true }).click();
};

test("opens the six management pages over the real list routes", async ({ page }) => {
  const watch = watchPage(page);
  for (const entry of MANAGEMENT_PAGES) {
    await openPage(page, entry);
  }
  for (const route of ["/key/list", "/v2/team/list", "/user/list", "/organization/list", "/v1/access_group"]) {
    expect(statusesOf(sessionCalls, route), route).toContain(200);
  }
  expect(statusesOf(sessionCalls, "/project/list")).toContain(404);
  expectClean(watch);
});

test("shows projects as unavailable with no create control and no cascading reads", async ({ page }) => {
  await openPageNamed(page, "Teams");
  const calls = recordCalls(page);
  const unavailable = page.getByRole("alert").filter({ hasText: "Project management is unavailable in this build" });
  await page
    .getByRole("complementary")
    .getByRole("link", { name: /^Projects/ })
    .click();
  await expect(unavailable).toBeVisible();
  await expect(page.getByRole("button", { name: "Create Project" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Retry" })).toHaveCount(0);
  await page.goto(`${uiPath("projects/")}?project=browser-project`);
  await expect(unavailable).toBeVisible();
  expect([...new Set(statusesOf(calls, "/project/list"))]).toEqual([404]);
  expect([...new Set(statusesOf(calls, "/project/info"))]).toEqual([404]);
  expect(calls.filter((entry) => ["/team/info", "/key/list"].some((route) => entry.path.endsWith(route)))).toEqual([]);
});

test("creates a user without mail and shows its invitation link", async ({ page }) => {
  await openPageNamed(page, "Internal Users");
  const invitation = await inviteUser(page, USER_EMAIL, ROLE_INTERNAL_USER);
  created.userId = invitation.userId;
  await expect(page.getByRole("row").filter({ hasText: USER_EMAIL })).toBeVisible();
});

test("creates an organization without a paid claim and a team inside it", async ({ page }) => {
  await openPageNamed(page, "Organizations");
  await page.getByRole("button", { name: "+ Create New Organization" }).click();
  const form = dialogNamed(page, "Create Organization");
  await form.getByLabel("Organization Name").fill(ORGANIZATION);
  await form.getByLabel("Max Budget (USD)").fill("25");
  const organization = nextCall(page, "POST", "/organization/new");
  await form.getByRole("button", { name: "Create Organization", exact: true }).click();
  created.organizationId = await responseField(await succeeded(organization), "organization_id");
  await expect(page.getByTestId("organizations-table").getByText(ORGANIZATION)).toBeVisible();

  created.teamId = await createTeam(page, TEAM, ORGANIZATION);
  const row = page.getByRole("row").filter({ hasText: TEAM });
  await expect(row).toContainText(ORGANIZATION);
});

test("creates an access group", async ({ page }) => {
  await openPageNamed(page, "Access Groups");
  await page.getByRole("button", { name: "Create Access Group" }).click();
  const form = dialogNamed(page, "Create Access Group");
  await form.getByLabel("Group Name").fill(GROUP);
  await form.getByLabel("Description").fill(GROUP_DESCRIPTION);
  const group = nextCall(page, "POST", "/v1/access_group");
  await form.getByRole("button", { name: "Create Group", exact: true }).click();
  created.groupId = await responseField(await succeeded(group, 201), "access_group_id");
  await expect(page.getByRole("row").filter({ hasText: GROUP })).toBeVisible();
});

test("creates a virtual key with team and access-group grants", async ({ page }) => {
  await openPageNamed(page, "Virtual Keys");
  await page.getByTestId("create-key-button").click();
  const form = dialogNamed(page, "Create New Key");
  await choose(page, form.getByPlaceholder("Search or select a team"), TEAM);
  await form.getByLabel("Key Name").fill(KEY);
  await form.getByRole("button", { name: "Optional Settings" }).click();
  await form.getByLabel("Max Budget (USD)").fill("12.5");
  await choose(page, form.getByPlaceholder("Select access groups (optional)"), GROUP);
  const generated = nextCall(page, "POST", "/key/generate");
  await form.getByRole("button", { name: "Create Key", exact: true }).click();
  const response = await succeeded(generated);
  const sent: unknown = response.request().postDataJSON();
  expect([textField(sent, "team_id"), listField(sent, "access_group_ids")]).toEqual([
    created.teamId,
    [created.groupId],
  ]);
  created.keyHash = await responseField(response, "token_id");
  const secret = await responseField(response, "key");
  const saved = dialogNamed(page, "Save your Key");
  await expect(saved.getByText(secret)).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("button", { name: KEY })).toBeVisible();
});

// The advanced section builds its fields from components.schemas.GenerateKeyRequest in the served /openapi.json.
test("renders the advanced key fields from the served schema", async ({ page }) => {
  await openPageNamed(page, "Virtual Keys");
  const schema = nextCall(page, "GET", "/openapi.json");
  await page.getByTestId("create-key-button").click();
  const form = dialogNamed(page, "Create New Key");
  await choose(page, form.getByPlaceholder("Search or select a team"), TEAM);
  await form.getByRole("button", { name: "Optional Settings" }).click();
  await form.getByRole("button", { name: "Advanced Settings" }).click();
  const served: unknown = await (await succeeded(schema)).json();
  expect(served).toMatchObject({
    components: { schemas: { GenerateKeyRequest: { properties: { soft_budget: { title: "Soft Budget" } } } } },
  });
  await expect(form.getByLabel("Soft Budget")).toBeVisible();
  await expect(form.getByLabel("Send Invite Email")).toBeVisible();
  await expect(form.getByText(/^Error: /)).toHaveCount(0);
});

test("edits the organization and keeps it over a refresh", async ({ page }) => {
  await openPageNamed(page, "Organizations");
  await page.getByTestId(`organization-actions-${created.organizationId}`).click();
  await page.getByTestId("organization-action-edit").click();
  await page.getByRole("button", { name: "Edit Settings" }).click();
  await page.getByLabel("Organization Name").fill(ORGANIZATION_RENAMED);
  await page.getByLabel("Max Budget (USD)").fill("");
  const patched = nextCall(page, "PATCH", `/v2/organization/${created.organizationId}`);
  await page.getByRole("button", { name: "Save Changes" }).click();
  const sent: unknown = (await succeeded(patched)).request().postDataJSON();
  expect(sent).toMatchObject({ organization_alias: ORGANIZATION_RENAMED, max_budget: null });
  await page.reload();
  await page.getByRole("tab", { name: "Settings" }).click();
  await expect(page.getByRole("heading", { name: ORGANIZATION_RENAMED })).toBeVisible();
  await expect(page.getByText("Max: No Limit")).toBeVisible();
  await page.getByRole("tab", { name: "Overview" }).click();
  await expect(page.getByRole("link", { name: TEAM })).toBeVisible();
});

test("edits the team and keeps it over a refresh", async ({ page }) => {
  await openPageNamed(page, "Teams");
  await openTeam(page, TEAM);
  await page.getByRole("tab", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Edit Settings" }).click();
  await page.getByLabel("Team Name").fill(TEAM_RENAMED);
  await page.getByLabel("Max Budget (USD)", { exact: true }).fill("");
  const updated = nextCall(page, "POST", "/team/update");
  await page.getByRole("button", { name: "Save Changes" }).click();
  const sent: unknown = (await succeeded(updated)).request().postDataJSON();
  expect(sent).toMatchObject({ team_id: created.teamId, team_alias: TEAM_RENAMED, max_budget: null });
  await page.reload();
  await expect(page.getByRole("heading", { name: TEAM_RENAMED, exact: true })).toBeVisible();
  await page.getByRole("tab", { name: "Settings", exact: true }).click();
  // the member budget line reads the same while no member budget is set, so a cleared team budget makes two
  await expect(page.getByText("Max Budget: No Limit")).toHaveCount(2);
});

test("edits the key and keeps it over a refresh with its team label", async ({ page }) => {
  await openKey(page, KEY);
  await page.getByRole("tab", { name: "Settings" }).click();
  await page.getByRole("button", { name: "Edit Settings" }).click();
  await page.getByLabel("Key Alias").fill(KEY_RENAMED);
  await page.getByLabel("Max Budget (USD)").fill("");
  const updated = nextCall(page, "POST", "/key/update");
  await page.getByRole("button", { name: "Save Changes" }).click();
  const sent: unknown = (await succeeded(updated)).request().postDataJSON();
  expect(sent).toMatchObject({ key_alias: KEY_RENAMED, max_budget: null });
  await page.reload();
  await expect(page.getByRole("heading", { name: KEY_RENAMED })).toBeVisible();
  await expect(page.getByText(TEAM_RENAMED).first()).toBeVisible();
  await expect(page.getByText("of Unlimited")).toBeVisible();
});

test("clears the access group description and lists the key it grants", async ({ page }) => {
  await openPageNamed(page, "Access Groups");
  await page.getByRole("button", { name: created.groupId }).click();
  await page.getByRole("button", { name: "Edit Access Group" }).click();
  const form = dialogNamed(page, "Edit Access Group");
  await form.getByLabel("Description").fill("");
  const edited = nextCall(page, "PUT", `/v1/access_group/${created.groupId}`);
  await form.getByRole("button", { name: "Save Changes" }).click();
  await succeeded(edited);
  await page.reload();
  await openPageNamed(page, "Access Groups");
  await page.getByRole("button", { name: created.groupId }).click();
  await expect(page.getByRole("heading", { name: GROUP })).toBeVisible();
  await expect(page.getByText(GROUP_DESCRIPTION)).toHaveCount(0);
  await expect(page.getByText(KEY_RENAMED)).toBeVisible();
});

test("edits the user and keeps it over a refresh", async ({ page }) => {
  await openPageNamed(page, "Internal Users");
  await page.getByRole("button", { name: created.userId }).click();
  await page.getByRole("tab", { name: "Details" }).click();
  await page.getByRole("button", { name: "Edit Settings" }).click();
  await page.getByLabel("User Alias").fill(USER_ALIAS);
  const updated = nextCall(page, "POST", "/user/update");
  await page.getByRole("button", { name: "Save Changes" }).click();
  const sent: unknown = (await succeeded(updated)).request().postDataJSON();
  expect(sent).toMatchObject({ user_id: created.userId, user_alias: USER_ALIAS });
  await page.reload();
  await page.getByRole("tab", { name: "Details" }).click();
  await expect(page.getByText(USER_ALIAS, { exact: true })).toBeVisible();
});

test("adds, promotes and removes a team member and exports the teams", async ({ page }) => {
  await openPageNamed(page, "Teams");
  await openTeam(page, TEAM_RENAMED);
  await addTeamMember(page, USER_EMAIL, "user");
  const row = page.getByRole("row").filter({ hasText: USER_EMAIL });
  await row.getByTestId("edit-member").click();
  const form = dialogNamed(page, "Edit Member");
  await select(page, form.getByLabel("Role"), "Admin");
  const updated = nextCall(page, "POST", "/team/member_update");
  await form.getByRole("button", { name: "Save Changes" }).click();
  await succeeded(updated);
  await expect(row).toContainText("admin");
  await row.getByTestId("delete-member").click();
  const removed = nextCall(page, "POST", "/team/member_delete");
  await confirmDelete(page, "Delete Team Member");
  await succeeded(removed);
  await expect(row).toHaveCount(0);

  await page.getByRole("button", { name: "Back to Teams" }).click();
  const download = page.waitForEvent("download");
  await page.getByRole("button", { name: "Export CSV" }).click();
  const csv = await readFile(await (await download).path(), "utf8");
  expect(csv.split("\n")[0]).toMatch(/^Team Alias,Team ID,Organization ID,Models,Max Budget \(USD\)/);
  expect(csv).toContain(`${TEAM_RENAMED},${created.teamId},${created.organizationId}`);
});

test("searches the user table", async ({ page }) => {
  await openPageNamed(page, "Internal Users");
  const searched = page.waitForResponse(
    (response) => new URL(response.url()).searchParams.get("search") === USER_EMAIL && response.status() === 200,
  );
  await page.getByPlaceholder(/^Search by email or ID/).fill(USER_EMAIL);
  await searched;
  await expect(page.getByRole("row").filter({ hasText: USER_EMAIL })).toBeVisible();
  await expect(page.getByRole("row").filter({ hasText: "admin@example.com" })).toHaveCount(0);
});

test("blocks, unblocks, resets, regenerates and deletes the key", async ({ page }) => {
  await openKey(page, KEY_RENAMED);
  const blocked = nextCall(page, "POST", "/key/block");
  await keyAction(page, "Block Key", "Block Key", "Block");
  await succeeded(blocked);
  await expect(page.getByText("Blocked", { exact: true })).toBeVisible();
  const unblocked = nextCall(page, "POST", "/key/unblock");
  await keyAction(page, "Unblock Key", "Unblock Key", "Unblock");
  await succeeded(unblocked);
  await expect(page.getByText("Blocked", { exact: true })).toHaveCount(0);
  const reset = nextCall(page, "POST", /^\/key\/[^/]+\/reset_spend$/);
  await keyAction(page, "Reset Spend", "Reset Key Spend", "Reset");
  expect((await succeeded(reset)).request().postDataJSON()).toEqual({ reset_to: 0 });

  await page.getByRole("button", { name: "Regenerate Key" }).click();
  const regenerate = dialogNamed(page, "Regenerate Virtual Key");
  const regenerated = nextCall(page, "POST", /^\/key\/[^/]+\/regenerate$/);
  await regenerate.getByRole("button", { name: "Regenerate", exact: true }).click();
  const secret = await responseField(await succeeded(regenerated), "key");
  await expect(regenerate.getByText(secret)).toBeVisible();
  await regenerate.getByRole("button", { name: "Close", exact: true }).click();

  await page.getByRole("button", { name: "More key actions" }).click();
  await page.getByRole("menuitem", { name: "Delete Key" }).click();
  const deleted = nextCall(page, "POST", "/key/delete");
  await confirmDelete(page, "Delete Key", KEY_RENAMED);
  await succeeded(deleted);
  await page.getByRole("complementary").getByRole("link", { name: "Logs", exact: true }).click();
  await page.getByRole("tab", { name: "Deleted Keys" }).click();
  await expect(page.getByRole("row").filter({ hasText: KEY_RENAMED })).toBeVisible();
});

test("deletes the access group, team, user and organization in order", async ({ page }) => {
  await openPageNamed(page, "Access Groups");
  await page.getByTestId(`access-group-actions-${created.groupId}`).click();
  await page.getByTestId("access-group-action-delete").click();
  const group = nextCall(page, "DELETE", `/v1/access_group/${created.groupId}`);
  await confirmDelete(page, "Delete Access Group");
  await succeeded(group, 204);
  await expect(page.getByRole("row").filter({ hasText: GROUP })).toHaveCount(0);

  await openPageNamed(page, "Teams");
  await page.getByTestId(`team-actions-${created.teamId}`).click();
  await page.getByTestId("team-action-delete").click();
  const team = nextCall(page, "POST", "/team/delete");
  await confirmDelete(page, "Delete Team?", TEAM_RENAMED);
  await succeeded(team);
  await expect(page.getByRole("button", { name: TEAM_RENAMED })).toHaveCount(0);

  await openPageNamed(page, "Internal Users");
  await page.getByTestId(`user-actions-${created.userId}`).click();
  await page.getByTestId("user-action-delete").click();
  const user = nextCall(page, "POST", "/user/delete");
  await confirmDelete(page, "Delete User?");
  expect((await succeeded(user)).request().postDataJSON()).toEqual({ user_ids: [created.userId] });
  await expect(page.getByRole("row").filter({ hasText: USER_EMAIL })).toHaveCount(0);

  await openPageNamed(page, "Organizations");
  await page.getByTestId(`organization-actions-${created.organizationId}`).click();
  await page.getByTestId("organization-action-delete").click();
  const organization = nextCall(page, "DELETE", "/organization/delete");
  await confirmDelete(page, "Delete Organization?");
  await succeeded(organization);
  await expect(page.getByTestId("organizations-table").getByText(ORGANIZATION_RENAMED)).toHaveCount(0);

  await page.getByRole("complementary").getByRole("link", { name: "Logs", exact: true }).click();
  await page.getByRole("tab", { name: "Deleted Teams" }).click();
  await expect(page.getByRole("row").filter({ hasText: TEAM_RENAMED })).toBeVisible();
});
