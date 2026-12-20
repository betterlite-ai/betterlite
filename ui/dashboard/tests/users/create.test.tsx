import { CreateUserButton } from "@/components/CreateUserButton";
import BulkCreateUsersButton from "@/components/bulk_create_users_button";
import { setGlobalLitellmHeaderName, switchToWorkerUrl, userCreateCall } from "@/components/networking";
import userEvent, { PointerEventsCheckLevel } from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { chooseSelectOption, fireEvent, renderWithProviders, screen, waitFor, within } from "../test-utils";
import { member, post, recordRequests, roles, team, token } from "./transport";

vi.mock("@/app/(dashboard)/hooks/organizations/useOrganizations", () => ({
  useOrganizations: () => ({ data: [{ organization_id: "lab", organization_alias: "Research" }] }),
}));
vi.mock("@/app/(dashboard)/hooks/teams/useTeams", () => ({
  useInfiniteTeams: () => ({ data: { pages: [{ teams: [{ team_alias: "Core", team_id: "core" }] }] } }),
}));

const proxy = "https://gateway.example.org";
const create = "/user/new";
const invite = "/invitation/new";
const email = "ann@example.org";
const base = { user_id: null, auto_create_key: false, user_email: email, user_role: "internal_user" };

it.each([false, true])("creates from the standalone form and displays the link with SSO enabled=%s", async (sso) => {
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  switchToWorkerUrl(proxy);
  const calls = recordRequests(({ path }) => {
    if (path === "/sso/get/ui_settings")
      return Response.json({ PROXY_BASE_URL: proxy, SSO_ENABLED: sso, sso_configured: sso });
    if (path === create) return Response.json({ user_id: "ann", key: "" });
    if (path === invite) return Response.json({ id: "welcome", user_id: "ann", has_user_setup_sso: false });
    return Response.json({ data: [] });
  });
  renderWithProviders(<CreateUserButton accessToken={token} userID="operator" possibleUIRoles={roles} />);
  await user.click(screen.getByText("+ Invite User"));
  const dialog = within(await screen.findByRole("dialog", { name: "Invite User" }));
  await user.type(dialog.getByLabelText("User Email"), email);
  await chooseSelectOption(user, dialog.getByRole("combobox", { name: /Global Proxy Role/ }), /Developer/);
  await chooseSelectOption(user, dialog.getByPlaceholderText("Search or select a team"), /^Core/);
  await user.click(dialog.getByRole("combobox", { name: "Organization" }));
  await user.click(await screen.findByText("Research (lab)"));
  if (screen.queryByRole("listbox")) await user.keyboard("{Escape}");
  fireEvent.change(dialog.getByLabelText("Metadata"), { target: { value: '{"office":"London"}' } });
  await user.click(dialog.getByRole("checkbox", { name: "Send invitation email" }));
  await user.click(dialog.getByRole("button", { name: "Invite User" }));
  const result = within(await screen.findByRole("dialog", { name: "Invitation Link" }));
  expect(result.getByText("ann")).toBeInTheDocument();
  expect(result.getByText(sso ? proxy + "/ui" : proxy + "/ui/onboarding?invitation_id=welcome")).toBeInTheDocument();
  const body = {
    ...base,
    send_invite_email: false,
    team_id: "core",
    organizations: ["lab"],
    metadata: { office: "London" },
    models: ["no-default-models"],
  };
  expect(calls.filter(({ method }) => method === "POST")).toEqual([
    post(create, body),
    ...(sso ? [] : [post(invite, { user_id: "ann" })]),
  ]);
});

it("returns the nested identity to an embedded caller without generating an invite", async () => {
  const user = userEvent.setup();
  const created = vi.fn();
  const calls = recordRequests(({ path }) =>
    Response.json(path === create ? { data: { user_id: "embedded" } } : { data: [] }),
  );
  renderWithProviders(
    <CreateUserButton
      accessToken={token}
      userID="operator"
      possibleUIRoles={roles}
      isEmbedded
      onUserCreated={created}
    />,
  );
  await user.type(screen.getByLabelText("User Email"), email);
  await user.click(screen.getByRole("button", { name: "Create User" }));
  await waitFor(() => expect(created).toHaveBeenCalledWith("embedded"));
  expect(calls.filter(({ method }) => method === "POST")).toEqual([
    post(create, {
      ...base,
      user_role: "internal_user_viewer",
      send_invite_email: true,
      models: ["no-default-models"],
    }),
  ]);
});

it("merges description, preserves the supplied identity and rejects malformed metadata before sending", async () => {
  setGlobalLitellmHeaderName("X-Session");
  const calls = recordRequests(() => Response.json({ user_id: "ann", key: "" }));
  const fields = {
    ...member,
    user_alias: "Annie",
    send_invite_email: false,
    max_budget: 12.5,
    budget_duration: "7d",
    teams: [],
    models: ["gpt-4o"],
  };
  await expect(
    userCreateCall(token, null, { ...fields, description: "staff", auto_create_key: true }),
  ).resolves.toEqual({ user_id: "ann", key: "" });
  await expect(userCreateCall(token, null, { metadata: "{" })).rejects.toThrow("Failed to parse metadata");
  expect(calls).toEqual([
    {
      ...post(create, { ...fields, auto_create_key: false, metadata: { description: "staff" } }),
      headers: { "content-type": "application/json", "x-session": "Bearer sk-operator" },
    },
  ]);
});

