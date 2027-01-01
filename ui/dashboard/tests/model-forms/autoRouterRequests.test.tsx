import { handleAddAutoRouterSubmit } from "@/components/add_model/handle_add_auto_router_submit";
import { testModelGroupConnection } from "@/components/networking";
import { expect, it, vi } from "vitest";
import { requests } from "./requests";

it("sends classifier parameters only on the chat probe and fixed input on the embedding probe", async () => {
  const params = { reasoning_effort: "low" };
  const chat = await testModelGroupConnection("sk-session", "forms-classifier", "chat", params);
  const embedding = await testModelGroupConnection("sk-session", "forms-embed", "embedding", params);
  expect(chat).toEqual({ status: "success" });
  expect(embedding).toEqual({ status: "success" });
  expect(requests).toEqual([
    {
      method: "POST",
      path: "/v1/chat/completions",
      body: {
        model: "forms-classifier",
        messages: [{ role: "user", content: "test from litellm" }],
        reasoning_effort: "low",
      },
    },
    {
      method: "POST",
      path: "/v1/embeddings",
      body: { model: "forms-embed", input: "test from litellm" },
    },
  ]);
});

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

it("sends the complexity strategy, both default fields, access groups and compression on create", async () => {
  const reset = vi.fn();
  const callback = vi.fn();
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
    callback,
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
  expect(callback).toHaveBeenCalledOnce();
});

it("omits compression and empty access groups on a member's team router", async () => {
  await handleAddAutoRouterSubmit(
    {
      auto_router_name: "research-router",
      model_type: "complexity_router",
      complexity_router_config: config,
      auto_router_default_model: "forms-simple",
      team_id: "research",
      model_access_group: [],
    },
    "sk-session",
    vi.fn(),
  );
  expect(requests).toEqual([
    {
      method: "POST",
      path: "/model/new",
      body: {
        model_name: "research-router",
        litellm_params: {
          model: "auto_router/complexity_router",
          complexity_router_config: config,
          complexity_router_default_model: "forms-simple",
        },
        model_info: { team_id: "research" },
      },
    },
  ]);
});

it("returns a tier probe error to the connection dialog", async () => {
  vi.mocked(globalThis.fetch).mockResolvedValueOnce(new Response("forbidden", { status: 403 }));
  const result = await testModelGroupConnection("sk-session", "forms-simple", "chat");
  expect(result).toEqual({ status: "error", error: expect.any(String) });
});

it("keeps the router draft when the server refuses its creation", async () => {
  const reset = vi.fn();
  const callback = vi.fn();
  vi.mocked(globalThis.fetch).mockResolvedValueOnce(new Response("forbidden", { status: 403 }));
  await handleAddAutoRouterSubmit(
    {
      auto_router_name: "finance-router",
      model_type: "complexity_router",
      complexity_router_config: config,
      auto_router_default_model: "forms-simple",
      team_id: "finance",
    },
    "sk-session",
    reset,
    callback,
  );
  expect(globalThis.fetch).toHaveBeenCalledOnce();
  expect(reset).not.toHaveBeenCalled();
  expect(callback).not.toHaveBeenCalled();
});
