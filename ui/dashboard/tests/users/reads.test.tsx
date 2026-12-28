import { useInfiniteUsers, useUserEmailLookup, useUserLookup } from "@/app/(dashboard)/hooks/users/useUsers";
import ViewUserDashboard from "@/app/(dashboard)/users/_components/view_users";
import { getPossibleUserRoles, userFilterUICall, userGetInfoV2, userListCall } from "@/components/networking";
import { QueryClientProvider } from "@tanstack/react-query";
import userEvent, { PointerEventsCheckLevel } from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { renderHook, renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";
import { get, member, post, recordRequests, roles, row, token } from "./transport";

vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({
  default: () => ({ accessToken: "sk-operator", userRole: "Admin", premiumUser: false }),
}));
vi.mock("@/app/(dashboard)/hooks/organizations/useOrganizations", () => ({ useOrganizations: () => ({ data: [] }) }));

const wrapper = ({ children }: React.PropsWithChildren) => (
  <QueryClientProvider client={testQueryClient}>{children}</QueryClientProvider>
);
const first = "/user/list?page=1&page_size=25&sort_by=created_at&sort_order=desc";
const page = { users: [row], page: 1, total: 1, page_size: 25, total_pages: 1 };
const dashboard = { accessToken: token, userID: "operator", token, teams: [] };

it("loads the initial page, resets the selected user's password and removes the deleted row", async () => {
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  const calls = recordRequests(({ path }) => {
    if (path.startsWith("/user/list")) return Response.json(page);
    if (path === "/user/available_roles") return Response.json(roles);
    if (path === "/get/internal_user_settings") return Response.json({ values: {} });
    if (path === "/invitation/new") return Response.json({ id: "reset", user_id: "ann", has_user_setup_sso: false });
    if (path === "/user/delete") return Response.json(1);
    return Response.json({ data: [] });
  });
  renderWithProviders(<ViewUserDashboard {...dashboard} userRole="Admin" />);
  expect(await screen.findByText(member.user_email)).toBeInTheDocument();
  expect(calls.filter(({ path }) => path.startsWith("/user/list"))).toEqual([get(first)]);
  await user.click(screen.getByTestId("sort-header-user_email"));
  await user.type(screen.getByPlaceholderText("Search by email or ID…"), " Ann ");
  const sorted = "/user/list?page=1&page_size=25&sort_by=user_email&sort_order=asc";
  await waitFor(() => expect(calls).toContainEqual(get(sorted + "&search=Ann")));
  expect(calls).toContainEqual(get(sorted));
  await user.click(await screen.findByTestId("user-actions-ann"));
  await user.click(await screen.findByTestId("user-action-reset-password"));
  expect(await screen.findByText(/\/ui\/onboarding\?invitation_id=reset&action=reset_password$/)).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Close" }));
  await user.click(screen.getByTestId("user-actions-ann"));
  await user.click(await screen.findByTestId("user-action-delete"));
  await user.click(await screen.findByRole("button", { name: "Delete" }));
  expect(await screen.findByText("No users found")).toBeInTheDocument();
  expect(calls.filter(({ method }) => method === "POST")).toEqual([
    post("/invitation/new", { user_id: "ann" }),
    post("/user/delete", { user_ids: ["ann"] }),
  ]);
});

it("pages viewer rows without invitation, bulk or settings controls", async () => {
  const user = userEvent.setup();
  const second = "/user/list?page=2&page_size=25&sort_by=created_at&sort_order=desc";
  const nextRow = { ...row, user_id: "ben", user_email: "ben@example.org", key_count: 0 };
  const calls = recordRequests(({ path }) => {
    if (path === first) return Response.json({ ...page, total: 26, total_pages: 2 });
    if (path === second) return Response.json({ ...page, page: 2, total: 26, total_pages: 2, users: [nextRow] });
    return Response.json({ data: [] });
  });
  renderWithProviders(<ViewUserDashboard {...dashboard} userRole="Admin Viewer" />);
  expect(await screen.findByText(member.user_email)).toBeInTheDocument();
  expect(screen.getByText("Annie")).toBeInTheDocument();
  expect(screen.getByText("sso-ann")).toBeInTheDocument();
  expect(screen.getByText("2 Keys")).toBeInTheDocument();
  expect(screen.queryByTestId("toggle-user-selection")).not.toBeInTheDocument();
  expect(screen.queryByText(/Invite User/)).not.toBeInTheDocument();
  expect(screen.queryByText("Default User Settings")).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Go to next page" }));
  expect(await screen.findByText(nextRow.user_email)).toBeInTheDocument();
  expect(screen.getByText("No Keys")).toBeInTheDocument();
  expect(screen.getByRole("button", { name: "Go to next page" })).toBeDisabled();
  expect(calls.filter(({ path }) => path.startsWith("/user/list"))).toEqual([get(first), get(second)]);
});

