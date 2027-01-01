import { DefaultUserSettingsForm } from "@/app/(dashboard)/users/_components/default-user-settings/DefaultUserSettingsForm";
import { getPossibleUserRoles, userCreateCall } from "@/components/networking";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { renderWithProviders, screen } from "../test-utils";
import { get, headers, post, recordRequests, roles, token } from "./transport";

vi.mock("@/components/ModelSelect/ModelSelect", () => ({ ModelSelect: () => null, MODEL_SENTINEL_OPTIONS: [] }));
vi.mock("@/app/(dashboard)/hooks/teams/useTeams", () => ({ useInfiniteTeams: () => ({ data: { pages: [] } }) }));

const empty = { user_role: null, max_budget: null, budget_duration: null, models: null, teams: null };
const populated = {
  user_role: "internal_user",
  max_budget: 12.5,
  budget_duration: "7d",
  models: ["gpt-4o"],
  teams: [
    { team_id: "core", max_budget_in_team: 2.5, user_role: "user" },
    { team_id: "ops", max_budget_in_team: null, user_role: "admin" },
  ],
};

it.each([
  { name: "blank fields", before: { ...empty, max_budget: 1 }, after: empty },
  { name: "membership records", before: { ...populated, max_budget: 1 }, after: populated },
])("saves $name directly and renders a fresh settings response", async ({ before, after }) => {
  const user = userEvent.setup();
  const read = "/get/internal_user_settings";
  const identities = ["inherited", "explicit", "nullable"];
  let saved = false;
  const calls = recordRequests(({ path }) => {
    if (path === "/user/available_roles") return Response.json(roles);
    if (path === read) {
      const reloaded = { ...after, user_role: after.user_role ?? "internal_user_viewer" };
      return Response.json({ values: saved ? reloaded : before, field_schema: {} });
    }
    if (path === "/user/new") return Response.json({ user_id: identities.shift(), key: "" });
    saved = true;
    return Response.json({ status: "success", settings: after });
  });
  const options = await getPossibleUserRoles(token);
  renderWithProviders(<DefaultUserSettingsForm possibleUIRoles={options} />);
  await user.click(await screen.findByRole("button", { name: "Edit Settings" }));
  const budget = screen.getByLabelText("Max Budget (USD)");
  await user.clear(budget);
  if (after.max_budget !== null) await user.type(budget, "12.5");
  await user.click(screen.getByRole("button", { name: "Save Changes" }));
  if (after.teams) {
    expect(await screen.findByText("12.5")).toBeInTheDocument();
    expect(screen.getByText("Developer")).toBeInTheDocument();
    expect(screen.getByText("weekly")).toBeInTheDocument();
    expect(screen.getByText("gpt-4o")).toBeInTheDocument();
    expect(screen.getByText("core · $2.5 max budget · user")).toBeInTheDocument();
    expect(screen.getByText("ops · admin")).toBeInTheDocument();
  } else {
    expect(await screen.findByText("Observer")).toBeInTheDocument();
    expect(screen.getByText("None")).toBeInTheDocument();
    expect(screen.getByText("No reset")).toBeInTheDocument();
    expect(screen.getAllByText("Not set")).toHaveLength(2);
  }
  const settings = { ...get(read), headers: { authorization: headers.authorization } };
  expect(calls).toEqual([
    get("/user/available_roles"),
    settings,
    { method: "PATCH", path: "/update/internal_user_settings", headers, body: after },
    settings,
  ]);
  if (after.teams) {
    const fields = { user_role: after.user_role, send_invite_email: false };
    await userCreateCall(token, null, { ...fields, user_email: "inherited@example.org" });
    await userCreateCall(token, null, { ...fields, user_email: "explicit@example.org", teams: [] });
    await userCreateCall(token, null, { ...fields, user_email: "nullable@example.org", teams: null });
    const common = { user_id: null, user_role: "internal_user", send_invite_email: false, auto_create_key: false };
    expect(calls.filter(({ method }) => method === "POST")).toEqual([
      post("/user/new", { ...common, user_email: "inherited@example.org" }),
      post("/user/new", { ...common, user_email: "explicit@example.org", teams: [] }),
      post("/user/new", { ...common, user_email: "nullable@example.org", teams: null }),
    ]);
  }
});
