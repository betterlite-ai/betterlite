import { QueryClientProvider } from "@tanstack/react-query";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AccessGroupsPage } from "@/app/(dashboard)/access-groups/_components/AccessGroupsPage";
import { AccessGroupDetail } from "@/app/(dashboard)/access-groups/_components/AccessGroupsDetailsPage";
import { AccessGroupEditModal } from "@/app/(dashboard)/access-groups/_components/AccessGroupsModal/AccessGroupEditModal";
import { accessGroupKeys, type AccessGroupResponse } from "@/app/(dashboard)/hooks/accessGroups/useAccessGroups";
import { useDeleteAccessGroup } from "@/app/(dashboard)/hooks/accessGroups/useDeleteAccessGroup";
import { registerAuthTokenGetter } from "@/lib/http/runtime";
import { renderHook, renderWithProviders, screen, testQueryClient, waitFor, within } from "../test-utils";

const auth = vi.hoisted(() => ({ userRole: "Admin", accessToken: "sk-admin" }));
vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({ default: () => auth }));
vi.mock("@/app/(dashboard)/hooks/agents/useAgents", () => ({ useAgents: () => ({ data: { agents: [] } }) }));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPServers", () => ({ useMCPServers: () => ({ data: [] }) }));
vi.mock("@/components/ModelSelect/ModelSelect", () => ({
  ModelSelect: ({ onChange }: { onChange: (ids: string[]) => void }) => (
    <button type="button" onClick={() => onChange([])}>
      Clear models
    </button>
  ),
}));

const group: AccessGroupResponse = {
  access_group_id: "dev/#1",
  access_group_name: "Readers",
  description: "Reports",
  access_model_names: ["gpt-4o"],
  access_mcp_server_ids: ["srv-1"],
  access_agent_ids: ["agent-1"],
  assigned_team_ids: [],
  assigned_key_ids: [],
  access_mcp_servers: [{ id: "srv-1", name: null }],
  access_agents: [{ id: "agent-1", name: null }],
  assigned_keys: [],
  assigned_teams: [],
  created_at: "2025-01-01T00:00:00Z",
  updated_at: "2025-01-02T00:00:00Z",
  created_by: "creator",
  updated_by: "editor",
};
const list = "/v1/access_group";
const detail = "/v1/access_group/dev%2F%231";
const requests: Request[] = [];

function serve(...responses: Response[]) {
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    requests.push(new Request(input, init));
    const response = responses.shift();
    if (!response) throw new Error("Unexpected request");
    return response;
  });
}

function expectRequest(index: number, method: string, path: string) {
  const request = requests[index];
  expect(request.url).toBe(window.location.origin + path);
  expect(request.method).toBe(method);
  expect(request.headers.get("Authorization")).toBe("Bearer " + auth.accessToken);
  expect(request.headers.get("Content-Type")).toBe("application/json");
  return request;
}

beforeEach(() => {
  testQueryClient.clear();
  requests.length = 0;
  Object.assign(auth, { userRole: "Admin", accessToken: "sk-admin" });
  registerAuthTokenGetter(() => auth.accessToken);
});

afterEach(() => {
  vi.unstubAllGlobals();
  registerAuthTokenGetter(() => null);
});

it("posts the trimmed form through the typed client and refreshes the list on 201", async () => {
  const user = userEvent.setup();
  const created = {
    ...group,
    access_model_names: [],
    access_mcp_server_ids: [],
    access_agent_ids: [],
    access_mcp_servers: [],
    access_agents: [],
  };
  serve(Response.json([]), Response.json(created, { status: 201 }), Response.json([created]));
  renderWithProviders(<AccessGroupsPage />);

  await user.click(screen.getByRole("button", { name: "Create Access Group" }));
  await user.type(await screen.findByLabelText("Group Name"), "  Readers  ");
  await user.type(screen.getByLabelText("Description"), " Reports ");
  await user.click(screen.getByRole("button", { name: "Create Group" }));

  expect(await screen.findByText(group.access_group_id)).toBeInTheDocument();
  expect(expectRequest(0, "GET", list).body).toBeNull();
  expect(await expectRequest(1, "POST", list).json()).toStrictEqual({
    access_group_name: "Readers",
    description: "Reports",
  });
  expect(expectRequest(2, "GET", list).body).toBeNull();
});

