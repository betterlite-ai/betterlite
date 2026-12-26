import { expect, type Locator, type Page, type Response } from "@playwright/test";
import { dashboard, proxyPath, uiPath } from "../shared/environment";
import { sessionKey, signIn } from "../shared/session";

export interface ManagementPage {
  readonly link: string | RegExp;
  readonly route: string;
  readonly marker: (page: Page) => Locator;
}

// The six access-control pages in menu order, each with an element that only renders once its data is in.
export const MANAGEMENT_PAGES: readonly ManagementPage[] = [
  { link: "Virtual Keys", route: "api-keys", marker: (page) => page.getByPlaceholder(/^Search by key alias or ID/) },
  { link: "Teams", route: "teams", marker: (page) => page.getByRole("tab", { name: "Your Teams" }) },
  {
    link: /^Projects/,
    route: "projects",
    marker: (page) => page.getByRole("alert").filter({ hasText: "Project management is unavailable in this build" }),
  },
  { link: "Internal Users", route: "users", marker: (page) => page.getByPlaceholder(/^Search by email or ID/) },
  { link: "Organizations", route: "organizations", marker: (page) => page.getByTestId("organizations-table") },
  { link: "Access Groups", route: "access-groups", marker: (page) => page.getByPlaceholder(/^Search groups by name/) },
];

export const ROLE_INTERNAL_USER = /^Internal User \(Create\/Delete\/View\)/;
export const ROLE_ADMIN_VIEWER = /^Admin \(View Only\)/;

// scoped-roles claims these identities and prefixed signs the viewer in again on the same database.
// The password meets the default local policy: 12 characters, both cases, a digit and a symbol.
export const SCOPED_PASSWORD = "Scoped-Browser-2026!";
export const VIEWER = "viewer@example.com";

export interface Call {
  readonly method: string;
  readonly path: string;
  readonly query: URLSearchParams;
  readonly status: number;
}

const pathOf = (response: Response): string => new URL(response.url()).pathname;

// A string route is one exact proxy path; a pattern is tested against the path below SERVER_ROOT_PATH.
const routeMatches = (path: string, route: string | RegExp): boolean => {
  if (typeof route === "string") return path === proxyPath(route);
  return path.startsWith(dashboard.rootPath) && route.test(path.slice(dashboard.rootPath.length));
};

// Every fetch the dashboard makes from now on, with the status the proxy answered.
export const recordCalls = (page: Page): Call[] => {
  const calls: Call[] = [];
  page.on("response", (response) => {
    const type = response.request().resourceType();
    if (type !== "fetch" && type !== "xhr") return;
    const url = new URL(response.url());
    calls.push({
      method: response.request().method(),
      path: url.pathname,
      query: url.searchParams,
      status: response.status(),
    });
  });
  return calls;
};

export const statusesOf = (calls: readonly Call[], route: string): number[] =>
  calls.filter((entry) => entry.path === proxyPath(route)).map((entry) => entry.status);

// Starts waiting for the page's own request, with every given query parameter when there are any; await the
// result after the click that sends it.
export const nextCall = (
  page: Page,
  method: string,
  route: string | RegExp,
  query: Readonly<Record<string, string>> = {},
): Promise<Response> =>
  page.waitForResponse((response) => {
    const sent = new URL(response.url()).searchParams;
    const queried = Object.entries(query).every(([name, value]) => sent.get(name) === value);
    return response.request().method() === method && routeMatches(pathOf(response), route) && queried;
  });

// The access-group create answers 201 and its delete 204, as in LiteLLM; the other page writes answer 200.
export const succeeded = async (pending: Promise<Response>, status = 200): Promise<Response> => {
  const response = await pending;
  expect(response.status(), `${response.request().method()} ${pathOf(response)}`).toBe(status);
  return response;
};

export const denied = (status: number): void => {
  expect([401, 403], "the proxy refuses the write").toContain(status);
};

export const member = (body: unknown, name: string): unknown =>
  typeof body === "object" && body !== null ? Reflect.get(body, name) : undefined;

