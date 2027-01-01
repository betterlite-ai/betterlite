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

it("keeps zero input cost and converts both explicit cache prices", async () => {
  await handleAddModelSubmit(
    {
      model_mappings: [{ public_name: "cached", litellm_model: "gpt-4o" }],
      custom_pricing: true,
      pricing_model: "per_token",
      input_cost_per_token: "0",
      cache_read_input_token_cost: "1",
      cache_creation_input_token_cost: "3",
    },
    "sk-session",
    { resetFields: vi.fn() },
  );
  expect(requests[0].body).toEqual({
    model_name: "cached",
    litellm_params: {
      model: "gpt-4o",
      input_cost_per_token: 0,
      cache_read_input_token_cost: 0.000001,
      cache_creation_input_token_cost: 0.000003,
    },
    model_info: {},
  });
});

it("keeps per-second prices in seconds and omits unset token costs", async () => {
  await handleAddModelSubmit(
    {
      model_mappings: [{ public_name: "timed", litellm_model: "gpt-4o" }],
      custom_pricing: true,
      pricing_model: "per_second",
      input_cost_per_second: "0.5",
    },
    "sk-session",
    { resetFields: vi.fn() },
  );
  expect(requests[0].body).toEqual({
    model_name: "timed",
    litellm_params: { model: "gpt-4o", input_cost_per_second: 0.5 },
    model_info: {},
  });
});

it("sends the team PTU count and rate as numbers and its window as UTC", async () => {
  await handleAddModelSubmit(
    {
      model_mappings: [{ public_name: "reserved", litellm_model: "gpt-4o" }],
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
    litellm_params: { model: "gpt-4o" },
    model_info: {
      team_id: "research",
      ptu_count: 2,
      cost_per_ptu_per_hour: 3.5,
      ptu_effective_from: "2026-01-03T08:30:00.000Z",
      ptu_effective_to: "2026-02-01T10:15:00.000Z",
    },
  });
});

it.each(["litellm_extra_params", "model_info_params"])("stops on malformed %s", async (field) => {
  const resetFields = vi.fn();
  const callback = vi.fn();
  await handleAddModelSubmit(
    { model_mappings: [{ public_name: "mini", litellm_model: "gpt-4o-mini" }], [field]: "{" },
    "sk-session",
    { resetFields },
    callback,
  );
  expect(requests).toHaveLength(0);
  expect(callback).not.toHaveBeenCalled();
  expect(resetFields).not.toHaveBeenCalled();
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

it("leaves an empty deployment list untouched", async () => {
  const resetFields = vi.fn();
  const callback = vi.fn();
  await handleAddModelSubmit({ model_mappings: [] }, "sk-session", { resetFields }, callback);
  expect(requests).toHaveLength(0);
  expect(callback).not.toHaveBeenCalled();
  expect(resetFields).not.toHaveBeenCalled();
});

it("stops at a rejected mapping without clearing the form", async () => {
  const resetFields = vi.fn();
  const callback = vi.fn();
  vi.mocked(globalThis.fetch).mockResolvedValueOnce(new Response("forbidden", { status: 403 }));
  await handleAddModelSubmit(
    {
      model_mappings: [
        { public_name: "first", litellm_model: "gpt-4o" },
        { public_name: "second", litellm_model: "gpt-4o-mini" },
      ],
      team_id: "finance",
    },
    "sk-session",
    { resetFields },
    callback,
  );
  expect(globalThis.fetch).toHaveBeenCalledOnce();
  expect(callback).not.toHaveBeenCalled();
  expect(resetFields).not.toHaveBeenCalled();
});
