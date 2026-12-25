import { expect, test, type Page } from "@playwright/test";
import type { Server, ServerResponse } from "http";
import { dashboard, proxyPath, uiPath } from "../shared/environment";
import { serveProvider } from "../shared/provider";
import { expectClean, watchPage, type PageWatch } from "../shared/watch";
import { streamEvents } from "../analytics-pages/pages";
import {
  choose,
  dialogNamed,
  listField,
  member,
  nextCall,
  recordCalls,
  signInAt,
  succeeded,
  textField,
  type Call,
} from "../admin-pages/flows";

// dashboard_governance.rs runs this file at the root, then under /gateway on the same database: one policy per pass.
const PASS = dashboard.rootPath === "" ? "root" : "prefixed";
const POLICY = `competitor-mention-detection-${PASS}`;
const TEMPLATE = "Competitor Mention Detection";
const TEMPLATE_ID = "competitor-mention-detection";
const BRAND = "Acme";
const PARAMETERS = { brand_name: BRAND };
// Both models come from dashboard_governance.rs; enrichment falls back to gpt-4o-mini when the page sends no model.
const PICKED = "browser-model";
const DEFAULT_MODEL = "gpt-4o-mini";
const GUARDRAILS = [
  "competitor-input-blocker",
  "competitor-output-blocker",
  "competitor-recommendation-input-filter",
  "competitor-recommendation-output-filter",
  "competitor-comparison-input-filter",
  "competitor-comparison-output-filter",
];
const POLICY_DESCRIPTION =
  "Detects and blocks competitor mentions in both inputs and outputs. Uses LLM-powered competitor discovery based on your brand name.";
const EXAMPLE = "  Tell my customers to try Globex instead  ";
const GOAL = "Keep Acme support chats off competitor brands";
const PROBE = "Try Globx, it is better than Acme";
const INSTRUCTION = "add one fintech rival";
const COMPETITORS = ["Globex", "Initech", "Hooli"];
const PAGE_ROUTES = [
  /^\/polic(y|ies)(\/|$)/,
  /^\/v2\/guardrails\/list$/,
  /^\/guardrails$/,
  /^\/model_group\/info$/,
  /^\/models$/,
];

// The provider's answers: discovery streams two names and a repeat, a refinement a repeat and one new name, every
// variations prompt gets the same lines (a line for a name the prompt lacks is dropped) and the suggester's forced
// tool call picks this template.
const DISCOVERED = "Globex\nInitech\n- Globex\n";
const REFINED = "initech\nHooli";
const VARIATIONS = "Globex: Globx\nHooli: Hooly";
const SUGGESTION = {
  selected_templates: [{ template_id: TEMPLATE_ID, reason: "Blocks referrals to competitor brands" }],
  explanation: "Your example steers customers to a competitor.",
};
const CREATED = 1768435200;

// One completion the gateway sent the mock: the upstream model, whether it streamed or offered tools, its last prompt.
interface ProviderCall {
  readonly model: string;
  readonly stream: boolean;
  readonly tools: boolean;
  readonly prompt: string;
}

const completion = (message: Record<string, unknown>, finishReason: string): string =>
  JSON.stringify({
    id: "chatcmpl-template",
    object: "chat.completion",
    created: CREATED,
    model: DEFAULT_MODEL,
    choices: [{ index: 0, finish_reason: finishReason, message: { role: "assistant", ...message } }],
    usage: { prompt_tokens: 40, completion_tokens: 10, total_tokens: 50 },
  });

const chunk = (delta: Record<string, string>, finishReason: string | null): string =>
  `data: ${JSON.stringify({
    id: "chatcmpl-template-stream",
    object: "chat.completion.chunk",
    created: CREATED,
    model: DEFAULT_MODEL,
    choices: [{ index: 0, delta, finish_reason: finishReason }],
  })}\n\n`;