// The named string field of a JSON object, from a response body or a sent request body.
export const textField = (body: unknown, name: string): string => {
  const value = member(body, name);
  if (typeof value !== "string" || value === "") throw new Error(`no ${name} in ${JSON.stringify(body)}`);
  return value;
};

export const listField = (body: unknown, name: string): unknown[] => {
  const value = member(body, name);
  if (!Array.isArray(value)) throw new Error(`no ${name} list in ${JSON.stringify(body)}`);
  return value;
};

export const numberField = (body: unknown, name: string): number => {
  const value = member(body, name);
  if (typeof value !== "number") throw new Error(`no number ${name} in ${JSON.stringify(body)}`);
  return value;
};

export const responseField = async (response: Response, name: string): Promise<string> => {
  const body: unknown = await response.json();
  return textField(body, name);
};

export const leaveLogin = async (page: Page): Promise<void> => {
  await page.waitForURL((url) => url.pathname.startsWith(uiPath("")) && !url.pathname.includes("/login"));
  await expect(page.getByRole("complementary")).toBeVisible();
};

export const signInAt = async (page: Page, username = dashboard.username, password = dashboard.password) => {
  await page.goto(uiPath("login/"));
  await signIn(page, username, password);
  await leaveLogin(page);
};

export const signOut = async (page: Page): Promise<void> => {
  await page.locator('button[aria-label^="Account menu"]').first().click();
  const revoked = nextCall(page, "POST", "/session/logout");
  await page.getByTestId("sidebar-account-menu-panel").getByText("Logout", { exact: true }).click();
  await succeeded(revoked);
  await page.waitForURL((url) => url.pathname.startsWith(uiPath("login")));
};

export const openPage = async (page: Page, entry: ManagementPage): Promise<void> => {
  const exact = typeof entry.link === "string";
  await page.getByRole("complementary").getByRole("link", { name: entry.link, exact }).click();
  await page.waitForURL((url) => url.pathname.replace(/\/$/, "") === uiPath(entry.route));
  await expect(entry.marker(page)).toBeVisible();
};

export const openPageNamed = async (page: Page, link: string): Promise<void> => {
  const entry = MANAGEMENT_PAGES.find((candidate) => candidate.link === link);
  if (entry === undefined) throw new Error(`${link} is not a management page`);
  await openPage(page, entry);
};

// Types into a combobox and picks the first option whose name contains the text.
export const choose = async (page: Page, input: Locator, text: string): Promise<void> => {
  await input.click();
  await input.fill(text);
  await page.getByRole("option", { name: text }).first().click();
};

// Opens a select trigger and picks the option with the given name.
export const select = async (page: Page, trigger: Locator, option: string | RegExp): Promise<void> => {
  await trigger.click();
  await page.getByRole("option", { name: option }).first().click();
};

export const dialogNamed = (page: Page, name: string): Locator => page.getByRole("dialog", { name });

// Confirms a DeleteResourceModal, typing the confirmation text when the modal asks for it.
export const confirmDelete = async (page: Page, title: string, confirmation?: string): Promise<void> => {
  const dialog = dialogNamed(page, title);
  if (confirmation !== undefined) await dialog.getByPlaceholder(confirmation, { exact: true }).fill(confirmation);
  await dialog.getByRole("button", { name: "Delete", exact: true }).click();
};

export interface Invitation {
  readonly userId: string;
  readonly email: string;
  readonly link: string;
}

// Creates a user through the Invite User form without mail and reads the invitation dialog it opens.
export const inviteUser = async (page: Page, email: string, role: RegExp): Promise<Invitation> => {
  await page.getByRole("button", { name: "+ Invite User", exact: true }).click();
  const form = dialogNamed(page, "Invite User");
  await form.getByLabel("User Email").fill(email);
  await select(page, form.getByLabel("Global Proxy Role"), role);
  await form.getByRole("checkbox", { name: "Send invitation email" }).uncheck();
  const created = nextCall(page, "POST", "/user/new");
  const invited = nextCall(page, "POST", "/invitation/new");
  await form.getByRole("button", { name: "Invite User", exact: true }).click();
  const createdResponse = await succeeded(created);
  const sent: unknown = createdResponse.request().postDataJSON();
  expect([textField(sent, "user_email"), member(sent, "send_invite_email"), member(sent, "password")]).toEqual([
    email,
    false,
    undefined,
  ]);
  const userId = await responseField(createdResponse, "user_id");
  const invitationResponse = await succeeded(invited);
  const invitationId = await responseField(invitationResponse, "id");
  const link = `${dashboard.origin}${uiPath("onboarding")}?invitation_id=${invitationId}`;
  const shown = dialogNamed(page, "Invitation Link");
  await expect(shown.getByText(userId, { exact: true })).toBeVisible();
  await expect(shown.getByText(link, { exact: true })).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(shown).toBeHidden();
  await page.keyboard.press("Escape");
  await expect(form).toBeHidden();
  return { userId, email, link };
};

