import { expect, test, type Page } from "@playwright/test";
import { DISCOVERY, dashboard, proxyPath, uiPath } from "../shared/environment";
import { expectClean, watchPage } from "../shared/watch";
import {
  ROLE_ADMIN_VIEWER,
  SCOPED_PASSWORD,
  VIEWER,
  claimInvitation,
  denied,
  inviteUser,
  nextCall,
  openPageNamed,
  sessionHeaders,
  signInAt,
  succeeded,
  type Invitation,
} from "../admin-pages/flows";
import {
  LAGOS,
  LOGS,
  MEMBER,
  USAGE_TOTALS,
  openLogWindow,
  pickUsageWindow,
  requestIds,
  resetLink,
  totalSpend,
} from "./pages";

test.use({ timezoneId: LAGOS });
test.describe.configure({ mode: "serial", timeout: 300_000 });

const prepared = { invitations: new Map<string, Invitation>() };

const invitationOf = (email: string): Invitation => {
  const invitation = prepared.invitations.get(email);
  if (invitation === undefined) throw new Error(`no invitation was prepared for ${email}`);
  return invitation;
};

// The dashboard sends no key to discovery, the login form and the UI settings read, as LiteLLM's networking.tsx does.
const KEYLESS: readonly string[] = [DISCOVERY, proxyPath("/v2/login"), proxyPath("/get/ui_settings")];

interface Sent {
  readonly path: string;
  readonly header: string | undefined;
  readonly authorization: string | undefined;
}

// Every management fetch from now on, with the discovered key header and any Authorization it carried.
const recordSent = (page: Page): Sent[] => {
  const sent: Sent[] = [];
  page.on("request", (request) => {
    const type = request.resourceType();
    const path = new URL(request.url()).pathname;
    if ((type !== "fetch" && type !== "xhr") || path.startsWith(uiPath(""))) return;
    const headers = request.headers();
    sent.push({ path, header: headers[dashboard.authHeader.toLowerCase()], authorization: headers.authorization });
  });
  return sent;
};

test("the admin opens CloudZero and a log link under the discovered base and header, then prepares two identities", async ({
  page,
}) => {
  expect([dashboard.rootPath, dashboard.authHeader]).toEqual(["/gateway", "X-Betterlite-Key"]);
  const watch = watchPage(page);
  const sent = recordSent(page);
  await signInAt(page);
  const settings = nextCall(page, "GET", "/cloudzero/settings");
  await page.goto(uiPath("logging-and-alerts/"));
  await page.getByRole("tab", { name: "CloudZero Cost Tracking" }).click();
  await succeeded(settings);
  await expect(page.getByText("No CloudZero Integration Found")).toBeVisible();

  const byId = nextCall(page, "GET", LOGS, { page_size: "1", request_id: "recent-one" });
  await page.goto(`${uiPath("logs/")}?log_id=recent-one`);
  expect(await requestIds(await succeeded(byId))).toEqual(["recent-one"]);
  await expect(page.getByRole("dialog")).toContainText("what changed today");

  expect(sent.filter((entry) => !entry.path.startsWith(`${dashboard.rootPath}/`))).toEqual([]);
  expect(sent.filter((entry) => entry.authorization !== undefined)).toEqual([]);
  expect(sent.filter((entry) => !KEYLESS.includes(entry.path)).map((entry) => entry.header)).not.toContain(undefined);
  expectClean(watch);

  await openPageNamed(page, "Internal Users");
  prepared.invitations.set(VIEWER, await inviteUser(page, VIEWER, ROLE_ADMIN_VIEWER));
  prepared.invitations.set(MEMBER.email, await resetLink(page, MEMBER.email));
});

test("the admin viewer reads cost tracking without its admin controls and the proxy refuses its discount write", async ({
  page,
}) => {
  await claimInvitation(page, invitationOf(VIEWER), SCOPED_PASSWORD);
  await page.goto(uiPath("cost-tracking/"));
  await expect(page.getByRole("button", { name: /^Pricing Calculator/ })).toBeVisible();
  await expect(page.getByRole("button", { name: /^Provider Discounts/ })).toHaveCount(0);
  await expect(page.getByRole("button", { name: /^Block Unpriced Models/ })).toHaveCount(0);
  const refused = await page.request.patch(proxyPath("/config/cost_discount_config"), {
    headers: await sessionHeaders(page),
    data: { openai: 0.5 },
  });
  denied(refused.status());
});

test("u-two signs in again from a reset link and sees only its own logs and spend", async ({ page }) => {
  await claimInvitation(page, invitationOf(MEMBER.email), SCOPED_PASSWORD, "Reset Password");
  await page.goto(uiPath("logs/"));
  expect(await requestIds(await openLogWindow(page))).toEqual(["two-x"]);
  await expect(page.locator('[data-row-id="two-x"]')).toBeVisible();

  await page.goto(uiPath("usage/"));
  const own = await pickUsageWindow(page, "/user/daily/activity/aggregated");
  expect(await totalSpend(own)).toBeCloseTo(USAGE_TOTALS.member);
});