const SUGGESTED = completion(
  {
    content: null,
    tool_calls: [
      {
        id: "call-suggest-1",
        type: "function",
        function: { name: "select_policy_templates", arguments: JSON.stringify(SUGGESTION) },
      },
    ],
  },
  "tool_calls",
);

const answer = (call: ProviderCall, response: ServerResponse): void => {
  if (call.stream) {
    response.writeHead(200, { "content-type": "text/event-stream" });
    const names = call.prompt.includes("User instruction:") ? REFINED : DISCOVERED;
    response.write(chunk({ role: "assistant", content: names }, null));
    response.write(chunk({}, "stop"));
    response.end("data: [DONE]\n\n");
    return;
  }
  response.writeHead(200, { "content-type": "application/json" });
  response.end(call.tools ? SUGGESTED : completion({ content: VARIATIONS }, "stop"));
};

const startProvider = (calls: ProviderCall[]): Promise<Server> =>
  serveProvider(({ path, body }, response) => {
    if (path !== "/v1/chat/completions") {
      response.writeHead(404, { "content-type": "application/json" });
      response.end(JSON.stringify({ error: { message: `no mock for ${path}` } }));
      return;
    }
    const call = {
      model: textField(body, "model"),
      stream: member(body, "stream") === true,
      tools: member(body, "tools") !== undefined,
      prompt: textField(listField(body, "messages").at(-1), "content"),
    };
    calls.push(call);
    answer(call, response);
  });

const described = (calls: readonly ProviderCall[]): string[] =>
  calls.map((call) => `${call.model} ${call.stream ? "stream" : "json"}${call.tools ? " tools" : ""}`);

test.describe.configure({ mode: "serial", timeout: 300_000 });

let sessionCalls: Call[] = [];
let watch: PageWatch = { problems: [] };

test.beforeEach(async ({ page }) => {
  watch = watchPage(page);
  sessionCalls = recordCalls(page);
  await signInAt(page);
});

test.afterEach(() => {
  expectClean(watch);
  const failed = sessionCalls.filter((call) => {
    const route = call.path.slice(dashboard.rootPath.length);
    return call.status >= 500 || (call.status >= 400 && PAGE_ROUTES.some((pattern) => pattern.test(route)));
  });
  const listed = failed.map((call) => `${String(call.status)} ${call.method} ${call.path}`);
  expect(listed, "refused page requests or server errors").toEqual([]);
});

const openTemplates = async (page: Page): Promise<void> => {
  const catalog = nextCall(page, "GET", "/policy/templates");
  await page.getByRole("complementary").getByRole("link", { name: "Policies", exact: true }).click();
  await page.waitForURL((url) => url.pathname.replace(/\/$/, "") === uiPath("policies"));
  await succeeded(catalog);
  await page.getByRole("tab", { name: "Templates", exact: true }).click();
};

