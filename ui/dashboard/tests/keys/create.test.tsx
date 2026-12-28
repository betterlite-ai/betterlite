import CreateKey from "@/components/organisms/create_key_button";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import { renderWithProviders, screen, waitFor } from "../test-utils";

vi.mock("@/app/(dashboard)/hooks/useCan", () => ({ default: () => true }));
vi.mock("@/app/(dashboard)/hooks/tags/useTags", () => ({ useTags: () => ({ data: {} }) }));
vi.mock("@/app/(dashboard)/hooks/teams/useTeams", () => ({ useInfiniteTeams: () => ({ data: { pages: [] } }) }));
vi.mock("@/app/(dashboard)/hooks/accessGroups/useAccessGroups", () => ({ useAccessGroups: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/organizations/useOrganizations", () => ({ useOrganizations: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/uiSettings/useUISettings", () => ({
  useUISettings: () => ({ data: { values: {} } }),
}));
vi.mock("@/app/(dashboard)/hooks/projects/useProjects", () => ({ useProjects: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/budgets/useBudgetOptions", () => ({ useBudgetOptions: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPServers", () => ({ useMCPServers: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPToolsets", () => ({ useMCPToolsets: () => ({ data: [] }) }));
vi.mock("@/app/(dashboard)/hooks/mcpServers/useMCPAccessGroups", () => ({ useMCPAccessGroups: () => ({ data: [] }) }));
vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn() }) }));

afterEach(() => {
  vi.unstubAllGlobals();
});

it("offers the optional key controls and sends the selected policies and prompts without a subscription", async () => {
  const user = userEvent.setup();
  const addKey = vi.fn();
  const result = { key: "sk-once", token_id: "hash", key_alias: "ops" };
  const catalog = {
    data: [{ id: "gpt-4o" }],
    guardrails: [],
    agents: [],
    plugins: [],
    router_settings: {},
    policies: [],
    prompts: [],
    endpoints: [],
    components: { schemas: { GenerateKeyRequest: { properties: {} } } },
  };
  const requests: unknown[] = [];
  vi.stubGlobal("fetch", async (url: string, init: RequestInit = {}) => {
    const create = new URL(url, window.location.origin).pathname === "/key/generate";
    if (create) requests.push(JSON.parse(String(init.body)));
    return new Response(JSON.stringify(create ? result : catalog), { headers: { "Content-Type": "application/json" } });
  });
  renderWithProviders(<CreateKey team={null} teams={[]} data={[]} addKey={addKey} />);
  await user.click(screen.getByTestId("create-key-button"));
  await user.type(await screen.findByLabelText(/Key Name/), "ops");
  await user.click(screen.getByRole("button", { name: /Optional Settings/i }));
  await user.type(await screen.findByPlaceholderText("Select or enter policies"), "audit{Enter}");
  await user.type(screen.getByPlaceholderText("Select or enter prompts"), "greeting{Enter}");
  expect(await screen.findByPlaceholderText("Select or enter pass through routes")).toBeEnabled();
  expect(screen.getByRole("button", { name: "Add Model Budget" })).toBeEnabled();
  expect(screen.getByPlaceholderText("Select or enter guardrails")).toBeEnabled();
  await user.click(screen.getByRole("button", { name: /Logging Settings/i }));
  expect(await screen.findByRole("button", { name: /Add Integration/i })).toBeEnabled();
  await user.click(screen.getByRole("button", { name: /^Create Key$/i }));
  await waitFor(() => expect(addKey).toHaveBeenCalledWith(result));
  expect(requests).toEqual([
    {
      team_id: null,
      tpm_limit_type: null,
      rpm_limit_type: null,
      key_alias: "ops",
      user_id: "user-1",
      models: [],
      key_type: "llm_api",
      duration: null,
      metadata: {},
      policies: ["audit"],
      prompts: ["greeting"],
    },
  ]);
});
