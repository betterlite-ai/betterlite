import { useKeyInfo } from "@/app/(dashboard)/hooks/keys/useKeyInfo";
import { resetKeySpend } from "@/app/(dashboard)/hooks/keys/useResetKeySpend";
import { setKeyBlockedState } from "@/app/(dashboard)/hooks/keys/useSetKeyBlockedState";
import DeletedKeysPage from "@/components/DeletedKeysPage/DeletedKeysPage";
import { VirtualKeysTable } from "@/components/VirtualKeysPage/VirtualKeysTable";
import {
  keyCreateCall,
  keyCreateServiceAccountCall,
  keyDeleteCall,
  keyListCall,
  keyUpdateCall,
  setGlobalLitellmHeaderName,
} from "@/components/networking";
import { QueryClientProvider } from "@tanstack/react-query";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { renderHook, renderWithProviders, screen, testQueryClient, waitFor, within } from "../test-utils";

const session = vi.hoisted(() => ({
  accessToken: "sk-session",
  userRole: "Admin",
  userId: "owner",
  premiumUser: false,
}));
vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({ default: () => session }));
vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn() }) }));
vi.mock("@/app/(dashboard)/hooks/teams/useTeams", () => ({ useAllTeams: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/useTeams", () => ({ default: () => ({ teams: [] }) }));
vi.mock("@/app/(dashboard)/hooks/organizations/useOrganizations", () => ({ useOrganizations: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/uiSettings/useApplyUserBudgetToTeamKeys", () => ({
  useApplyUserBudgetToTeamKeys: () => false,
}));
vi.mock("@/app/(dashboard)/hooks/uiSettings/useUISettings", () => ({ useUISettings: () => ({}) }));
vi.mock("@/app/(dashboard)/hooks/projects/useProjects", () => ({ useProjects: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPServers", () => ({ useMCPServers: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPToolsets", () => ({ useMCPToolsets: () => ({ data: [] }) }));

const hash = "a".repeat(64);
const fields = { key_alias: "ops", max_budget: 12.5, tpm_limit: 1000, rpm_limit: 20, duration: "7d" };
const info = {
  ...fields,
  user_id: "owner",
  key_name: "sk-...abcd",
  spend: 1,
  total_spend: 1,
  models: ["gpt-4o"],
  metadata: {},
  model_spend: {},
  allowed_routes: [],
  permissions: {},
  blocked: false,
  expires: null,
};
const row = { ...info, token: hash };
const owner = {
  user_id: "owner",
  user_email: "owner@example.org",
  user_alias: "Owner",
  max_budget: 42,
  budget_duration: "30d",
};
const created = {
  key: "sk-display-once",
  token: hash,
  token_id: hash,
  key_alias: "ops",
  key_name: row.key_name,
  expires: null,
};
const flags = "return_full_object=true&include_team_keys=true&include_created_by_keys=true&substring_matching=true";
const table = "page=1&size=50&sort_by=created_at&sort_order=desc&expand=user";
const calls: { path: string; method?: string; headers?: HeadersInit; body: unknown }[] = [];
const reply = (data: unknown) =>
  new Response(JSON.stringify(data), { headers: { "Content-Type": "application/json" } });
const headers = { "Content-Type": "application/json", "X-Session": "Bearer sk-session" };
const post = (path: string, body: unknown) => ({ path, method: "POST", headers, body });

beforeEach(() => {
  session.userRole = "Admin";
  testQueryClient.clear();
  calls.length = 0;
  setGlobalLitellmHeaderName("X-Session");
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit = {}) => {
      const { pathname, search, searchParams } = new URL(url, window.location.origin);
      calls.push({
        path: pathname + search,
        method: init.method,
        headers: init.headers,
        body: init.body ? JSON.parse(String(init.body)) : null,
      });
      if (pathname === "/key/list") {
        const keys =
          searchParams.get("status") === "deleted"
            ? [{ ...row, deleted_at: "2026-01-01T00:00:00Z", deleted_by: "admin" }]
            : [row];
        const page = Number(searchParams.get("page"));
        return reply({ keys, total_count: page === 2 ? 26 : 1, current_page: page, total_pages: page });
      }
      if (pathname === "/key/info") return reply({ key: hash, info });
      if (pathname === "/v2/user/info") return reply(owner);
      if (pathname === "/key/block") return reply({ blocked: false });
      if (pathname === "/key/unblock") return reply({});
      if (pathname.endsWith("/reset_spend"))
        return reply({ key_hash: hash, spend: 0, previous_spend: 1, max_budget: 12.5, budget_reset_at: null });
      return reply(created);
    }),
  );
});
afterEach(() => {
  vi.unstubAllGlobals();
  setGlobalLitellmHeaderName();
});

it("loads the default table and submits the regeneration modal for an authorized owner without a subscription", async () => {
  const user = userEvent.setup();
  session.userRole = "Internal User";
  renderWithProviders(<VirtualKeysTable />);
  await user.click(await screen.findByText("ops"));
  expect(calls[0]).toEqual({ method: "GET", path: `/key/list?${table}&${flags}`, headers, body: null });
  await user.click(await screen.findByRole("button", { name: /Regenerate Key/i }));
  await user.type(screen.getByPlaceholderText("e.g. 24h, 2d"), "24h");
  await user.click(screen.getByRole("button", { name: /^Regenerate$/ }));
  const modal = within(screen.getByRole("dialog", { name: "Regenerate Virtual Key" }));
  expect(await modal.findByText(created.key)).toBeInTheDocument();
  expect(calls).toContainEqual(post(`/key/${hash}/regenerate`, { ...fields, grace_period: "24h" }));
});

it("forwards the table's saved filters, sort and page with the full row flags", async () => {
  const filters = {
    filter_team: "core",
    filter_org: "org",
    filter_user: "ann",
    filter_key_id: hash,
    filter_status: "active",
  };
  const page = { key_search: "A+B", page: "2", page_size: "25", sort_by: "key_alias", sort_order: "asc" };
  renderWithProviders(<VirtualKeysTable />, { searchParams: { ...filters, ...page } });
  await screen.findByText("ops");
  expect(calls[0].path).toBe(
    `/key/list?team_id=core&organization_id=org&key_hash=${hash}&search=A%2BB&user_id=ann&page=2&size=25&sort_by=key_alias&sort_order=asc&expand=user&status=active&${flags}`,
  );
});

it("withholds regeneration from a viewer even for their own key", async () => {
  session.userRole = "Internal Viewer";
  renderWithProviders(<VirtualKeysTable />);
  await userEvent.click(await screen.findByText("ops"));
  expect(await screen.findByRole("button", { name: /Back to Keys/i })).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: /Regenerate Key/i })).not.toBeInTheDocument();
});

