import { StartForm } from "@/app/(dashboard)/cost-optimization/_components/ShadowEvalStartForm";
import {
  shadowEvalListPollMs,
  shadowEvalPollMs,
  type ShadowEvalJob,
} from "@/app/(dashboard)/cost-optimization/_components/useShadowEval";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it, vi } from "vitest";
import { renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";
import { jsonReply, stubFetch, type SentRequest } from "./costFetch";

const session = vi.hoisted(() => ({
  current: { accessToken: "sk-cost-admin", userId: "cost-admin", userRole: "Admin" },
}));
vi.mock("@/app/(dashboard)/hooks/useAuthorized", () => ({ default: () => session.current }));

const KEY_FLAGS = "return_full_object=true&include_team_keys=true&include_created_by_keys=true&substring_matching=true";
const MODELS_PAGE_ONE = "/v2/model/info?include_team_models=true&page=1&size=1000";
const MODELS_PAGE_TWO = "/v2/model/info?include_team_models=true&page=2&size=1000";
const ROUTER = {
  model_name: "cost-router",
  litellm_params: { model: "auto_router/complexity_router" },
  model_info: { id: "id-router", mode: "chat", db_model: false },
};
const PLAIN = {
  model_name: "cost-gpt",
  litellm_params: { model: "openai/cost-gpt" },
  model_info: { id: "id-gpt", mode: "chat" },
};

// The model catalog spans two pages of 1000, so the form has to follow total_pages.
const reply = ({ path }: SentRequest) => {
  if (path === MODELS_PAGE_ONE) return jsonReply({ data: [ROUTER], total_count: 2, current_page: 1, total_pages: 2 });
  if (path === MODELS_PAGE_TWO) return jsonReply({ data: [PLAIN], total_count: 2, current_page: 2, total_pages: 2 });
  if (path.startsWith("/key/list")) return jsonReply({ keys: [], total_count: 0, current_page: 1, total_pages: 1 });
  if (path.startsWith("/user/list")) return jsonReply({ users: [], total: 0, page: 1, page_size: 50, total_pages: 1 });
  return jsonReply({ teams: [], total: 0, page: 1, page_size: 20, total_pages: 1 });
};

const paths = (sent: SentRequest[]) => sent.map(({ path }) => path).toSorted();

afterEach(() => {
  testQueryClient.clear();
  vi.unstubAllGlobals();
});

it("shadowFormsAndPolling: an admin's form reads every model page, keys without expand, users and teams", async () => {
  const sent = stubFetch(reply);
  renderWithProviders(<StartForm />);

  await waitFor(() => expect(sent).toHaveLength(5));
  expect(paths(sent)).toEqual(
    [
      MODELS_PAGE_ONE,
      MODELS_PAGE_TWO,
      `/key/list?page=1&size=50&${KEY_FLAGS}`,
      "/user/list?page=1&page_size=50",
      "/v2/team/list?page=1&page_size=20",
    ].toSorted(),
  );
  expect(sent[0].headers).toEqual({ Authorization: "Bearer sk-cost-admin", "Content-Type": "application/json" });
});

it("shadowFormsAndPolling: the key, user and team searches send key_alias, user_email and team_alias", async () => {
  const user = userEvent.setup();
  const sent = stubFetch(reply);
  renderWithProviders(<StartForm />);
  await waitFor(() => expect(sent).toHaveLength(5));

  // Closing a picker resets its debounced search, so each search lands before the next picker opens.
  await user.type(screen.getByPlaceholderText("Search keys by alias"), "prod key");
  await waitFor(() => expect(paths(sent)).toContain(`/key/list?key_alias=prod+key&page=1&size=50&${KEY_FLAGS}`), {
    timeout: 3000,
  });
  await user.type(screen.getByPlaceholderText("Search users by email"), "ui-user");
  await waitFor(() => expect(paths(sent)).toContain("/user/list?page=1&page_size=50&user_email=ui-user"), {
    timeout: 3000,
  });
  await user.type(screen.getByPlaceholderText("Search teams by alias"), "Team UI");
  await waitFor(() => expect(paths(sent)).toContain("/v2/team/list?team_alias=Team+UI&page=1&page_size=20"), {
    timeout: 3000,
  });
});

it("shadowFormsAndPolling: a non-admin's team search is scoped to its own user id and lists no users", async () => {
  session.current = { accessToken: "sk-cost-user", userId: "ui-user", userRole: "Internal User" };
  const sent = stubFetch(reply);
  renderWithProviders(<StartForm />);

  await waitFor(() => expect(sent).toHaveLength(4));
  expect(paths(sent)).toEqual(
    [
      MODELS_PAGE_ONE,
      MODELS_PAGE_TWO,
      `/key/list?page=1&size=50&${KEY_FLAGS}`,
      "/v2/team/list?user_id=ui-user&page=1&page_size=20",
    ].toSorted(),
  );
});

it("shadowFormsAndPolling: running and unread jobs poll every 15 seconds and finished ones stop", () => {
  const jobs = (...statuses: ShadowEvalJob["status"][]) => statuses.map((status) => ({ status }) as ShadowEvalJob);
  expect(shadowEvalPollMs("running")).toBe(15_000);
  expect(shadowEvalPollMs(undefined)).toBe(15_000);
  expect(shadowEvalPollMs("completed")).toBe(false);
  expect(shadowEvalPollMs("stopped")).toBe(false);
  expect(shadowEvalListPollMs(jobs("completed", "running"))).toBe(15_000);
  expect(shadowEvalListPollMs(jobs("completed", "stopped"))).toBe(false);
  expect(shadowEvalListPollMs(undefined)).toBe(false);
});
