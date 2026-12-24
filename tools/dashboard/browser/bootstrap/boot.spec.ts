import { expect, test, type Page, type Request } from "@playwright/test";
import { dashboard, proxyPath, uiPath } from "../shared/environment";
import { sessionKey, signIn } from "../shared/session";
import { expectClean, watchPage } from "../shared/watch";

// SERVER_ROOT_PATH rewrites the discovery path in the exported scripts, so the first request names the root.
const DISCOVERY =
  dashboard.rootPath === "" ? "/litellm/.well-known/litellm-ui-config" : proxyPath("/.well-known/litellm-ui-config");

const pathOf = (request: Request): string => new URL(request.url()).pathname;

const trimmed = (pathname: string): string => pathname.replace(/\/$/, "");

// Next.js fetches page payloads from the export too, so only proxy routes count as management requests.
const isManagement = (request: Request): boolean => {
  const url = new URL(request.url());
  const page = url.pathname.startsWith(uiPath("")) || url.pathname.includes("/_next/");
  return ["fetch", "xhr"].includes(request.resourceType()) && url.origin === dashboard.origin && !page;
};

const leaveLogin = async (page: Page) => {
  await page.waitForURL((url) => url.pathname.startsWith(uiPath("")) && !url.pathname.includes("/login"));
};

test.describe.configure({ mode: "serial" });

test("renders the branded login form only after discovery and signs in after it", async ({ page }) => {
  const watch = watchPage(page);
  const requests: string[] = [];
  page.on("request", (request) => {
    if (isManagement(request)) requests.push(pathOf(request));
  });
  await page.goto(uiPath("login/"));
  await expect(page).toHaveTitle(/betterlite/);
  await expect(page.getByRole("heading", { level: 2, name: "betterlite" })).toBeVisible();
  await expect(page.getByPlaceholder("Enter your username")).toBeVisible();
  expect(requests[0]).toBe(DISCOVERY);
  await expect(page.locator('link[rel~="icon"]').first()).toHaveAttribute(
    "href",
    `${dashboard.origin}${proxyPath("/get_favicon")}`,
  );
  await signIn(page);
  await leaveLogin(page);
  expect(requests.indexOf(DISCOVERY)).toBeLessThan(requests.indexOf(proxyPath("/v2/login")));
  expectClean(watch);
});

test("refuses wrong credentials and stores no session", async ({ page, context }) => {
  const watch = watchPage(page);
  await page.goto(uiPath("login/"));
  const refused = page.waitForResponse((response) => new URL(response.url()).pathname === proxyPath("/v2/login"));
  await signIn(page, dashboard.username, `${dashboard.password}-wrong`);
  expect((await refused).status()).toBe(401);
  await expect(page.getByPlaceholder("Enter your password")).toBeVisible();
  expect((await context.cookies()).map((cookie) => cookie.name)).not.toContain("token");
  expectClean(watch);
});

test("returns to the API reference, keeps the cookie session over a refresh and moves client-side", async ({
  page,
}) => {
  const watch = watchPage(page);
  await page.goto(uiPath("api-reference/"));
  await page.waitForURL((url) => url.pathname.startsWith(uiPath("login")));
  await signIn(page);
  await page.waitForURL((url) => trimmed(url.pathname) === uiPath("api-reference"));
  const sidebar = page.getByRole("complementary");
  await expect(sidebar.getByRole("link", { name: "API Reference", exact: true })).toBeVisible();

  // Next.js may prefetch the next page's flight payload as soon as its link is visible, so record from the reload on.
  const flights: number[] = [];
  page.on("response", (response) => {
    const url = new URL(response.url());
    const flight = url.searchParams.has("_rsc") || url.pathname.endsWith(".txt");
    if (flight && url.pathname.startsWith(uiPath("api-keys"))) flights.push(response.status());
  });
  await page.reload();
  await expect(sidebar.getByRole("link", { name: "API Reference", exact: true })).toBeVisible();
  expect(trimmed(new URL(page.url()).pathname)).toBe(uiPath("api-reference"));

  const documents: string[] = [];
  page.on("request", (request) => {
    if (request.resourceType() === "document") documents.push(request.url());
  });
  await sidebar.getByRole("link", { name: "Virtual Keys", exact: true }).click();
  await page.waitForURL((url) => trimmed(url.pathname) === uiPath("api-keys"));
  expect(flights.length).toBeGreaterThan(0);
  expect(flights.filter((status) => status !== 200)).toEqual([]);
  expect(documents).toEqual([]);
  expectClean(watch);
});

test("sends the session JWT's key claim under the configured header", async ({ page, context }) => {
  const watch = watchPage(page);
  const headers: Record<string, string>[] = [];
  page.on("request", (request) => {
    if (isManagement(request) && pathOf(request) !== DISCOVERY) headers.push(request.headers());
  });
  await page.goto(uiPath("login/"));
  await signIn(page);
  await leaveLogin(page);
  await expect(page.getByRole("complementary")).toBeVisible();
  const key = await sessionKey(context);
  const name = dashboard.authHeader.toLowerCase();
  expect(headers.filter((sent) => sent[name] === `Bearer ${key}`).length).toBeGreaterThan(0);
  if (name !== "authorization") {
    expect(headers.filter((sent) => "authorization" in sent)).toEqual([]);
  }
  expectClean(watch);
});

test("logout revokes the session key before it clears the cookies", async ({ page, context }) => {
  const watch = watchPage(page);
  await page.goto(uiPath("login/"));
  await signIn(page);
  await leaveLogin(page);
  const key = await sessionKey(context);
  const asSession = { headers: { [dashboard.authHeader]: `Bearer ${key}` } };
  expect((await page.request.get(proxyPath("/key/info"), asSession)).status()).toBe(200);

  await page.locator('button[aria-label^="Account menu"]').first().click();
  const revoked = page.waitForResponse((response) => new URL(response.url()).pathname === proxyPath("/session/logout"));
  await page.getByTestId("sidebar-account-menu-panel").getByText("Logout", { exact: true }).click();
  expect((await revoked).status()).toBe(200);
  await page.waitForURL((url) => url.pathname.startsWith(uiPath("login")));
  expect((await context.cookies()).map((cookie) => cookie.name)).not.toContain("token");
  expect((await page.request.get(proxyPath("/key/info"), asSession)).status()).toBe(401);
  expectClean(watch);
});

test("shows the text wordmark without a logo and redirects configured theme images", async ({ page }) => {
  const watch = watchPage(page);
  const image = await page.request.get(proxyPath("/get_image"), { maxRedirects: 0 });
  const favicon = await page.request.get(proxyPath("/get_favicon"), { maxRedirects: 0 });
  if (dashboard.logoUrl !== null && dashboard.faviconUrl !== null) {
    expect([image.status(), image.headers().location]).toEqual([307, dashboard.logoUrl]);
    expect([favicon.status(), favicon.headers().location]).toEqual([307, dashboard.faviconUrl]);
    return;
  }
  expect(image.status()).toBe(404);
  await page.goto(uiPath("login/"));
  await signIn(page);
  await leaveLogin(page);
  const home = page.getByRole("link", { name: "betterlite home" });
  await expect(home.getByText("betterlite", { exact: true })).toBeVisible();
  await expect(home.locator("img")).toBeHidden();
  expectClean(watch);
});
