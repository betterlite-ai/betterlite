import { expect, test } from "@playwright/test";
import { proxyPath } from "../shared/environment";
import {
  ROLE_ADMIN_VIEWER,
  ROLE_INTERNAL_USER,
  SCOPED_PASSWORD,
  VIEWER,
  addTeamMember,
  claimInvitation,
  createTeam,
  denied,
  inviteUser,
  openPageNamed,
  openTeam,
  openTeams,
  sessionHeaders,
  signInAt,
  type Invitation,
} from "./flows";

const SCOPED_TEAM = "Scoped Team";
const OTHER_TEAM = "Other Team";
const TEAM_ADMIN = "team-lead@example.com";
const UNRELATED = "unrelated@example.com";

const prepared = { scopedTeamId: "", otherTeamId: "", invitations: new Map<string, Invitation>() };

const invitationOf = (email: string): Invitation => {
  const invitation = prepared.invitations.get(email);
  if (invitation === undefined) throw new Error(`no invitation was prepared for ${email}`);
  return invitation;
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
  await claimInvitation(page, invitationOf(TEAM_ADMIN), SCOPED_PASSWORD);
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
  await claimInvitation(page, invitation, SCOPED_PASSWORD);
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
  await claimInvitation(page, invitationOf(VIEWER), SCOPED_PASSWORD);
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
