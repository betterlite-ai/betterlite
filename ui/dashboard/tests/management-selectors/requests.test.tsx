import { useBudgetOptions } from "@/app/(dashboard)/hooks/budgets/useBudgetOptions";
import { fetchAvailableModels, fetchAvailableModelsForTeam } from "@/components/llm_calls/fetch_models";
import {
  getGuardrailsList,
  getUiSettings,
  modelAvailableCall,
  setGlobalLitellmHeaderName,
  tagListCall,
} from "@/components/networking";
import { QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { renderHook, testQueryClient, waitFor } from "../test-utils";

const token = "sk-session";
const session = { "X-Session": "Bearer sk-session" };
const json = { "Content-Type": "application/json", ...session };
const calls: { path: string; method?: string; headers?: HeadersInit }[] = [];
const answers = new Map<string, Response>();
const reply = (data: unknown, status = 200) =>
  new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });
const listing = (ids: string[]) => ({
  data: ids.map((id) => ({ id, object: "model", created: 1677610602, owned_by: "openai" })),
  object: "list",
});
const guardrail = {
  guardrail_id: "global-tools-1",
  guardrail_name: "global-tools",
  litellm_params: { guardrail: "tool_policy", mode: "pre_call", default_on: true },
  guardrail_info: { description: "Runs on every request" },
};
const reasoning = {
  model_group: "oracle-reasoning",
  mode: "chat",
  supports_reasoning: true,
  supported_reasoning_efforts: ["medium"],
};
const chat = { model_group: "oracle-chat", mode: "chat", supports_reasoning: false, supports_fast_mode: false };

beforeEach(() => {
  calls.length = 0;
  answers.clear();
  testQueryClient.clear();
  setGlobalLitellmHeaderName("X-Session");
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit = {}) => {
      const { pathname, search } = new URL(url, window.location.origin);
      calls.push({ path: pathname + search, method: init.method, headers: init.headers });
      return answers.get(pathname) ?? reply(listing(["beta-group"]));
    }),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
  setGlobalLitellmHeaderName();
});

const wrapper = ({ children }: React.PropsWithChildren) => (
  <QueryClientProvider client={testQueryClient}>{children}</QueryClientProvider>
);

it("always asks /models for access groups and adds only the flags each picker sets", async () => {
  await modelAvailableCall(token, "ann", "Admin");
  await modelAvailableCall(token, "ann", "Admin", true, null, true);
  await modelAvailableCall(token, "ann", "Admin", true, "core");
  await modelAvailableCall(token, "ann", "Admin", true, null, true, false, "expand");
  await modelAvailableCall(token, "ann", "Admin", false, null, false, true);
  const paths = [
    "/models?include_model_access_groups=True",
    "/models?include_model_access_groups=True&return_wildcard_routes=True",
    "/models?include_model_access_groups=True&return_wildcard_routes=True&team_id=core",
    "/models?include_model_access_groups=True&return_wildcard_routes=True&scope=expand",
    "/models?include_model_access_groups=True&only_model_access_groups=True",
  ];
  expect(calls).toEqual(paths.map((path) => ({ path, method: "GET", headers: json })));
});

it("reads the v2 guardrail list and falls back to v1 only when v2 fails", async () => {
  const loaded = { ...guardrail, guardrail_definition_location: "config" };
  answers.set("/v2/guardrails/list", reply({ guardrails: [loaded] }));
  const v2 = await getGuardrailsList(token);
  expect(v2.guardrails[0]).toMatchObject({ guardrail_name: "global-tools", litellm_params: { default_on: true } });
  expect(calls.map((call) => call.path)).toEqual(["/v2/guardrails/list"]);

  calls.length = 0;
  answers.set("/v2/guardrails/list", reply({ detail: "Not Found" }, 404));
  answers.set("/guardrails/list", reply({ guardrails: [guardrail] }));
  const v1 = await getGuardrailsList(token);
  expect(v1.guardrails[0].guardrail_info).toEqual({ description: "Runs on every request" });
  expect(calls).toEqual([
    { path: "/v2/guardrails/list", method: "GET", headers: json },
    { path: "/guardrails/list", method: "GET", headers: json },
  ]);
});

it("turns the model group rows into fallback options and the team listing into sorted names", async () => {
  answers.set("/model_group/info", reply({ data: [reasoning, chat] }));
  expect(await fetchAvailableModels(token)).toEqual([{ model_group: "oracle-chat", mode: "chat" }, reasoning]);

  answers.set("/models", reply(listing(["gamma", "beta-group", "all-proxy-models", "alpha"])));
  const team = await fetchAvailableModelsForTeam(token, "core");
  expect(team).toEqual([{ model_group: "alpha" }, { model_group: "beta-group" }, { model_group: "gamma" }]);
  const paths = ["/model_group/info", "/models?include_model_access_groups=True&team_id=core"];
  expect(calls.map((call) => call.path)).toEqual(paths);
});

it("keeps the bare budget and tag arrays the selectors read", async () => {
  const budgets = [
    { budget_id: "monthly-cap", max_budget: 10.5, budget_duration: "30d", tpm_limit: 1000, rpm_limit: 10 },
    { budget_id: "rate-only", max_budget: null, budget_duration: null, tpm_limit: 200, rpm_limit: null },
  ];
  answers.set("/budget/list", reply(budgets));
  const { result } = renderHook(() => useBudgetOptions(token), { wrapper });
  await waitFor(() => expect(result.current.data).toEqual(budgets));

  const tags = [{ name: "billing", description: "Routes billing traffic", models: [] }];
  answers.set("/tag/list", reply(tags));
  expect(await tagListCall(token)).toEqual(tags);
  expect(calls).toEqual([
    { path: "/budget/list", method: "GET", headers: json },
    { path: "/tag/list", method: "GET", headers: session },
  ]);
});

it("reads the public UI settings without a session header", async () => {
  const values = { apply_user_budget_to_team_keys: false, enable_projects_ui: false, disable_custom_api_keys: false };
  answers.set("/get/ui_settings", reply({ values }));
  expect(await getUiSettings()).toEqual({ values });
  expect(calls).toEqual([{ path: "/get/ui_settings", method: "GET", headers: undefined }]);
});