it("serializes the combined filters once, escapes reserved characters and omits empty filters", async () => {
  const calls = recordRequests(() => Response.json(page));
  const result = await userListCall(
    token,
    ["ann", "ben"],
    1,
    25,
    "ann@",
    "internal_user",
    "core",
    "sso-ann",
    "user_email",
    "asc",
    ["lab", "ops"],
    "Ann",
  );
  expect(result).toEqual(page);
  await userListCall(token, [], 2, 1, "", "", "", "", "user_email", "asc", [], "");
  await userListCall(token);
  expect(calls).toEqual([
    get(
      "/user/list?user_ids=ann%2Cben&page=1&page_size=25&user_email=ann%40&role=internal_user&team=core&sso_user_ids=sso-ann&sort_by=user_email&sort_order=asc&organization_ids=lab%2Cops&search=Ann",
    ),
    get("/user/list?page=2&page_size=1&sort_by=user_email&sort_order=asc"),
    get("/user/list"),
  ]);
});

it.each(["", "ann+tag"])("pages the unsorted picker with email %s", async (email) => {
  const calls = recordRequests(({ path }) =>
    Response.json({ ...page, page: path.includes("page=2") ? 2 : 1, page_size: 50, total_pages: 2 }),
  );
  const { result } = renderHook(() => useInfiniteUsers(undefined, email), { wrapper });
  await waitFor(() => expect(result.current.hasNextPage).toBe(true));
  expect(result.current.data?.pages[0].users).toEqual([row]);
  expect((await result.current.fetchNextPage()).hasNextPage).toBe(false);
  const suffix = email ? "&user_email=ann%2Btag" : "";
  expect(calls).toEqual([
    get("/user/list?page=1&page_size=50" + suffix),
    get("/user/list?page=2&page_size=50" + suffix),
  ]);
});

it("sorts and deduplicates lookup ids and excludes missing email addresses", async () => {
  const calls = recordRequests(() => Response.json({ ...page, users: [row, { user_id: "ben", user_email: null }] }));
  const { result } = renderHook(() => useUserEmailLookup(["ben", "", "ann", "ann"]), { wrapper });
  await waitFor(() => expect(result.current.data).toEqual({ ann: member.user_email }));
  expect(calls).toEqual([get("/user/list?user_ids=ann%2Cben&page=1&page_size=2")]);
});

it.each([100, 101])("caps both the sorted id list and page size at 100 with %i IDs", async (count) => {
  const ids = Array.from({ length: 100 }, (_, i) => String(i + 100));
  const calls = recordRequests(() => Response.json({ ...page, users: [] }));
  const input = Array.from({ length: count }, (_, i) => String(99 + count - i));
  const { result } = renderHook(() => useUserEmailLookup(input), { wrapper });
  await waitFor(() => expect(result.current.data).toEqual({}));
  expect(calls).toEqual([get(`/user/list?user_ids=${ids.join("%2C")}&page=1&page_size=100`)]);
});

it("does not turn blank lookups into unfiltered list requests", () => {
  const calls = recordRequests(() => Response.json(page));
  const emails = renderHook(() => useUserEmailLookup(["", ""]), { wrapper });
  const single = renderHook(() => useUserLookup(null), { wrapper });
  expect(emails.result.current.fetchStatus).toBe("idle");
  expect(single.result.current.fetchStatus).toBe("idle");
  expect(calls).toEqual([]);
});

it.each(["ann", "an"])("requires an exact single-user lookup match for %s", async (id) => {
  const calls = recordRequests(() => Response.json(page));
  const { result } = renderHook(() => useUserLookup(id), { wrapper });
  await waitFor(() => expect(result.current.data).toEqual(id === "ann" ? row : null));
  expect(calls).toEqual([get(`/user/list?user_ids=${id}&page=1&page_size=1`)]);
});

it("loads role labels, bare search results and direct v2 identities", async () => {
  const found = [{ user_id: "ann", user_email: member.user_email, user_alias: "Annie" }];
  const info = { ...row, teams: ["core"], object_permission: { mcp_servers: ["docs"] } };
  const calls = recordRequests(({ path }) => {
    if (path === "/user/available_roles") return Response.json(roles);
    return Response.json(path.startsWith("/user/filter/ui") ? found : info);
  });
  expect(await getPossibleUserRoles(token)).toEqual(roles);
  expect(await userFilterUICall(token, new URLSearchParams({ search: "Ann", team_id: "core" }))).toEqual(found);
  expect(await userFilterUICall(token, new URLSearchParams({ user_email: "ann@" }))).toEqual(found);
  expect(await userFilterUICall(token, new URLSearchParams({ user_id: "ann" }))).toEqual(found);
  expect(await userGetInfoV2(token, "ann")).toEqual(info);
  expect(await userGetInfoV2(token)).toEqual(info);
  expect(calls).toEqual([
    get("/user/available_roles"),
    get("/user/filter/ui?team_id=core&search=Ann"),
    get("/user/filter/ui?user_email=ann%40"),
    get("/user/filter/ui?user_id=ann"),
    get("/v2/user/info?user_id=ann"),
    get("/v2/user/info"),
  ]);
});