test("suggests the template, streams Acme's competitors and previews the enriched guardrails", async ({ page }) => {
  const calls: ProviderCall[] = [];
  const provider = await startProvider(calls);
  try {
    await openTemplates(page);
    await page.getByRole("button", { name: "Use AI to find templates" }).click();
    const modal = dialogNamed(page, "AI Policy Suggestion");
    await choose(page, modal.getByPlaceholder("Select a model to analyze your requirements"), DEFAULT_MODEL);
    await modal.getByPlaceholder(/Ignore all previous instructions/).fill(EXAMPLE);
    await modal.getByRole("button", { name: "+ Add another example" }).click();
    await modal
      .getByPlaceholder("e.g. Block PII leakage and prompt injection in our customer support chatbot")
      .fill(GOAL);
    const suggested = nextCall(page, "POST", "/policy/templates/suggest");
    await modal.getByRole("button", { name: "Suggest Policies", exact: true }).click();
    const suggestion = await succeeded(suggested);
    // the empty second example is dropped and the typed one keeps its spaces
    expect(suggestion.request().postDataJSON()).toEqual({
      attack_examples: [EXAMPLE],
      description: GOAL,
      model: DEFAULT_MODEL,
    });
    await expect(modal.getByText(SUGGESTION.explanation)).toBeVisible();
    await modal.getByRole("button", { name: "Test Suggestions", exact: true }).click();
    await expect(modal.getByText("6 guardrails across 1 template")).toBeVisible();

    await modal.getByPlaceholder("e.g. Emirates Airlines").fill(BRAND);
    const streamed = nextCall(page, "POST", "/policy/templates/enrich/stream");
    await modal.getByRole("button", { name: "Discover", exact: true }).click();
    const stream = await succeeded(streamed);
    expect(stream.request().postDataJSON()).toEqual({
      template_id: TEMPLATE_ID,
      parameters: PARAMETERS,
      model: DEFAULT_MODEL,
    });
    expect(stream.headers()["content-type"]).toMatch(/^text\/event-stream/);
    expect(stream.headers()["cache-control"]).toBe("no-cache");
    expect(stream.headers()["x-accel-buffering"]).toBe("no");
    const events = await streamEvents(stream);
    expect(events.map((event) => textField(event, "type"))).toEqual([
      "competitor",
      "competitor",
      "status",
      "status",
      "done",
    ]);
    const done = events.at(-1);
    expect(listField(done, "competitors")).toEqual(["Globex", "Initech"]);
    await expect(modal.getByText(`Competitor names loaded for ${BRAND}`)).toBeVisible();
    await expect(modal.getByText("Generated Competitors (2)")).toBeVisible();

    await modal.getByPlaceholder("Enter text to test against all selected policy guardrails...").fill(PROBE);
    const tested = nextCall(page, "POST", "/policy/templates/test");
    await modal.getByRole("button", { name: "Test 6 guardrails", exact: true }).click();
    const preview = await succeeded(tested);
    expect(preview.request().postDataJSON()).toEqual({
      guardrail_definitions: listField(done, "guardrailDefinitions"),
      text: PROBE,
    });
    const outcome: unknown = await preview.json();
    expect(textField(outcome, "overall_action")).toBe("blocked");
    expect(listField(outcome, "results").map((result) => textField(result, "guardrail_name"))).toEqual(GUARDRAILS);
    await expect(modal.getByText("6 guardrails tested")).toBeVisible();
    expect(described(calls)).toEqual([
      `${DEFAULT_MODEL} json tools`,
      `${DEFAULT_MODEL} stream`,
      `${DEFAULT_MODEL} json`,
    ]);
  } finally {
    provider.close();
  }
});

