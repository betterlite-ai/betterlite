import userEvent from "@testing-library/user-event";
import { renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { toast } from "@/lib/toast";
import type { Organization } from "@/components/networking";

vi.mock("next/navigation", () => ({
  useRouter: () => ({ push: vi.fn() }),
  usePathname: () => "/organizations",
  useSearchParams: () => new URLSearchParams(window.location.search),
}));

vi.mock("@/app/(dashboard)/hooks/teams/useTeams", () => ({
  useTeams: () => ({ data: [] }),
  useTeam: () => ({ data: undefined }),
}));

vi.mock("@/components/object_permissions_view", () => ({
  __esModule: true,
  default: () => null,
}));

const editModal = vi.hoisted(() => ({ initialData: null as unknown }));

vi.mock("@/components/team/EditMembership", () => ({
  __esModule: true,
  default: ({
    visible,
    initialData,
    onSubmit,
  }: {
    visible: boolean;
    initialData: unknown;
    onSubmit: (values: unknown) => void;
  }) => {
    editModal.initialData = initialData;
    if (!visible) return null;
    return (
      <button
        type="button"
        onClick={() => onSubmit({ user_id: "bob", user_email: "bob@example.com", role: "org_admin" })}
      >
        submit-member-edit
      </button>
    );
  },
}));

vi.mock("@/components/common_components/user_search_modal", () => ({
  __esModule: true,
  default: ({ isVisible, onSubmit }: { isVisible: boolean; onSubmit: (values: unknown) => void }) =>
    isVisible ? (
      <button type="button" onClick={() => onSubmit({ user_id: "carol", role: "internal_user" })}>
        submit-member-add
      </button>
    ) : null,
}));

import OrganizationInfoView from "@/components/organization/organization_view";

const ORGANIZATION: Organization = {
  organization_id: "org-1",
  organization_alias: "Acme",
  budget_id: "budget-1",
  metadata: {},
  models: ["gpt-4o"],
  spend: 0,
  model_spend: {},
  created_at: "2026-01-01T00:00:00Z",
  created_by: "admin",
  updated_at: "2026-01-01T00:00:00Z",
  updated_by: "admin",
  litellm_budget_table: { max_budget: null, budget_duration: null, tpm_limit: null, rpm_limit: null },
  teams: null,
  users: null,
  members: [{ user_id: "bob", user_email: "bob@example.com", user_role: "internal_user" }],
};

interface CapturedRequest {
  url: URL;
  method: string;
  body: string | null;
}

const requests: CapturedRequest[] = [];
const fetchMock = vi.fn();
let failMemberAdd = false;

const responseBody = (body: unknown): Response =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });

const infoRequests = () => requests.filter((request) => request.url.pathname === "/organization/info");

const memberRequests = (method: string, path: string) =>
  requests.filter((request) => request.method === method && request.url.pathname === path);

const bodyOf = (request: CapturedRequest | undefined): unknown => JSON.parse(request?.body ?? "null");

const renderMemberView = () =>
  renderWithProviders(
    <OrganizationInfoView
      organizationId="org-1"
      onClose={vi.fn()}
      accessToken="sk-test"
      is_org_admin={true}
      is_proxy_admin={false}
      userModels={[]}
    />,
    { searchParams: "?org_tab=members" },
  );

beforeEach(() => {
  requests.length = 0;
  failMemberAdd = false;
  editModal.initialData = null;
  testQueryClient.clear();
  vi.mocked(toast.fromError).mockClear();
  fetchMock.mockReset();
  fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(input instanceof Request ? input.url : String(input), "http://localhost:3000");
    const method = input instanceof Request ? input.method : init?.method ?? "GET";
    let body: string | null = null;
    if (typeof init?.body === "string") body = init.body;
    else if (input instanceof Request) body = await input.clone().text();
    requests.push({ url, method, body });
    if (url.pathname === "/organization/info") return responseBody(ORGANIZATION);
    if (url.pathname === "/organization/member_add") {
      if (failMemberAdd) return new Response(JSON.stringify({ error: { message: "boom" } }), { status: 500 });
      return responseBody({});
    }
    if (url.pathname === "/organization/member_update") return responseBody({});
    if (url.pathname === "/organization/member_delete") return responseBody({});
    return new Response("unexpected", { status: 404 });
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("organization member forms", () => {
  it("loads the organization through the detail route and shows its members", async () => {
    renderMemberView();

    expect(await screen.findByText("Acme")).toBeInTheDocument();
    await waitFor(() => expect(infoRequests()).toHaveLength(1));
    expect(infoRequests()[0].url.searchParams.get("organization_id")).toBe("org-1");
    expect(screen.getByTestId("edit-member")).toBeInTheDocument();
  });

  it("posts the nested member with only the identity fields the form provided", async () => {
    const user = userEvent.setup();
    renderMemberView();

    await user.click(await screen.findByRole("button", { name: "Add Member" }));
    await user.click(screen.getByRole("button", { name: "submit-member-add" }));

    await waitFor(() => expect(memberRequests("POST", "/organization/member_add")).toHaveLength(1));
    expect(bodyOf(memberRequests("POST", "/organization/member_add")[0])).toEqual({
      organization_id: "org-1",
      member: { user_id: "carol", role: "internal_user" },
    });
    await waitFor(() => expect(infoRequests().length).toBeGreaterThan(1));
  });

  it("flattens the edited member into the member_update body", async () => {
    const user = userEvent.setup();
    renderMemberView();

    await user.click(await screen.findByTestId("edit-member"));
    expect(editModal.initialData).toMatchObject({ user_id: "bob", role: "internal_user" });
    await user.click(screen.getByRole("button", { name: "submit-member-edit" }));

    await waitFor(() => expect(memberRequests("PATCH", "/organization/member_update")).toHaveLength(1));
    expect(bodyOf(memberRequests("PATCH", "/organization/member_update")[0])).toEqual({
      organization_id: "org-1",
      user_id: "bob",
      user_email: "bob@example.com",
      role: "org_admin",
    });
  });

  it("deletes a member with the flat organization_id and user_id body", async () => {
    const user = userEvent.setup();
    renderMemberView();

    await user.click(await screen.findByTestId("delete-member"));

    await waitFor(() => expect(memberRequests("DELETE", "/organization/member_delete")).toHaveLength(1));
    expect(bodyOf(memberRequests("DELETE", "/organization/member_delete")[0])).toEqual({
      organization_id: "org-1",
      user_id: "bob",
    });
  });

  it("keeps the loaded organization visible when a member add fails", async () => {
    failMemberAdd = true;
    const user = userEvent.setup();
    renderMemberView();

    await user.click(await screen.findByRole("button", { name: "Add Member" }));
    await user.click(screen.getByRole("button", { name: "submit-member-add" }));

    await waitFor(() => expect(vi.mocked(toast.fromError)).toHaveBeenCalledWith("Failed to add organization member"));
    expect(screen.getByText("Acme")).toBeInTheDocument();
    expect(screen.getByTestId("delete-member")).toBeInTheDocument();
  });
});
