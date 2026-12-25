import userEvent from "@testing-library/user-event";
import type { ComponentProps } from "react";
import { act, renderWithProviders, screen, waitFor, testQueryClient } from "../test-utils";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type OrganizationsTableComponent from "@/app/(dashboard)/organizations/_components/OrganizationsTable";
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

vi.mock("@/app/(dashboard)/hooks/models/useModels", () => ({
  useUserModels: () => ({ data: [] }),
}));

vi.mock("@/components/organization/org-create/OrgCreateDialog", () => ({
  OrgCreateDialog: () => null,
}));

vi.mock("@/components/organization/organization_view", () => ({
  __esModule: true,
  default: () => null,
}));

type OrganizationsTableProps = ComponentProps<typeof OrganizationsTableComponent>;

let capturedTableProps: OrganizationsTableProps | null = null;

vi.mock("@/app/(dashboard)/organizations/_components/OrganizationsTable", () => ({
  __esModule: true,
  default: (props: OrganizationsTableProps) => {
    capturedTableProps = props;
    return <div data-testid="organizations-table">isLoading:{String(props.isLoading)}</div>;
  },
}));

import OrganizationsPanel from "@/app/(dashboard)/organizations/_components/OrganizationsPanel";

const ORGANIZATION: Organization = {
  organization_id: "org-1",
  organization_alias: "Acme",
  budget_id: "budget-1",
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
  members: null,
};

interface CapturedRequest {
  url: URL;
  method: string;
  body: string | null;
}

const requests: CapturedRequest[] = [];
const fetchMock = vi.fn();

const responseBody = (body: unknown): Response =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });

const listRequests = () => requests.filter((request) => request.url.pathname === "/organization/list");

const deleteRequests = () => requests.filter((request) => request.url.pathname === "/organization/delete");

const renderPanel = (searchParams = "") =>
  renderWithProviders(
    <OrganizationsPanel userRole={auth.current.userRole ?? ""} accessToken="test-access-token" premiumUser={false} />,
    { searchParams },
  );

beforeEach(() => {
  auth.current = {
    accessToken: "test-access-token",
    userId: "test-user-id",
    userRole: "Admin",
    premiumUser: false,
  };
  capturedTableProps = null;
  requests.length = 0;
  testQueryClient.clear();
  fetchMock.mockReset();
  fetchMock.mockImplementation(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(input instanceof Request ? input.url : String(input), "http://localhost:3000");
    const method = input instanceof Request ? input.method : init?.method ?? "GET";
    let body: string | null = null;
    if (typeof init?.body === "string") body = init.body;
    else if (input instanceof Request) body = await input.clone().text();
    requests.push({ url, method, body });
    if (url.pathname === "/organization/list") return responseBody([ORGANIZATION]);
    if (url.pathname === "/organization/delete") return responseBody({ organization_id: "org-1" });
    return new Response("unexpected", { status: 404 });
  });
  vi.stubGlobal("fetch", fetchMock);
});

describe("OrganizationsPanel without a subscription claim", () => {
  it("renders the list and the create action for an Admin", async () => {
    renderPanel();

    expect(screen.queryByText(/LiteLLM Enterprise feature/i)).not.toBeInTheDocument();
    expect(screen.getByText("+ Create New Organization")).toBeInTheDocument();

    await waitFor(() => expect(capturedTableProps?.isLoading).toBe(false));
    expect(capturedTableProps?.organizations).toEqual([ORGANIZATION]);
    expect(listRequests()).toHaveLength(1);
    expect(listRequests()[0].url.search).toBe("");
  });

  it("renders the create action for an Org Admin", () => {
    auth.current = { ...auth.current, userRole: "Org Admin" };

    renderPanel();

    expect(screen.getByText("+ Create New Organization")).toBeInTheDocument();
  });

  it("hides the create action from an Internal User while still loading the list", async () => {
    auth.current = { ...auth.current, userRole: "Internal User" };

    renderPanel();

    expect(screen.queryByText("+ Create New Organization")).not.toBeInTheDocument();
    await waitFor(() => expect(listRequests()).toHaveLength(1));
  });

  it("sends the org_id and org_alias filter names from the URL to the list request", async () => {
    renderPanel("?org_search=Acme&filter_org_id=org-7");

    await waitFor(() => expect(listRequests()).toHaveLength(1));
    const [request] = listRequests();
    expect(request.url.searchParams.get("org_id")).toBe("org-7");
    expect(request.url.searchParams.get("org_alias")).toBe("Acme");
    expect(request.url.searchParams.has("organization_id")).toBe(false);
  });

  it("deletes the selected organization with the organization_ids body and refreshes the list", async () => {
    const user = userEvent.setup();
    renderPanel();
    await waitFor(() => expect(capturedTableProps?.isLoading).toBe(false));

    act(() => capturedTableProps?.onDeleteClick("org-1"));
    await user.click(screen.getByRole("button", { name: "Delete" }));

    await waitFor(() => expect(deleteRequests()).toHaveLength(1));
    expect(deleteRequests()[0].method).toBe("DELETE");
    expect(JSON.parse(deleteRequests()[0].body ?? "null")).toEqual({ organization_ids: ["org-1"] });
    await waitFor(() => expect(listRequests()).toHaveLength(2));
  });
});
