import TeamSSOSettings from "@/components/TeamSSOSettings";
import { setGlobalLitellmHeaderName } from "@/components/networking";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import { renderWithProviders, screen } from "../test-utils";

vi.mock("@/app/(dashboard)/hooks/organizations/useOrganizations", () => ({ useOrganizations: () => ({ data: [] }) }));
vi.mock("@/components/ModelSelect/ModelSelect", () => ({ ModelSelect: () => null }));

afterEach(() => {
  vi.unstubAllGlobals();
  setGlobalLitellmHeaderName();
});

it("loads team defaults, saves the edited fields at the top level and reads them again on reopen", async () => {
  const user = userEvent.setup();
  const saved = {
    models: ["gpt-4o"],
    max_budget: 12.5,
    budget_duration: "7d",
    tpm_limit: 500,
    rpm_limit: 10,
    team_member_permissions: ["/key/generate"],
  };
  const initial = { ...saved, max_budget: 5, organization_id: null };
  const field_schema = { properties: { max_budget: { description: "Default maximum budget" } } };
  const transport = vi
    .fn<typeof fetch>()
    .mockResolvedValueOnce(Response.json({ values: initial, field_schema }))
    .mockResolvedValueOnce(Response.json({ status: "success", settings: saved }))
    .mockResolvedValueOnce(Response.json({ values: { ...saved, organization_id: null }, field_schema }));
  setGlobalLitellmHeaderName("X-Session");
  vi.stubGlobal("fetch", transport);

  const tab = <TeamSSOSettings accessToken="sk-session" userID="ann" userRole="Admin" />;
  const first = renderWithProviders(tab);
  expect(await screen.findByText("$5")).toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Edit Settings" }));
  const budget = screen.getByLabelText("Max Budget");
  await user.clear(budget);
  await user.type(budget, "12.5");
  await user.click(screen.getByRole("button", { name: "Save Changes" }));
  expect(await screen.findByText("$12.5")).toBeInTheDocument();

  first.unmount();
  renderWithProviders(tab);
  expect(await screen.findByText("$12.5")).toBeInTheDocument();
  const headers = { "Content-Type": "application/json", "X-Session": "Bearer sk-session" };
  const read = { method: "GET", path: "/get/default_team_settings", headers, body: null };
  expect(
    transport.mock.calls.map(([url, init]) => ({
      method: init?.method,
      path: new URL(String(url), window.location.origin).pathname,
      headers: init?.headers,
      body: init?.body ? JSON.parse(String(init.body)) : null,
    })),
  ).toEqual([
    read,
    { method: "PATCH", path: "/update/default_team_settings", headers, body: { ...saved, organization_id: null } },
    read,
  ]);
});