it("uses the default bearer header and only the archive flags on DeletedKeysPage", async () => {
  setGlobalLitellmHeaderName();
  renderWithProviders(<DeletedKeysPage />);
  expect(await screen.findByText("ops")).toBeInTheDocument();
  expect(calls).toEqual([
    {
      path: `/key/list?page=1&size=50&status=deleted&${flags}`,
      method: "GET",
      headers: { "Content-Type": "application/json", Authorization: "Bearer sk-session" },
      body: null,
    },
  ]);
  expect(screen.queryByText(/Enterprise/)).not.toBeInTheDocument();
});

it("keeps the legacy list spelling and omits empty options", async () => {
  const token = session.accessToken;
  await keyListCall(token, "org", "core", "a+b", null, null, 2, 10, "key_alias", "asc", "user", "expired");
  expect(calls[0]).toEqual({
    method: "GET",
    path: `/key/list?team_id=core&organization_id=org&key_alias=a%2Bb&page=2&size=10&sort_by=key_alias&sort_order=asc&expand=user&status=expired&${flags}`,
    headers,
    body: null,
  });
});

it("hydrates detail from info and the flat v2 owner budget", async () => {
  const { result } = renderHook(() => useKeyInfo(hash), {
    wrapper: ({ children }) => <QueryClientProvider client={testQueryClient}>{children}</QueryClientProvider>,
  });
  await waitFor(() => expect(result.current.data).toEqual({ ...row, api_key: hash, user: owner }));
  expect(calls).toEqual(
    [`/key/info?key=${hash}`, "/v2/user/info?user_id=owner"].map((path) => ({
      path,
      method: "GET",
      headers,
      body: null,
    })),
  );
});

