import { type BrowserContext, type Page } from "@playwright/test";
import { dashboard } from "./environment";

// Signs in through the real login form; the caller asserts where the dashboard lands.
export const signIn = async (page: Page, username = dashboard.username, password = dashboard.password) => {
  await page.getByPlaceholder("Enter your username").fill(username);
  await page.getByPlaceholder("Enter your password").fill(password);
  await page.getByRole("button", { name: "Login", exact: true }).click();
};

// The virtual key the session JWT carries in its key claim, the value the dashboard sends as a Bearer token.
export const sessionKey = async (context: BrowserContext): Promise<string> => {
  const cookies = await context.cookies();
  const token = cookies.find((cookie) => cookie.name === "token");
  if (token === undefined) {
    throw new Error("sign-in set no token cookie");
  }
  const payload = token.value.split(".")[1];
  if (payload === undefined) {
    throw new Error("the token cookie is not a JWT");
  }
  const claims: unknown = JSON.parse(Buffer.from(payload, "base64url").toString("utf8"));
  if (typeof claims !== "object" || claims === null || !("key" in claims) || typeof claims.key !== "string") {
    throw new Error("the session JWT has no key claim");
  }
  return claims.key;
};
