import AddModelPanel from "@/app/(dashboard)/models-and-endpoints/panels/AddModelPanel";
import userEvent, { PointerEventsCheckLevel } from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { renderWithProviders, screen, waitFor, within } from "../test-utils";
import { requests } from "./requests";

const mockAuthorized = vi.fn();
const team = { team_id: "core", team_alias: "Core", members_with_roles: [{ user_id: "user-1", role: "admin" }] };

vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({ default: () => mockAuthorized() }));
vi.mock("@/app/(dashboard)/hooks/uiSettings/usePtuCostAttributionEnabled", () => ({
  usePtuCostAttributionEnabled: () => false,
}));
vi.mock("@/app/(dashboard)/hooks/models/useModelCostMap", () => ({ useModelCostMap: () => ({ data: {} }) }));
vi.mock("@/app/(dashboard)/hooks/credentials/useCredentials", () => ({
  useCredentials: () => ({ data: { credentials: [] } }),
}));
vi.mock("@/app/(dashboard)/hooks/teams/useTeams", () => ({
  useTeams: () => ({ data: [team] }),
  useInfiniteTeams: () => ({
    data: { pages: [{ teams: [team], total: 1, page: 1, page_size: 20, total_pages: 1 }] },
    fetchNextPage: vi.fn(),
    hasNextPage: false,
    isFetchingNextPage: false,
    isLoading: false,
  }),
}));
vi.mock("@/app/(dashboard)/hooks/guardrails/useGuardrails", () => ({
  useGuardrails: () => ({ data: { guardrails: [] }, isLoading: false, error: null }),
}));
vi.mock("@/app/(dashboard)/hooks/tags/useTags", () => ({
  useTags: () => ({ data: {}, isLoading: false, error: null }),
}));
vi.mock("@/app/(dashboard)/hooks/providers/useProviderFields", () => ({
  useProviderFields: () => ({
    data: [
      {
        provider: "OpenAI",
        provider_display_name: "OpenAI",
        litellm_provider: "openai",
        default_model_placeholder: "gpt-4o",
        credential_fields: [{ key: "api_key", label: "API Key", field_type: "password", required: false }],
      },
    ],
    isLoading: false,
    error: null,
  }),
}));

const signedIn = (userRole: string) => ({
  token: "t",
  accessToken: "sk-session",
  userId: "user-1",
  userEmail: "user-1@example.org",
  userRole,
  premiumUser: false,
  disabledPersonalKeyCreation: false,
  showSSOBanner: false,
});

const pickTeam = async (user: ReturnType<typeof userEvent.setup>) => {
  await user.click(within(screen.getByTestId("team-dropdown")).getByRole("combobox"));
  await user.click(await screen.findByText("Core"));
};

const fillAndSubmit = async (user: ReturnType<typeof userEvent.setup>) => {
  await user.click(screen.getByRole("combobox", { name: /provider/i }));
  await user.click(await screen.findByText("OpenAI"));
  await user.type(await screen.findByPlaceholderText("gpt-3.5-turbo"), "gpt-4o");
  await user.click(screen.getByTestId("add-model-btn"));
  await waitFor(() => expect(requests.filter((request) => request.path === "/model/new")).toHaveLength(1));
};

it("lets a proxy admin without a premium claim scope the model to a team", async () => {
  mockAuthorized.mockReturnValue(signedIn("proxy_admin"));
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  renderWithProviders(<AddModelPanel />);
  await screen.findByText("Provider");

  const teamOnly = screen.getByRole("switch", { name: "Team-BYOK Model" });
  expect(teamOnly).not.toHaveAttribute("aria-disabled", "true");
  await user.hover(teamOnly);
  expect(screen.queryByText(/enterprise-only feature/)).not.toBeInTheDocument();
  await user.click(teamOnly);
  await screen.findByText("Select Team");
  await pickTeam(user);
  await fillAndSubmit(user);

  expect(requests).toContainEqual({
    method: "GET",
    path: "/models?include_model_access_groups=True&only_model_access_groups=True",
    body: null,
  });
  expect(requests.find((request) => request.path === "/model/new")).toEqual({
    method: "POST",
    path: "/model/new",
    body: {
      model_name: "gpt-4o",
      litellm_params: { custom_llm_provider: "openai", model: "gpt-4o" },
      model_info: { team_id: "core" },
    },
  });
});

it("still makes a team admin pick a team first and hides the Team-BYOK switch", async () => {
  mockAuthorized.mockReturnValue(signedIn("internal_user"));
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  renderWithProviders(<AddModelPanel />);

  expect(await screen.findByText("Team Selection Required")).toBeInTheDocument();
  expect(screen.queryByText("Provider")).not.toBeInTheDocument();
  await user.click(screen.getByTestId("add-model-btn"));
  expect(await screen.findByText("Please select a team to continue")).toBeInTheDocument();
  expect(requests.some((request) => request.path === "/model/new")).toBe(false);

  await pickTeam(user);
  await screen.findByText("Provider");
  expect(screen.queryByRole("switch", { name: "Team-BYOK Model" })).not.toBeInTheDocument();
  await fillAndSubmit(user);

  expect(requests.find((request) => request.path === "/model/new")?.body).toEqual({
    model_name: "gpt-4o",
    litellm_params: { custom_llm_provider: "openai", model: "gpt-4o" },
    model_info: { team_id: "core" },
  });
});

it("clears the selected team when a proxy admin switches back to a global model", async () => {
  mockAuthorized.mockReturnValue(signedIn("proxy_admin"));
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  renderWithProviders(<AddModelPanel />);
  const teamOnly = await screen.findByRole("switch", { name: "Team-BYOK Model" });
  await user.click(teamOnly);
  await pickTeam(user);
  await user.click(teamOnly);
  expect(screen.queryByTestId("team-dropdown")).not.toBeInTheDocument();
  await fillAndSubmit(user);

  expect(requests.find((request) => request.path === "/model/new")?.body).toEqual({
    model_name: "gpt-4o",
    litellm_params: { custom_llm_provider: "openai", model: "gpt-4o" },
    model_info: {},
  });
});