it("posts parsed grants and metadata, adding a session owner only for normal keys", async () => {
  const metadata = { description: "ops key", guardrails: ["redact"], policies: ["audit"] };
  const form = {
    ...fields,
    team_id: "core",
    models: ["gpt-4o"],
    key_type: "llm_api",
    budget_duration: "30d",
    model_max_budget: { "gpt-4o": { budget_limit: 5, time_period: "30d", rpm_limit: 4 } },
    model_rpm_limit: { "gpt-4o": 10 },
    model_tpm_limit: { "gpt-4o": 500 },
    access_group_ids: ["readers"],
    object_permission: { vector_stores: ["vs-1"] },
  };
  await expect(
    keyCreateCall(session.accessToken, "owner", {
      ...form,
      metadata: JSON.stringify(metadata),
      aliases: '{"fast":"gpt-4o"}',
      config: "{}",
      enforced_params: '["user"]',
    }),
  ).resolves.toEqual(created);
  await expect(
    keyCreateServiceAccountCall(session.accessToken, {
      team_id: "core",
      key_alias: "bot",
      metadata: '{"service_account_id":"bot"}',
    }),
  ).resolves.toEqual(created);
  await keyCreateCall(session.accessToken, "owner", { description: "delegated", user_id: "peer" });
  expect(calls).toEqual([
    post("/key/generate", {
      ...form,
      user_id: "owner",
      metadata,
      aliases: { fast: "gpt-4o" },
      config: {},
      enforced_params: ["user"],
    }),
    post("/key/service-account/generate", {
      team_id: "core",
      key_alias: "bot",
      metadata: { service_account_id: "bot" },
    }),
    post("/key/generate", { user_id: "peer", metadata: { description: "delegated" } }),
  ]);
});

it.each([keyCreateCall.bind(null, "sk-session", "owner"), keyCreateServiceAccountCall.bind(null, "sk-session")])(
  "rejects malformed JSON before sending a create request (%#)",
  async (create) => {
    await expect(create({ metadata: "{" })).rejects.toThrow("Failed to parse metadata");
    expect(calls).toHaveLength(0);
  },
);

it("keeps zero, explicit null and the hash on mutations and prefers a returned blocked value", async () => {
  const token = session.accessToken;
  await keyUpdateCall(token, { key: hash, max_budget: 0, model_rpm_limit: '{"gpt-4o":10}' });
  await keyUpdateCall(token, { key: hash, max_budget: null });
  await expect(setKeyBlockedState(token, { keyToken: hash, blocked: true })).resolves.toEqual({ blocked: false });
  await expect(setKeyBlockedState(token, { keyToken: hash, blocked: false })).resolves.toEqual({ blocked: false });
  await expect(resetKeySpend(token, hash)).resolves.toEqual({
    key_hash: hash,
    spend: 0,
    previous_spend: 1,
    max_budget: 12.5,
    budget_reset_at: null,
  });
  await keyDeleteCall(token, hash);
  expect(calls).toEqual([
    post("/key/update", { key: hash, max_budget: 0, model_rpm_limit: { "gpt-4o": 10 } }),
    post("/key/update", { key: hash, max_budget: null }),
    post("/key/block", { key: hash }),
    post("/key/unblock", { key: hash }),
    post(`/key/${hash}/reset_spend`, { reset_to: 0 }),
    post("/key/delete", { keys: [hash] }),
  ]);
});