it("lets an Admin Viewer read the list and encoded detail with unresolved labels", async () => {
  const user = userEvent.setup();
  Object.assign(auth, { userRole: "Admin Viewer", accessToken: "sk-viewer" });
  testQueryClient.setQueryDefaults(accessGroupKeys.detail(group.access_group_id), {
    staleTime: 0,
    refetchOnMount: true,
  });
  serve(Response.json([{ ...group, updated_by: "old" }]), Response.json(group));
  renderWithProviders(<AccessGroupsPage />);

  await user.click(await screen.findByText(group.access_group_id));
  expect(await screen.findByRole("heading", { name: "Readers" })).toBeInTheDocument();
  expect(screen.getByText("creator")).toBeInTheDocument();
  expect(await screen.findByText("editor")).toBeInTheDocument();
  expect(screen.getByText("gpt-4o")).toBeInTheDocument();
  await user.click(screen.getByRole("tab", { name: /MCP Servers/ }));
  expect(await screen.findByText("srv-1")).toBeInTheDocument();
  await user.click(screen.getByRole("tab", { name: /Agents/ }));
  expect(await screen.findByText("agent-1")).toBeInTheDocument();
  expect(expectRequest(0, "GET", list).body).toBeNull();
  expect(expectRequest(1, "GET", detail).body).toBeNull();
});

it("sends an empty array for the cleared tab and omits unvisited resources and assignments", async () => {
  const user = userEvent.setup();
  const close = vi.fn();
  serve(Response.json({ ...group, access_model_names: [] }));
  renderWithProviders(<AccessGroupEditModal visible accessGroup={group} onCancel={close} />);
  await user.click(screen.getByRole("tab", { name: "Models" }));
  await user.click(await screen.findByRole("button", { name: "Clear models" }));
  await user.click(screen.getByRole("button", { name: "Save Changes" }));

  await waitFor(() => expect(close).toHaveBeenCalledOnce());
  expect(await expectRequest(0, "PUT", detail).json()).toStrictEqual({
    access_group_name: "Readers",
    description: "Reports",
    access_model_names: [],
  });
});

it("deletes without a body and refreshes the list without parsing the 204", async () => {
  const user = userEvent.setup();
  const empty = new Response(null, { status: 204 });
  const parse = vi.spyOn(empty, "json");
  serve(Response.json([group]), empty, Response.json([]));
  renderWithProviders(<AccessGroupsPage />);
  await user.click(await screen.findByTestId("access-group-actions-dev/#1"));
  await user.click(await screen.findByTestId("access-group-action-delete"));
  const dialog = await screen.findByRole("dialog", { name: "Delete Access Group" });
  await user.click(within(dialog).getByRole("button", { name: "Delete" }));

  await waitFor(() => expect(requests).toHaveLength(3));
  expect(expectRequest(1, "DELETE", detail).body).toBeNull();
  expect(parse).not.toHaveBeenCalled();
  expect(expectRequest(2, "GET", list).body).toBeNull();
  await waitFor(() => expect(screen.queryByText("Readers")).not.toBeInTheDocument());
});

it("keeps a viewer's rejected edit open and propagates the delete denial without invalidating", async () => {
  const user = userEvent.setup();
  Object.assign(auth, { userRole: "Admin Viewer", accessToken: "sk-viewer" });
  const denied = () => Response.json({ error: { message: "Forbidden" } }, { status: 403 });
  serve(Response.json(group), denied(), denied());
  renderWithProviders(<AccessGroupDetail accessGroupId={group.access_group_id} onBack={vi.fn()} />);
  await user.click(await screen.findByRole("button", { name: "Edit Access Group" }));
  await user.click(await screen.findByRole("button", { name: "Save Changes" }));
  await waitFor(() => expect(testQueryClient.getMutationCache().getAll()[0]?.state.status).toBe("error"));
  expect(screen.getByRole("dialog")).toBeInTheDocument();
  expect(await expectRequest(1, "PUT", detail).json()).toStrictEqual({
    access_group_name: "Readers",
    description: "Reports",
  });
  await user.click(screen.getByRole("button", { name: "Cancel" }));

  const { result } = renderHook(useDeleteAccessGroup, {
    wrapper: function Wrapper({ children }) {
      return <QueryClientProvider client={testQueryClient}>{children}</QueryClientProvider>;
    },
  });
  await expect(result.current.mutateAsync(group.access_group_id)).rejects.toThrow("Forbidden");
  expect(expectRequest(2, "DELETE", detail).body).toBeNull();
  expect(requests).toHaveLength(3);
  expect(testQueryClient.getQueryState(accessGroupKeys.detail(group.access_group_id))?.isInvalidated).toBe(false);
});
