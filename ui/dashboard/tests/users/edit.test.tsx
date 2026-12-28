import UserInfoView from "@/app/(dashboard)/users/_components/view_users/user_info_view";
import { userUpdateUserCall } from "@/components/networking";
import userEvent, { PointerEventsCheckLevel } from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { fireEvent, renderWithProviders, screen } from "../test-utils";
import { get, member, post, recordRequests, roles, row, team, token } from "./transport";

vi.mock("next/navigation", () => ({
  useRouter: () => ({ push: vi.fn() }),
  usePathname: () => "/users",
  useSearchParams: () => new URLSearchParams(),
}));
vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({
  default: () => ({ userId: "operator", userRole: "Admin", premiumUser: false, accessToken: "sk-operator" }),
}));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPServers", () => ({ useMCPServers: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPToolsets", () => ({ useMCPToolsets: () => ({ data: [] }) }));
vi.mock("@/components/mcp_server_management/MCPServerSelector", () => ({ default: () => null }));
vi.mock("@/components/mcp_server_management/MCPToolPermissions", () => ({ default: () => null }));

const props = { userId: "ann", accessToken: token, userRole: "Admin", onClose: vi.fn(), possibleUIRoles: roles };
const info = "/v2/user/info?user_id=ann";
const object_permission = {
  mcp_servers: ["docs"],
  mcp_access_groups: [],
  mcp_toolsets: [],
  mcp_tool_permissions: { docs: ["read"] },
};

it("saves the non-premium single-user model cap with nullable limits and retained grants", async () => {
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  const calls = recordRequests(({ path }) => {
    if (path === info)
      return Response.json({
        ...row,
        teams: [],
        object_permission,
        model_max_budget: { "gpt-4o": { budget_limit: 2, time_period: "7d" } },
      });
    if (path === "/user/update") return Response.json({ user_id: "ann", data: { ...row, max_budget: null } });
    return Response.json({ data: [{ id: "gpt-4o" }] });
  });
  renderWithProviders(<UserInfoView {...props} initialTab={1} />);
  expect(await screen.findByText("Annie")).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Edit Settings" }));
  const cap = await screen.findByPlaceholderText("Max spend ($)");
  expect(cap).toBeEnabled();
  expect(cap).toHaveValue(2);
  fireEvent.change(cap, { target: { value: "4.5" } });
  await user.click(screen.getByRole("checkbox", { name: "Unlimited Budget" }));
  await user.click(screen.getByRole("combobox", { name: "Reset Budget" }));
  await user.click(await screen.findByRole("option", { name: "n/a" }));
  fireEvent.change(screen.getByLabelText("Metadata"), { target: { value: '{"office":"Oslo"}' } });
  await user.click(screen.getByRole("button", { name: "Save Changes" }));
  await user.click(await screen.findByRole("button", { name: "Edit Settings" }));
  expect(await screen.findByPlaceholderText("Max spend ($)")).toHaveValue(4.5);
  expect(screen.getByRole("checkbox", { name: "Unlimited Budget" })).toBeChecked();
  expect(calls.filter(({ path }) => path.includes("/user/"))).toEqual([
    get(info),
    post("/user/update", {
      ...member,
      user_alias: "Annie",
      models: ["gpt-4o"],
      max_budget: null,
      budget_duration: null,
      model_max_budget: { "gpt-4o": { budget_limit: 4.5, time_period: "7d" } },
      metadata: { office: "Oslo" },
      object_permission,
    }),
  ]);
});

it("passes explicit rate-limit clears and the supplied role and returns the update envelope", async () => {
  const result = { user_id: "ann", data: { ...row, user_role: "internal_user_viewer" } };
  const calls = recordRequests(() => Response.json(result));
  const fields = { user_id: "ann", tpm_limit: null, rpm_limit: null };
  expect(await userUpdateUserCall(token, fields, "internal_user_viewer")).toEqual(result);
  expect(calls).toEqual([post("/user/update", { ...fields, user_role: "internal_user_viewer" })]);
});

it("reloads v2 membership after both joining and leaving a team", async () => {
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  let joined = false;
  const calls = recordRequests(({ path }) => {
    if (path === info) return Response.json({ ...row, teams: joined ? ["core"] : [] });
    if (path.startsWith("/team/list")) return Response.json([team]);
    if (path.startsWith("/team/info")) return Response.json({ team_info: team });
    if (path === "/team/member_add") joined = true;
    if (path === "/team/member_delete") joined = false;
    return Response.json({ data: [] });
  });
  renderWithProviders(<UserInfoView {...props} />);
  await user.click(await screen.findByText("Add Team"));
  await user.click(screen.getAllByRole("combobox")[0]);
  await user.click(await screen.findByTitle("Core"));
  await user.click(screen.getByRole("button", { name: "Add to Team" }));
  await user.click(await screen.findByRole("button", { name: "Remove from Core" }));
  await user.click(await screen.findByRole("button", { name: "Delete" }));
  expect(await screen.findByText("No teams")).toBeInTheDocument();
  expect(calls.filter(({ path, method }) => path === info || method === "POST")).toEqual([
    get(info),
    post("/team/member_add", { team_id: "core", member: { user_id: "ann", role: "user" } }),
    get(info),
    post("/team/member_delete", { team_id: "core", user_id: "ann" }),
    get(info),
  ]);
});

it("keeps viewer detail read-only", async () => {
  const calls = recordRequests(({ path }) => Response.json(path === info ? { ...row, teams: [] } : { data: [] }));
  renderWithProviders(<UserInfoView {...props} userRole="Admin Viewer" initialTab={1} />);
  expect(await screen.findByText("Annie")).toBeInTheDocument();
  expect(screen.queryByRole("button", { name: /Edit Settings|Delete User|Reset Password/ })).not.toBeInTheDocument();
  expect(calls).toContainEqual(get(info));
});
