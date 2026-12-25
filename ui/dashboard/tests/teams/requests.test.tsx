import { useAllTeams, useInfiniteTeams, useTeams } from "@/app/(dashboard)/hooks/teams/useTeams";
import DeletedTeamsPage from "@/components/DeletedTeamsPage/DeletedTeamsPage";
import { TeamsTable } from "@/components/TeamsPage/TeamsTable";
import { exportTeamsToCsv } from "@/components/TeamsPage/teamsCsvExport";
import { setGlobalLitellmHeaderName } from "@/components/networking";
import AvailableTeamsPanel from "@/components/team/AvailableTeamsPanel";
import MyUserTab from "@/components/team/MyUserTab";
import { QueryClientProvider } from "@tanstack/react-query";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { renderHook, renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";

const session = vi.hoisted(() => ({ accessToken: "sk-session", userRole: "Admin", userId: "ann", premiumUser: false }));
vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({ default: () => session }));
vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn() }) }));
vi.mock("@/app/(dashboard)/hooks/organizations/useOrganizations", () => ({ useOrganizations: () => ({ data: [] }) }));

const token = session.accessToken;
const team = {
  team_id: "core",
  team_alias: "Core",
  description: "Core services",
  models: ["gpt-4o"],
  spend: 0,
  keys: [],
  members_with_roles: [],
  members_count: 0,
  keys_count: 0,
  blocked: false,
};
const member = { user_id: "ann", role: "user" };
const headers = { "Content-Type": "application/json", "X-Session": "Bearer sk-session" };
const get = (path: string) => ({ method: "GET", path, headers, body: null });
const post = (path: string, body: unknown) => ({ method: "POST", path, headers, body });
const calls: { path: string; method?: string; headers?: HeadersInit; body: unknown }[] = [];
const reply = (data: unknown, status = 200) =>
  new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
const page = (index: number) => ({
  teams: [{ ...team, team_id: "core-" + index, metadata: { team_member_budget_id: "shared" } }],
  total: 101,
  page: index,
  page_size: 100,
  total_pages: 2,
});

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
      if (pathname === "/v2/team/list") {
        if (searchParams.has("status"))
          return reply({ teams: [{ ...team, deleted_at: "2026-01-01T12:00:00", deleted_by: "owner" }], total: 1 });
        if (searchParams.get("search") === "empty") return reply({ teams: [team], total: 1, page: 1, page_size: 100 });
        return reply(page(Number(searchParams.get("page"))));
      }
      if (pathname === "/budget/info")
        return reply([
          { budget_id: "shared", max_budget: 12.5, budget_duration: "30d", tpm_limit: 450, rpm_limit: 17 },
        ]);
      if (pathname === "/team/list" || pathname === "/team/available") return reply([team]);
      if (pathname === "/team/core/members/me")
        return reply({
          ...member,
          team_id: "core",
          user_email: "ann@example.org",
          litellm_budget_table: { allowed_models: ["gpt-4o"] },
        });
      if (pathname.endsWith("/members/me")) return reply({}, 404);
      return reply(team);
    }),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  setGlobalLitellmHeaderName();
});

const wrapper = ({ children }: React.PropsWithChildren) => (
  <QueryClientProvider client={testQueryClient}>{children}</QueryClientProvider>
);

it.each(["Admin", "Admin Viewer", "Internal User", "Org Admin"])(
  "keeps the legacy array and selector scopes for %s",
  async (role) => {
    session.userRole = role;
    const legacy = renderHook(() => useTeams(), { wrapper });
    await waitFor(() => expect(legacy.result.current.data).toEqual([team]));
    const all = renderHook(() => useAllTeams(), { wrapper });
    await waitFor(() => expect(all.result.current.data).toEqual([...page(1).teams, ...page(2).teams]));
    const admin = role === "Admin" || role === "Admin Viewer";
    const scope = admin || role === "Org Admin" ? "" : "user_id=ann&";
    expect(calls).toEqual([
      get(admin ? "/team/list" : "/team/list?user_id=ann"),
      get(`/v2/team/list?${scope}page=1&page_size=100`),
      get(`/v2/team/list?${scope}page=2&page_size=100`),
    ]);
  },
);

