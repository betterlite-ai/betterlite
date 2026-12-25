import { expect, type Page } from "@playwright/test";
import { dashboard, uiPath } from "../shared/environment";
import { nextCall, succeeded, type Call } from "../admin-pages/flows";

// Opens the policies page from the sidebar, waits for its policy list, then picks the tab.
export const openPolicies = async (page: Page, tab: string): Promise<void> => {
  const listed = nextCall(page, "GET", "/policies/list");
  await page.getByRole("complementary").getByRole("link", { name: "Policies", exact: true }).click();
  await page.waitForURL((url) => url.pathname.replace(/\/$/, "") === uiPath("policies"));
  await succeeded(listed);
  await page.getByRole("tab", { name: tab, exact: true }).click();
};

// A server error anywhere, or a refusal from a route the page under test calls, fails the walk.
export const expectServed = (calls: readonly Call[], routes: readonly RegExp[]): void => {
  const failed = calls.filter((call) => {
    const route = call.path.slice(dashboard.rootPath.length);
    return call.status >= 500 || (call.status >= 400 && routes.some((pattern) => pattern.test(route)));
  });
  const listed = failed.map((call) => `${String(call.status)} ${call.method} ${call.path}`);
  expect(listed, "refused page requests or server errors").toEqual([]);
};
