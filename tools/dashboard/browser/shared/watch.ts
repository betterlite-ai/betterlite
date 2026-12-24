import { expect, type Page } from "@playwright/test";
import { dashboard } from "./environment";

const RESOURCE_TYPES = new Set(["script", "stylesheet", "font"]);
const MANAGEMENT_TYPES = new Set(["fetch", "xhr", "eventsource", "websocket"]);
// Next.js cancels prefetches and pending chunk loads when a navigation replaces the page.
const CANCELLED = "net::ERR_ABORTED";

export interface PageWatch {
  readonly problems: string[];
}

const isFlight = (url: URL): boolean => url.searchParams.has("_rsc") || url.pathname.endsWith(".txt");

const isFirstPartyResource = (url: URL, type: string): boolean =>
  url.origin === dashboard.origin && (RESOURCE_TYPES.has(type) || isFlight(url));

// Records missing first-party JS, CSS, font and flight resources, uncaught page errors, hydration failures and
// management requests that leave the dashboard's origin, so a spec can assert none happened.
export const watchPage = (page: Page): PageWatch => {
  const problems: string[] = [];
  page.on("response", (response) => {
    const url = new URL(response.url());
    const type = response.request().resourceType();
    if (isFirstPartyResource(url, type) && response.status() >= 400) {
      problems.push(`${String(response.status())} ${type} ${url.pathname}`);
    }
  });
  page.on("requestfailed", (request) => {
    const url = new URL(request.url());
    const reason = request.failure()?.errorText ?? "unknown";
    if (isFirstPartyResource(url, request.resourceType()) && reason !== CANCELLED) {
      problems.push(`failed ${request.resourceType()} ${url.pathname}: ${reason}`);
    }
  });
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (MANAGEMENT_TYPES.has(request.resourceType()) && url.origin !== dashboard.origin) {
      problems.push(`cross-origin ${request.method()} ${url.href}`);
    }
  });
  page.on("pageerror", (error) => {
    problems.push(`page error: ${error.message}`);
  });
  page.on("console", (message) => {
    if (message.type() === "error" && /hydrat/i.test(message.text())) {
      problems.push(`hydration: ${message.text()}`);
    }
  });
  return { problems };
};

export const expectClean = (watch: PageWatch): void => {
  expect(watch.problems, "missing resources, page errors, hydration failures or cross-origin requests").toEqual([]);
};