it("pages through scoped aliases within the selected organization", async () => {
  session.userRole = "Internal User";
  const { result } = renderHook(() => useInfiniteTeams(undefined, "A+B", "org"), { wrapper });
  await waitFor(() => expect(result.current.hasNextPage).toBe(true));
  const next = await result.current.fetchNextPage();
  expect(next.hasNextPage).toBe(false);
  expect(calls).toEqual(
    [1, 2].map((n) => get(`/v2/team/list?organization_id=org&team_alias=A%2BB&user_id=ann&page=${n}&page_size=50`)),
  );
});

it("renders the archive with just the deleted status and its own page size", async () => {
  renderWithProviders(<DeletedTeamsPage />);
  expect(await screen.findByRole("row", { name: /Core.*Jan 1, 2026.*owner/ })).toBeInTheDocument();
  expect(calls).toEqual([get("/v2/team/list?page=1&page_size=25&status=deleted")]);
  expect(screen.queryByText(/Enterprise/)).not.toBeInTheDocument();
});

it("exports every filtered page with one lookup for duplicate budget ids", async () => {
  const user = userEvent.setup();
  const create = vi.fn((blob: Blob) => "blob:teams");
  vi.stubGlobal(
    "URL",
    class extends URL {
      static createObjectURL = create;
      static revokeObjectURL = vi.fn();
    },
  );
  renderWithProviders(
    <TeamsTable
      userRole="Internal User"
      userID="ann"
      onSelectTeam={vi.fn()}
      onEditTeam={vi.fn()}
      onDeleteTeam={vi.fn()}
    />,
  );
  await screen.findByText("Core");
  const list = (search: string, index: number, size: number) =>
    get(
      `/v2/team/list?${search}search_team_id_match=prefix&user_id=ann&page=${index}&page_size=${size}&sort_by=created_at&sort_order=desc`,
    );
  await user.type(screen.getByPlaceholderText(/Search teams by name/), " core ");
  await waitFor(() => expect(calls).toContainEqual(list("search=core&", 1, 50)));
  await user.click(screen.getByTestId("teams-export-csv"));
  await waitFor(() => expect(create).toHaveBeenCalledOnce());
  expect(calls[0]).toEqual(list("", 1, 50));
  expect(calls.slice(-3)).toEqual([
    list("search=core&", 1, 100),
    list("search=core&", 2, 100),
    post("/budget/info", { budgets: ["shared"] }),
  ]);
  const reader = new FileReader();
  const csv = new Promise<string>((resolve) => {
    reader.onload = () => resolve(String(reader.result));
  });
  reader.readAsText(create.mock.calls[0][0]);
  const rows = (await csv).split("\r\n");
  expect(rows).toHaveLength(3);
  expect(rows[1]).toContain("Core,core-1,");
  expect(rows[2]).toContain("Core,core-2,");
  expect(rows[2]).toContain(",12.5,30d,450,17,0,0,false,");
  expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:teams");
});

it("skips the budget request when there are no member budget ids", async () => {
  vi.stubGlobal(
    "URL",
    class extends URL {
      static createObjectURL = vi.fn(() => "blob:teams");
      static revokeObjectURL = vi.fn();
    },
  );
  await expect(exportTeamsToCsv(token, { search: "empty" })).resolves.toBe(1);
  expect(calls).toEqual([get("/v2/team/list?search=empty&page=1&page_size=100")]);
});

it("renders a nonmember 404 as an empty view and displays the member's scoped models", async () => {
  const view = renderWithProviders(<MyUserTab teamId="other + team" />);
  expect(await screen.findByText(/No membership info available/)).toBeInTheDocument();
  view.rerender(<MyUserTab teamId="core" />);
  expect(await screen.findByText("ann@example.org")).toBeInTheDocument();
  expect(screen.getByText("gpt-4o")).toBeInTheDocument();
  expect(calls).toEqual([get("/team/other%20%2B%20team/members/me"), get("/team/core/members/me")]);
});

it("joins an available team with the current user and removes it from the list", async () => {
  const user = userEvent.setup();
  renderWithProviders(<AvailableTeamsPanel accessToken={token} userID="ann" />);
  expect(await screen.findByText("Core services")).toBeInTheDocument();
  await user.click(screen.getByTestId("available-team-actions-core"));
  await user.click(await screen.findByTestId("available-team-action-join"));
  await screen.findByText(/No available teams to join/i);
  expect(calls).toEqual([get("/team/available"), post("/team/member_add", { team_id: "core", member })]);
});
