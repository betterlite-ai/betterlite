import { expect, test, type Page } from "@playwright/test";
import { proxyPath } from "../shared/environment";
import {
  ROLE_ADMIN_VIEWER,
  ROLE_INTERNAL_USER,
  addTeamMember,
  claimInvitation,
  createTeam,
  denied,
  inviteUser,
  nextCall,
  openPageNamed,
  openTeam,
  sessionHeaders,
  signInAt,
  succeeded,
  type Invitation,
} from "./flows";

// meets the default local policy: 12 characters, both cases, a digit and a symbol
const PASSWORD = "Scoped-Browser-2026!";
const SCOPED_TEAM = "Scoped Team";
const OTHER_TEAM = "Other Team";
const TEAM_ADMIN = "team-lead@example.com";
const UNRELATED = "unrelated@example.com";
const VIEWER = "viewer@example.com";

const prepared = { scopedTeamId: "", otherTeamId: "", invitations: new Map<string, Invitation>() };

const invitationOf = (email: string): Invitation => {
  const invitation = prepared.invitations.get(email);
  if (invitation === undefined) throw new Error(`no invitation was prepared for ${email}`);
  return invitation;
};

// A reload makes Teams fetch the list this role receives, and resending it proves sessionHeaders authenticates.
const openTeams = async (page: Page): Promise<void> => {
  await openPageNamed(page, "Teams");
  const listed = nextCall(page, "GET", "/v2/team/list");
  await page.reload();
  const fetched = await succeeded(listed);
  const resent = await page.request.get(fetched.url(), { headers: await sessionHeaders(page) });
  expect(resent.status(), "the same session key reads the team list").toBe(200);
};

test.describe.configure({ mode: "serial", timeout: 300_000 });

test("admin prepares two teams, three invited identities and the team admin's membership", async ({ page }) => {
  await signInAt(page);
  prepared.scopedTeamId = await createTeam(page, SCOPED_TEAM);
  prepared.otherTeamId = await createTeam(page, OTHER_TEAM);
  await openPageNamed(page, "Internal Users");
  const identities: [string, RegExp][] = [
    [TEAM_ADMIN, ROLE_INTERNAL_USER],
    [UNRELATED, ROLE_INTERNAL_USER],
    [VIEWER, ROLE_ADMIN_VIEWER],
  ];
  for (const [email, role] of identities) {
    prepared.invitations.set(email, await inviteUser(page, email, role));
  }
  await openPageNamed(page, "Teams");
  await openTeam(page, SCOPED_TEAM);
  await addTeamMember(page, TEAM_ADMIN, "admin");
});

test("a team admin sees only its team and the proxy refuses its update of another team", async ({ page }) => {
  await claimInvitation(page, invitationOf(TEAM_ADMIN), PASSWORD);
  const sidebar = page.getByRole("complementary");
  await expect(sidebar.getByRole("link", { name: "Internal Users", exact: true })).toHaveCount(0);
  await expect(sidebar.getByRole("link", { name: "Organizations", exact: true })).toHaveCount(0);
  await openTeams(page);
  await expect(page.getByRole("button", { name: SCOPED_TEAM })).toBeVisible();
  await expect(page.getByRole("button", { name: OTHER_TEAM })).toHaveCount(0);
  await expect(page.getByTestId("create-team-button")).toHaveCount(0);
  await openTeam(page, SCOPED_TEAM);
  await page.getByRole("tab", { name: "Members", exact: true }).click();
  await expect(page.getByRole("row").filter({ hasText: TEAM_ADMIN })).toContainText(/admin/i);
  const refused = await page.request.post(proxyPath("/team/update"), {
    headers: await sessionHeaders(page),
    data: { team_id: prepared.otherTeamId, team_alias: "Taken Over" },
  });
  denied(refused.status());
});

test("an unrelated user sees no team and the proxy refuses its member add", async ({ page }) => {
  const invitation = invitationOf(UNRELATED);
  await claimInvitation(page, invitation, PASSWORD);
  await expect(page.getByRole("complementary").getByRole("link", { name: "Access Groups", exact: true })).toHaveCount(
    0,
  );
  await openTeams(page);
  await expect(page.getByRole("button", { name: SCOPED_TEAM })).toHaveCount(0);
  await expect(page.getByTestId("create-team-button")).toHaveCount(0);
  const refused = await page.request.post(proxyPath("/team/member_add"), {
    headers: await sessionHeaders(page),
    data: { team_id: prepared.scopedTeamId, member: { role: "admin", user_id: invitation.userId } },
  });
  denied(refused.status());
});

test("an admin viewer reads every team without write controls and the proxy refuses its create", async ({ page }) => {
  await claimInvitation(page, invitationOf(VIEWER), PASSWORD);
  await openTeams(page);
  await expect(page.getByRole("button", { name: SCOPED_TEAM })).toBeVisible();
  await expect(page.getByRole("button", { name: OTHER_TEAM })).toBeVisible();
  await expect(page.getByTestId("create-team-button")).toHaveCount(0);
  await openPageNamed(page, "Virtual Keys");
  await expect(page.getByTestId("create-key-button")).toHaveCount(0);
  await openPageNamed(page, "Internal Users");
  await expect(page.getByRole("button", { name: "+ Invite User" })).toHaveCount(0);
  await openPageNamed(page, "Organizations");
  await expect(page.getByRole("button", { name: "+ Create New Organization" })).toHaveCount(0);
  await openPageNamed(page, "Access Groups");
  await expect(page.getByRole("button", { name: "Create Access Group" })).toHaveCount(0);
  const refused = await page.request.post(proxyPath("/v1/access_group"), {
    headers: await sessionHeaders(page),
    data: { access_group_name: "Viewer Group" },
  });
  denied(refused.status());
});