it("uploads CSV rows in order and continues after duplicate and invitation errors", async () => {
  const user = userEvent.setup();
  const completed = vi.fn();
  const responses = [
    Response.json({ user_id: "ann", key: "" }),
    Response.json({ user_id: "ann", id: "first" }),
    Response.json({ error: { message: "Duplicate email" } }, { status: 409 }),
    Response.json({ key: "created", data: { user_id: "ben" } }),
    Response.json({ error: { message: "No invitation" } }, { status: 400 }),
    Response.json({ user_id: "cam", key: "" }),
    Response.json({ user_id: "cam", id: "last" }),
  ];
  const calls = recordRequests(({ path }) => {
    if (path === "/sso/get/ui_settings") return Response.json({ SSO_ENABLED: false });
    return responses.shift() ?? Response.json({}, { status: 500 });
  });
  renderWithProviders(
    <BulkCreateUsersButton accessToken={token} teams={[team]} possibleUIRoles={roles} onUsersCreated={completed} />,
  );
  await user.click(screen.getByText("+ Bulk Invite Users"));
  const csv = [
    "user_email,user_role,teams,max_budget,budget_duration,models",
    'ann@example.org,internal_user,core,12.5,7d,"gpt-4o, small"',
    "taken@example.org,internal_user,,,,",
    "ben@example.org,internal_user,,,,",
    "cam@example.org,internal_user,,,,",
  ].join("\n");
  const file = new File([csv], "users.csv", { type: "text/csv" });
  fireEvent.change(screen.getByLabelText(/drag and drop your csv file here/i), { target: { files: [file] } });
  await user.click((await screen.findAllByRole("button", { name: "Create 4 Users" }))[0]);
  await waitFor(() => expect(completed).toHaveBeenCalledOnce());
  expect(screen.getByText("3 Successful")).toBeInTheDocument();
  expect(screen.getByText("1 Failed")).toBeInTheDocument();
  expect(screen.getByText(/Duplicate email/)).toBeInTheDocument();
  expect(screen.getByText(window.location.origin + "/ui/onboarding?invitation_id=first")).toBeInTheDocument();
  expect(screen.getByText(window.location.origin + "/ui/onboarding?invitation_id=last")).toBeInTheDocument();
  expect(calls.filter(({ method }) => method === "POST")).toEqual([
    post(create, { ...base, teams: ["core"], max_budget: 12.5, budget_duration: "7d", models: ["gpt-4o", "small"] }),
    post(invite, { user_id: "ann" }),
    post(create, { ...base, user_email: "taken@example.org" }),
    post(create, { ...base, user_email: "ben@example.org" }),
    post(invite, { user_id: "ben" }),
    post(create, { ...base, user_email: "cam@example.org" }),
    post(invite, { user_id: "cam" }),
  ]);
});

it.each([true, false])("checks CSV identities before displaying an SSO link, valid first row=%s", async (valid) => {
  const user = userEvent.setup();
  const completed = vi.fn();
  const responses = valid ? [Response.json({ user_id: "ann" })] : [];
  const calls = recordRequests(({ path }) => {
    if (path === "/sso/get/ui_settings") return Response.json({ SSO_ENABLED: true });
    return responses.shift() ?? Response.json({ data: { user_id: "nested-only" }, key: "", error: "No identity" });
  });
  renderWithProviders(
    <BulkCreateUsersButton accessToken={token} teams={[team]} possibleUIRoles={roles} onUsersCreated={completed} />,
  );
  await user.click(screen.getByText("+ Bulk Invite Users"));
  const file = new File(
    ["user_email,user_role\nann@example.org,internal_user\nben@example.org,internal_user"],
    "users.csv",
    {
      type: "text/csv",
    },
  );
  fireEvent.change(screen.getByLabelText(/drag and drop your csv file here/i), { target: { files: [file] } });
  await user.click((await screen.findAllByRole("button", { name: "Create 2 Users" }))[0]);
  expect(await screen.findByText(valid ? "1 Failed" : "2 Failed")).toBeInTheDocument();
  expect(screen.getAllByText(/No identity/)).toHaveLength(valid ? 1 : 2);
  expect(completed).toHaveBeenCalledTimes(valid ? 1 : 0);
  if (valid) expect(screen.getByText(window.location.origin + "/ui")).toBeInTheDocument();
  expect(calls.filter(({ method }) => method === "POST")).toEqual([
    post(create, base),
    post(create, { ...base, user_email: "ben@example.org" }),
  ]);
});