// Claims an invitation, or a reset-password link with the Reset Password action, through the retained onboarding
// form, then signs out and back in with the new password.
export const claimInvitation = async (
  page: Page,
  invitation: Invitation,
  password: string,
  action: "Sign Up" | "Reset Password" = "Sign Up",
): Promise<void> => {
  const credentials = nextCall(page, "GET", "/onboarding/get_token");
  await page.goto(invitation.link);
  await succeeded(credentials);
  await expect(page.getByLabel("Email Address")).toHaveValue(invitation.email);
  await page.getByLabel("Password", { exact: true }).fill(password);
  const claimed = nextCall(page, "POST", "/onboarding/claim_token");
  await page.getByRole("button", { name: action, exact: true }).click();
  const claim = await succeeded(claimed);
  const sent: unknown = claim.request().postDataJSON();
  expect([textField(sent, "user_id"), textField(sent, "password")]).toEqual([invitation.userId, password]);
  await leaveLogin(page);
  await signOut(page);
  await signIn(page, invitation.email, password);
  await leaveLogin(page);
};

// The bearer header the dashboard itself sends for this browser session.
export const sessionHeaders = async (page: Page): Promise<Record<string, string>> => ({
  [dashboard.authHeader]: `Bearer ${await sessionKey(page.context())}`,
});

// A reload makes Teams fetch the list this role receives, and resending it proves sessionHeaders authenticates.
export const openTeams = async (page: Page): Promise<void> => {
  await openPageNamed(page, "Teams");
  const listed = nextCall(page, "GET", "/v2/team/list");
  await page.reload();
  const fetched = await succeeded(listed);
  const resent = await page.request.get(fetched.url(), { headers: await sessionHeaders(page) });
  expect(resent.status(), "the same session key reads the team list").toBe(200);
};

export const createTeam = async (page: Page, alias: string, organization?: string): Promise<string> => {
  await openPageNamed(page, "Teams");
  await page.getByTestId("create-team-button").click();
  const form = dialogNamed(page, "Create Team");
  await form.getByTestId("team-name-input").fill(alias);
  if (organization !== undefined) await choose(page, form.getByLabel(/^Organization/), organization);
  await form.getByLabel("Max Budget (USD)").fill("40");
  const created = nextCall(page, "POST", "/team/new");
  await form.getByTestId("create-team-submit").click();
  const teamId = await responseField(await succeeded(created), "team_id");
  await expect(form).toBeHidden();
  await expect(page.getByRole("button", { name: alias })).toBeVisible();
  return teamId;
};

export const openTeam = async (page: Page, alias: string): Promise<void> => {
  await page.getByRole("button", { name: alias }).first().click();
  await expect(page.getByRole("heading", { name: alias, exact: true })).toBeVisible();
};

export const addTeamMember = async (page: Page, email: string, role: "admin" | "user"): Promise<void> => {
  await page.getByRole("tab", { name: "Members", exact: true }).click();
  await page.getByRole("button", { name: "Add Member", exact: true }).click();
  const form = dialogNamed(page, "Add Team Member");
  await choose(page, form.getByLabel("Email", { exact: true }), email);
  await select(page, form.getByLabel("Member Role"), new RegExp(`^${role}`));
  const added = nextCall(page, "POST", "/team/member_add");
  await form.getByRole("button", { name: "Add Member", exact: true }).click();
  await succeeded(added);
  await expect(page.getByRole("row").filter({ hasText: email })).toBeVisible();
};
