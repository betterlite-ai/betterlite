import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderHook, waitFor } from "@testing-library/react";
import { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useOrganization, useOrganizations } from "@/app/(dashboard)/hooks/organizations/useOrganizations";
import type { Organization } from "@/components/networking";

const auth = vi.hoisted(() => ({
  current: {
    accessToken: "test-access-token" as string | null,
    userId: "test-user-id" as string | null,
    userRole: "Admin" as string | null,
    premiumUser: false,
  },
}));

vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({
  default: () => auth.current,
}));

const ORGANIZATION: Organization = {
  organization_id: "org-7",
  organization_alias: "Acme",
  budget_id: "budget-7",
  metadata: {},
  models: ["gpt-4o"],
  spend: 12.5,
  model_spend: { "gpt-4o": 12.5 },
  created_at: "2026-01-01T00:00:00Z",
  created_by: "admin",
  updated_at: "2026-01-01T00:00:00Z",
  updated_by: "admin",
  litellm_budget_table: { max_budget: 100, budget_duration: "30d", tpm_limit: 1000, rpm_limit: 50 },
  teams: null,
  users: null,
  members: [{ user_id: "bob", user_email: "bob@example.com", user_role: "internal_user" }],
};

const fetchMock = vi.fn();

const responseBody = (body: unknown): Response =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });

const requestUrl = (input: RequestInfo | URL): URL =>
  new URL(input instanceof Request ? input.url : String(input), "http://localhost:3000");

const requestedUrls = (): URL[] => fetchMock.mock.calls.map(([input]) => requestUrl(input));

const renderWithClient = <T,>(hook: () => T) => {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={client}>{children}</QueryClientProvider>
  );
  return renderHook(hook, { wrapper });
};

beforeEach(() => {
  auth.current = {
    accessToken: "test-access-token",
    userId: "test-user-id",
    userRole: "Admin",
    premiumUser: false,
  };
  fetchMock.mockReset();
  fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
    const url = requestUrl(input);
    if (url.pathname === "/organization/list") return responseBody([ORGANIZATION]);
    if (url.pathname === "/organization/info") return responseBody(ORGANIZATION);
    return new Response("unexpected", { status: 404 });
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("organization queries without a subscription claim", () => {
  it("loads the organization list for an authenticated session whose premium claim is false", async () => {
    expect(auth.current.premiumUser).toBe(false);

    const { result } = renderWithClient(() => useOrganizations());

    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(result.current.data).toEqual([ORGANIZATION]);
    expect(requestedUrls().map((url) => url.pathname)).toEqual(["/organization/list"]);
    expect(requestedUrls()[0].search).toBe("");
  });

  it("sends the org_id and org_alias filter names, never organization_id", async () => {
    const { result } = renderWithClient(() => useOrganizations({ org_id: "org-7", org_alias: "Acme" }));

    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    const [url] = requestedUrls();
    expect(url.searchParams.get("org_id")).toBe("org-7");
    expect(url.searchParams.get("org_alias")).toBe("Acme");
    expect(url.searchParams.has("organization_id")).toBe(false);
  });

  it("omits an empty-string filter so the request carries no query at all", async () => {
    const { result } = renderWithClient(() => useOrganizations({ org_id: "", org_alias: "" }));

    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(requestedUrls()[0].search).toBe("");
  });

  it("loads one organization by organization_id for the same session", async () => {
    const { result } = renderWithClient(() => useOrganization("org-7"));

    await waitFor(() => expect(result.current.isSuccess).toBe(true));
    expect(result.current.data).toEqual(ORGANIZATION);
    const [url] = requestedUrls();
    expect(url.pathname).toBe("/organization/info");
    expect(url.searchParams.get("organization_id")).toBe("org-7");
  });

  it("keeps the list query disabled when the access token is missing", () => {
    auth.current = { ...auth.current, accessToken: null };

    const { result } = renderWithClient(() => useOrganizations());

    expect(result.current.isFetched).toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("keeps the list query disabled when the user id is missing", () => {
    auth.current = { ...auth.current, userId: null };

    const { result } = renderWithClient(() => useOrganizations());

    expect(result.current.isFetched).toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("keeps the list query disabled when the role is missing", () => {
    auth.current = { ...auth.current, userRole: null };

    const { result } = renderWithClient(() => useOrganizations());

    expect(result.current.isFetched).toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("keeps the detail query disabled without an access token", () => {
    auth.current = { ...auth.current, accessToken: null };

    const { result } = renderWithClient(() => useOrganization("org-7"));

    expect(result.current.isFetched).toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("keeps the detail query disabled without an organization id", () => {
    const { result } = renderWithClient(() => useOrganization(undefined));

    expect(result.current.isFetched).toBe(false);
    expect(fetchMock).not.toHaveBeenCalled();
  });
});