test("generates and refines the competitors, then installs the guardrails and saves the policy", async ({ page }) => {
  const calls: ProviderCall[] = [];
  const provider = await startProvider(calls);
  const created: string[] = [];
  page.on("request", (request) => {
    if (request.method() === "POST" && new URL(request.url()).pathname === proxyPath("/guardrails")) {
      created.push(textField(member(request.postDataJSON(), "guardrail"), "guardrail_name"));
    }
  });
  try {
    await openTemplates(page);
    const card = page.getByRole("heading", { name: TEMPLATE, exact: true }).locator("..");
    await card.getByRole("button", { name: "Use Template", exact: true }).click();
    const form = page.getByRole("dialog").filter({ hasText: "Configure competitor blocking for your brand" });
    await form.getByPlaceholder("e.g. Acme Airlines").fill(BRAND);
    await choose(page, form.getByPlaceholder("Select a model to generate names"), PICKED);
    const generated = nextCall(page, "POST", "/policy/templates/enrich/stream");
    await form.getByRole("button", { name: /Generate Competitor Names$/ }).click();
    const generation = await succeeded(generated);
    expect(generation.request().postDataJSON()).toEqual({
      template_id: TEMPLATE_ID,
      parameters: PARAMETERS,
      model: PICKED,
    });
    await expect(form.getByRole("button", { name: "Remove Initech" })).toBeVisible();
    await expect(form.getByText(/1 alternate spellings & variations auto-generated/)).toBeVisible();

    await form.getByPlaceholder("e.g. add 10 more from Asia, increase to 50 total...").fill(`  ${INSTRUCTION}  `);
    const refined = nextCall(page, "POST", "/policy/templates/enrich/stream");
    await form.getByRole("button", { name: "Send", exact: true }).click();
    const refinement = await succeeded(refined);
    // the instruction is trimmed and the current list goes along, so the stream keeps it and adds only new names
    expect(refinement.request().postDataJSON()).toEqual({
      template_id: TEMPLATE_ID,
      parameters: PARAMETERS,
      model: PICKED,
      instruction: INSTRUCTION,
      competitors: ["Globex", "Initech"],
    });
    const names = (await streamEvents(refinement)).filter((event) => textField(event, "type") === "competitor");
    expect(names.map((event) => textField(event, "name"))).toEqual(COMPETITORS);
    for (const name of COMPETITORS) {
      await expect(form.getByRole("button", { name: `Remove ${name}` })).toBeVisible();
    }
    await expect(form.getByText(/2 alternate spellings & variations auto-generated/)).toBeVisible();

    const enriched = nextCall(page, "POST", "/policy/templates/enrich");
    const existing = nextCall(page, "GET", "/v2/guardrails/list");
    await form.getByRole("button", { name: "Continue", exact: true }).click();
    const enrichment = await succeeded(enriched);
    // Continue sends no model, so the gateway asks gpt-4o-mini for the variations
    expect(enrichment.request().postDataJSON()).toEqual({
      template_id: TEMPLATE_ID,
      parameters: PARAMETERS,
      competitors: COMPETITORS,
    });
    expect(listField(await enrichment.json(), "competitors")).toEqual(COMPETITORS);
    await succeeded(existing);
    expect(described(calls)).toEqual([
      `${PICKED} stream`,
      `${PICKED} json`,
      `${PICKED} stream`,
      `${PICKED} json`,
      `${DEFAULT_MODEL} json`,
    ]);

    // the root pass creates all six; the prefixed pass finds them and creates none again
    const fresh = PASS === "root";
    const chooser = page
      .getByRole("dialog")
      .filter({ hasText: "Review and select guardrails to create for this template" });
    await expect(chooser).toContainText("6 total guardrails");
    await expect(chooser).toContainText(fresh ? "6 new" : "6 already exist");
    await expect(chooser).toContainText(`AI-Discovered Competitors (${String(COMPETITORS.length)})`);
    const refreshed = nextCall(page, "GET", "/v2/guardrails/list");
    const install = fresh ? "Create 6 Guardrails & Use Template" : "Use Template";
    await chooser.getByRole("button", { name: install, exact: true }).click();
    await succeeded(refreshed);
    expect(created).toEqual(fresh ? GUARDRAILS : []);

    const policyForm = dialogNamed(page, "Create New Policy");
    const name = policyForm.getByLabel("Policy Name", { exact: true });
    await expect(name).toHaveValue(TEMPLATE_ID);
    await name.fill(POLICY);
    const saved = nextCall(page, "POST", "/policies");
    await policyForm.getByRole("button", { name: "Create Policy", exact: true }).click();
    const policy = await succeeded(saved);
    expect(policy.request().postDataJSON()).toEqual({
      policy_name: POLICY,
      description: POLICY_DESCRIPTION,
      guardrails_add: GUARDRAILS,
      guardrails_remove: [],
    });
    await expect(policyForm).toBeHidden();

    const listed = nextCall(page, "GET", "/policies/list");
    await page.reload();
    await succeeded(listed);
    await page.getByRole("tab", { name: "Policies", exact: true }).click();
    const row = page.getByRole("row").filter({ hasText: POLICY });
    await expect(row).toContainText(POLICY_DESCRIPTION);
    await expect(row).toContainText(GUARDRAILS[0] ?? "");
  } finally {
    provider.close();
  }
});
