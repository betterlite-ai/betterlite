import { setGlobalLitellmHeaderName, switchToWorkerUrl } from "@/components/networking";
import { registerAuthTokenGetter } from "@/lib/http/runtime";
import { afterEach, beforeEach, vi } from "vitest";
import { testQueryClient } from "../test-utils";

export const token = "sk-operator";
export const roles = {
  internal_user: { ui_label: "Developer", description: "Can create keys" },
  internal_user_viewer: { ui_label: "Observer", description: "Read only" },
};
export const team = { team_id: "core", team_alias: "Core" };
export const member = { user_id: "ann", user_email: "ann@example.org", user_role: "internal_user" };
export const row = {
  ...member,
  user_alias: "Annie",
  spend: 1.5,
  max_budget: 10.5,
  models: ["gpt-4o"],
  budget_duration: "7d",
  metadata: { office: "London" },
  key_count: 2,
  sso_user_id: "sso-ann",
  created_at: "2025-01-03T00:00:00Z",
  updated_at: "2025-01-04T00:00:00Z",
};

beforeEach(() => {
  testQueryClient.clear();
  registerAuthTokenGetter(() => token);
});
afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  switchToWorkerUrl(null);
  setGlobalLitellmHeaderName();
  registerAuthTokenGetter(() => null);
});

export const headers = { authorization: "Bearer sk-operator", "content-type": "application/json" };
export const get = (path: string) => ({ method: "GET", path, headers, body: null });
export const post = (path: string, body: unknown) => ({ method: "POST", path, headers, body });

interface Exchange {
  method: string;
  path: string;
  headers: Record<string, string>;
  body: unknown;
}

export function recordRequests(reply: (request: Exchange) => Response) {
  const calls: Exchange[] = [];
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    const request =
      input instanceof Request ? input : new Request(new URL(String(input), window.location.origin), init);
    const { pathname, search } = new URL(request.url);
    const exchange = {
      method: request.method,
      path: pathname + search,
      headers: Object.fromEntries(request.headers),
      body: request.body ? await request.json() : null,
    };
    calls.push(exchange);
    return reply(exchange);
  });
  return calls;
}
