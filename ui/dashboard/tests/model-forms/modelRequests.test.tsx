import { handleAddAutoRouterSubmit } from "@/components/add_model/handle_add_auto_router_submit";
import { handleAddModelSubmit } from "@/components/add_model/handle_add_model_submit";
import ModelConnectionTest from "@/components/add_model/model_connection_test";
import dayjs from "dayjs";
import { expect, it, vi } from "vitest";
import { renderWithProviders, screen } from "../test-utils";
import { requests } from "./requests";

it("posts each mapping separately and resets the form once", async () => {
  const resetFields = vi.fn();
  const callback = vi.fn();
  await handleAddModelSubmit(
    {
      model_mappings: [
        { public_name: "gpt-4o", litellm_model: "gpt-4o" },
        { public_name: "gpt-4o-mini", litellm_model: "gpt-4o-mini" },
      ],
      custom_llm_provider: "OpenAI",
      api_key: "sk-forms-provider",
      base_model: "gpt-4o",
      mode: "chat",
      model_info_params: JSON.stringify({ supported_environments: ["staging"] }),
    },
    "sk-session",
    { resetFields },
    callback,
  );

  expect(requests).toEqual(
    ["gpt-4o", "gpt-4o-mini"].map((model) => ({
      method: "POST",
      path: "/model/new",
      body: {
        model_name: model,
        litellm_params: { model, custom_llm_provider: "openai", api_key: "sk-forms-provider" },
        model_info: { base_model: "gpt-4o", mode: "chat", supported_environments: ["staging"] },
      },
    })),
  );
  expect(callback).toHaveBeenCalledOnce();
  expect(resetFields).toHaveBeenCalledOnce();
});

it("uses the provider wildcard for both names without an explicit mapping", async () => {
  await handleAddModelSubmit(
    { custom_llm_provider: "OpenAI", model: ["all-wildcard"], api_key: "sk-forms-provider", mode: "chat" },
    "sk-session",
    { resetFields: vi.fn() },
  );
  expect(requests).toEqual([
    {
      method: "POST",
      path: "/model/new",
      body: {
        model_name: "openai/*",
        litellm_params: { model: "openai/*", custom_llm_provider: "openai", api_key: "sk-forms-provider" },
        model_info: { mode: "chat" },
      },
    },
  ]);
});

it("defaults cache reads to the converted price and omits blank cache writes", async () => {
  await handleAddModelSubmit(
    {
      model_mappings: [{ public_name: "forms-priced", litellm_model: "forms-priced-upstream" }],
      custom_llm_provider: "OpenAI",
      api_key: "sk-forms-provider",
      litellm_credential_name: null,
      custom_pricing: true,
      pricing_model: "per_token",
      input_cost_per_token: "2.5",
      output_cost_per_token: "10",
      cache_read_input_token_cost: "",
      cache_creation_input_token_cost: "",
      mode: "chat",
      model_access_group: ["beta-group"],
      litellm_extra_params: JSON.stringify({ rpm: 7 }),
      model_info_params: JSON.stringify({ supported_environments: ["staging"] }),
    },
    "sk-session",
    { resetFields: vi.fn() },
  );
  expect(requests).toEqual([
    {
      method: "POST",
      path: "/model/new",
      body: {
        model_name: "forms-priced",
        litellm_params: {
          model: "forms-priced-upstream",
          custom_llm_provider: "openai",
          api_key: "sk-forms-provider",
          input_cost_per_token: 0.0000025,
          output_cost_per_token: 0.00001,
          cache_read_input_token_cost: 0.0000025,
          rpm: 7,
        },
        model_info: { mode: "chat", access_groups: ["beta-group"], supported_environments: ["staging"] },
      },
    },
  ]);
});

it("keeps explicit zero and per-second prices and sends the team PTU window as UTC", async () => {
  await handleAddModelSubmit(
    {
      model_mappings: [{ public_name: "reserved", litellm_model: "gpt-4o" }],
      input_cost_per_token: "0",
      input_cost_per_second: "0.5",
      cache_read_input_token_cost: "1",
      cache_creation_input_token_cost: "3",
      team_id: "research",
      ptu_count: "2",
      cost_per_ptu_per_hour: "3.5",
      ptu_effective_from: dayjs("2026-01-03T08:30:00"),
      ptu_effective_to: dayjs("2026-02-01T10:15:00"),
    },
    "sk-session",
    { resetFields: vi.fn() },
  );
  expect(requests[0].body).toEqual({
    model_name: "reserved",
    litellm_params: {
      model: "gpt-4o",
      input_cost_per_token: 0,
      input_cost_per_second: 0.5,
      cache_read_input_token_cost: 0.000001,
      cache_creation_input_token_cost: 0.000003,
    },
    model_info: {
      team_id: "research",
      ptu_count: 2,
      cost_per_ptu_per_hour: 3.5,
      ptu_effective_from: "2026-01-03T08:30:00.000Z",
      ptu_effective_to: "2026-02-01T10:15:00.000Z",
    },
  });
});

it.each([{ api_key: "sk-inline-forms-key" }, { litellm_credential_name: "forms-openai" }])(
  "tests only the first unsaved deployment with %o",
  async (credential) => {
    const formValues = {
      model_mappings: [
        { public_name: "mini", litellm_model: "gpt-4o-mini" },
        { public_name: "large", litellm_model: "gpt-4o" },
      ],
      custom_llm_provider: "OpenAI",
      mode: "chat",
      model_access_group: ["beta-group"],
      ...credential,
    };
    renderWithProviders(<ModelConnectionTest formValues={formValues} accessToken="sk-session" testMode="chat" />);
    expect(await screen.findByTestId("connection-success-msg")).toBeInTheDocument();
    expect(requests).toEqual([
      {
        method: "POST",
        path: "/health/test_connection",
        body: {
          litellm_params: { model: "gpt-4o-mini", custom_llm_provider: "openai", ...credential },
          model_info: { mode: "chat", access_groups: ["beta-group"] },
          mode: "chat",
        },
      },
    ]);
  },
);

it("sends the complexity strategy, both default fields, access groups and compression on create", async () => {
  const config = {
    tiers: {
      SIMPLE: ["forms-simple"],
      MEDIUM: ["forms-simple"],
      COMPLEX: ["forms-complex"],
      REASONING: ["forms-complex"],
    },
    default_model: "forms-simple",
    classifier_type: "heuristic" as const,
    classification_mode: "every_request" as const,
    session_affinity: false,
    deployment_affinity: true,
    modality_routing: false,
    modality_pin_override: false,
    escalation_keywords: ["LITELLM ESCALATE"],
  };
  const reset = vi.fn();
  await handleAddAutoRouterSubmit(
    {
      auto_router_name: "forms-router",
      model_type: "complexity_router",
      complexity_router_config: config,
      auto_router_default_model: "forms-simple",
      auto_router_routing_compression: "none",
      auto_router_model_compression: "none",
      model_access_group: ["forms-routers"],
    },
    "sk-session",
    reset,
  );
  expect(requests).toEqual([
    {
      method: "POST",
      path: "/model/new",
      body: {
        model_name: "forms-router",
        litellm_params: {
          model: "auto_router/complexity_router",
          complexity_router_config: config,
          complexity_router_default_model: "forms-simple",
          auto_router_routing_compression: "none",
          auto_router_model_compression: "none",
        },
        model_info: { access_groups: ["forms-routers"] },
      },
    },
  ]);
  expect(reset).toHaveBeenCalledOnce();
});
