import { readdir, readFile } from "node:fs/promises";
import type * as vscode from "vscode";
import { afterEach, describe, expect, it } from "vitest";
import { parse as parseYaml } from "yaml";
import { createGatewayClient, summarizeErrorBody, type GatewayConfig } from "../src/gateway";
import { buildChatCompletionParams, type ChatRequestInput } from "../src/messages";
import type { ModelGroupInfo } from "../src/models";
import { responseParts, type ResponsePart } from "../src/stream";
import { serverSentEvents, startLocalGateway, type LocalGateway, type RecordedRequest, type ReplyHandler } from "./local-gateway";

const USER = 1 as vscode.LanguageModelChatMessageRole;
const ASSISTANT = 2 as vscode.LanguageModelChatMessageRole;
const SYSTEM = 3 as vscode.LanguageModelChatMessageRole;

const message = (role: vscode.LanguageModelChatMessageRole, content: readonly unknown[]): vscode.LanguageModelChatRequestMessage => ({
  role,
  content,
  name: undefined,
});

const text = (value: string): unknown => ({ value });
const toolCall = (callId: string, name: string, input: object): unknown => ({ callId, name, input });
const toolResult = (callId: string, content: readonly unknown[]): unknown => ({ callId, content });

const READ_FILE_TOOL: vscode.LanguageModelChatTool = {
  name: "read_file",
  description: "Read a file from the workspace",
  inputSchema: {
    type: "object",
    properties: { path: { type: "string" } },
    required: ["path"],
  },
};

const chatInput = (overrides: Partial<ChatRequestInput> = {}): ChatRequestInput => ({
  model: "oracle-model",
  messages: [message(USER, [text("Say hello.")])],
  tools: [],
  requireToolCall: false,
  reasoningEffort: undefined,
  modelOptions: {},
  ...overrides,
});

const CHAT_INPUTS = new Map<string, ChatRequestInput>([
  ["chat-stream-text", chatInput()],
  ["chat-stream-length", chatInput({ messages: [message(USER, [text("Write a long story.")])] })],
  ["chat-stream-effort", chatInput({ reasoningEffort: "high" })],
  [
    "chat-stream-tool-call",
    chatInput({ messages: [message(USER, [text("Read a.ts.")])], tools: [READ_FILE_TOOL], requireToolCall: true }),
  ],
  [
    "chat-stream-tool-round",
    chatInput({
      messages: [
        message(SYSTEM, [text("You are a helpful assistant.")]),
        message(USER, [text("Read a.ts.")]),
        message(ASSISTANT, [toolCall("call_oracle_1", "read_file", { path: "a.ts" })]),
        message(USER, [toolResult("call_oracle_1", [text("export const a = 1;")]), text("Thanks!")]),
      ],
    }),
  ],
  ["chat-bad-key", chatInput()],
]);

const EXPECTED_PARTS = new Map<string, readonly ResponsePart[]>([
  ["chat-stream-text", [{ kind: "text", value: "Hello!" }]],
  ["chat-stream-length", [{ kind: "text", value: "Hello!" }, { kind: "truncated" }]],
  ["chat-stream-effort", [{ kind: "text", value: "Hello!" }]],
  ["chat-stream-tool-call", [{ kind: "tool_call", callId: "call_oracle_1", name: "read_file", input: { path: "a.ts" } }]],
  ["chat-stream-tool-round", [{ kind: "text", value: "Hello!" }]],
]);

const BAD_KEY_MESSAGE = "LiteLLM Virtual Key expected. Received=exam****-key, expected to start with 'sk-'.";
const BAD_KEY_BODY = JSON.stringify({ error: { message: BAD_KEY_MESSAGE, type: "auth_error", param: "None", code: "401" } });

const FIXTURE_CASES: ReadonlySet<string> = new Set(["model-group-info", "model-group-info-efforts"]);

const PROXY_FIELDS: readonly string[] = [
  "model_group",
  "providers",
  "max_input_tokens",
  "max_output_tokens",
  "input_cost_per_token",
  "output_cost_per_token",
  "input_cost_per_pixel",
  "mode",
  "tpm",
  "rpm",
  "itpm",
  "otpm",
  "supports_parallel_function_calling",
  "supports_vision",
  "supports_web_search",
  "supports_url_context",
  "supports_reasoning",
  "supports_function_calling",
  "supports_fast_mode",
  "supported_reasoning_efforts",
  "supported_openai_params",
  "configurable_clientside_auth_params",
  "is_public_model_group",
  "health_status",
  "health_response_time",
  "health_checked_at",
];

const FIXTURE_GROUPS = new Map<string, readonly ModelGroupInfo[]>([
  [
    "model-group-info",
    [
      {
        modelGroup: "oracle-chat",
        providers: ["openai"],
        mode: "chat",
        maxInputTokens: 128000,
        maxOutputTokens: 16384,
        inputCostPerToken: 2.5e-6,
        outputCostPerToken: 1e-5,
        supportsVision: true,
        supportsFunctionCalling: true,
        supportedReasoningEfforts: [],
      },
      {
        modelGroup: "oracle-embed",
        providers: ["openai"],
        mode: "embedding",
        maxInputTokens: undefined,
        maxOutputTokens: undefined,
        inputCostPerToken: undefined,
        outputCostPerToken: undefined,
        supportsVision: false,
        supportsFunctionCalling: false,
        supportedReasoningEfforts: [],
      },
    ],
  ],
  [
    "model-group-info-efforts",
    [
      {
        modelGroup: "oracle-reasoning",
        providers: ["openai"],
        mode: "chat",
        maxInputTokens: undefined,
        maxOutputTokens: undefined,
        inputCostPerToken: undefined,
        outputCostPerToken: undefined,
        supportsVision: false,
        supportsFunctionCalling: false,
        supportedReasoningEfforts: ["low", "medium", "high"],
      },
    ],
  ],
]);

interface CaseRequest {
  readonly method: string;
  readonly path: string;
  readonly headers: { readonly [name: string]: string };
  readonly body: unknown;
}

interface CaseFile {
  readonly id: string;
  readonly name: string;
  readonly request: CaseRequest;
  readonly upstreamEvents: readonly string[];
}

const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null;

const asString = (value: unknown, where: string): string => {
  if (typeof value !== "string") {
    throw new Error(`${where} is not a string`);
  }
  return value;
};

const asRecord = (value: unknown, where: string): Record<string, unknown> => {
  if (!isRecord(value)) {
    throw new Error(`${where} is not an object`);
  }
  return value;
};

const headersOf = (value: unknown, where: string): { readonly [name: string]: string } => {
  const record = asRecord(value, where);
  return Object.fromEntries(Object.entries(record).map(([name, header]) => [name, asString(header, `${where}.${name}`)]));
};

const eventsOf = (value: unknown, where: string): readonly string[] => {
  if (value === undefined || value === null) {
    return [];
  }
  if (!Array.isArray(value)) {
    throw new Error(`${where} is not a list`);
  }
  return value.map((event, index) => asString(event, `${where}[${index}]`));
};

const upstreamEventsOf = (value: unknown, where: string): readonly string[] => {
  if (value === undefined || value === null) {
    return [];
  }
  if (!Array.isArray(value)) {
    throw new Error(`${where} is not a list`);
  }
  return value.flatMap((answer, index) => eventsOf(asRecord(answer, `${where}[${index}]`).events, `${where}[${index}].events`));
};

const parseCaseFile = (fileName: string, contents: string): CaseFile => {
  const document: unknown = parseYaml(contents);
  const parsed = asRecord(document, fileName);
  const request = asRecord(parsed.request, `${fileName}.request`);
  return {
    id: fileName.replace(/\.yaml$/, ""),
    name: asString(parsed.name, `${fileName}.name`),
    request: {
      method: asString(request.method, `${fileName}.request.method`),
      path: asString(request.path, `${fileName}.request.path`),
      headers: headersOf(request.headers, `${fileName}.request.headers`),
      body: request.body,
    },
    upstreamEvents: upstreamEventsOf(parsed.upstream, `${fileName}.upstream`),
  };
};

const CASES_URL = new URL("../../../tools/oracle/cases/vscode/", import.meta.url);

const readCases = async (): Promise<readonly CaseFile[]> => {
  const names = (await readdir(CASES_URL)).filter((name) => name.endsWith(".yaml")).sort();
  const parsed: CaseFile[] = [];
  for (const name of names) {
    parsed.push(parseCaseFile(name, await readFile(new URL(name, CASES_URL), "utf8")));
  }
  return parsed;
};

const cases = await readCases();

const gateways: LocalGateway[] = [];

const startGateway = async (handler: ReplyHandler): Promise<LocalGateway> => {
  const gateway = await startLocalGateway(handler);
  gateways.push(gateway);
  return gateway;
};

afterEach(() => {
  gateways.splice(0).forEach((gateway) => gateway.close());
});

const apiKeyOf = (caseFile: CaseFile): string => {
  const authorization = caseFile.request.headers.authorization;
  const prefix = "Bearer ";
  if (authorization === undefined || !authorization.startsWith(prefix)) {
    throw new Error(`${caseFile.id} has no Bearer authorization`);
  }
  return authorization.slice(prefix.length);
};

const configFor = (caseFile: CaseFile, baseUrl: string): GatewayConfig => ({ baseUrl, apiKey: apiKeyOf(caseFile) });

const expectRecordedRequest = (caseFile: CaseFile, gateway: LocalGateway): RecordedRequest => {
  expect(gateway.requests).toHaveLength(1);
  const [recorded] = gateway.requests;
  if (recorded === undefined) {
    throw new Error(`${caseFile.id} sent no request`);
  }
  expect(recorded.method).toBe(caseFile.request.method);
  expect(recorded.url).toBe(caseFile.request.path);
  expect(recorded.authorization).toBe(caseFile.request.headers.authorization);
  expect(recorded.userAgent).toBe(caseFile.request.headers["user-agent"]);
  return recorded;
};

const runFixtureCase = async (caseFile: CaseFile): Promise<void> => {
  const fixtureText = await readFile(new URL(`./fixtures/${caseFile.id}.json`, import.meta.url), "utf8");
  const fixture: unknown = JSON.parse(fixtureText);
  const rows = asRecord(fixture, caseFile.id).data;
  if (!Array.isArray(rows) || rows.length === 0) {
    throw new Error(`${caseFile.id} fixture has no rows`);
  }
  for (const [index, row] of rows.entries()) {
    expect(Object.keys(asRecord(row, `${caseFile.id}.data[${index}]`)).sort()).toEqual([...PROXY_FIELDS].sort());
  }
  const expectedGroups = FIXTURE_GROUPS.get(caseFile.id);
  if (expectedGroups === undefined) {
    throw new Error(`no expected groups for ${caseFile.id}`);
  }
  const gateway = await startGateway((_request, response) => {
    response.writeHead(200, { "content-type": "application/json" });
    response.end(fixtureText);
  });
  const result = await createGatewayClient().listModelGroups(configFor(caseFile, gateway.url), new AbortController().signal);
  expectRecordedRequest(caseFile, gateway);
  expect(result).toEqual({ kind: "ok", groups: expectedGroups });
};

const runDiscoveryBadKeyCase = async (caseFile: CaseFile): Promise<void> => {
  const gateway = await startGateway((_request, response) => {
    response.writeHead(401, { "content-type": "application/json" });
    response.end(BAD_KEY_BODY);
  });
  const result = await createGatewayClient().listModelGroups(configFor(caseFile, gateway.url), new AbortController().signal);
  expectRecordedRequest(caseFile, gateway);
  expect(result).toEqual({ kind: "http_error", status: 401, body: BAD_KEY_BODY });
  expect(summarizeErrorBody(BAD_KEY_BODY)).toBe(BAD_KEY_MESSAGE);
};

const runChatCase = async (caseFile: CaseFile): Promise<void> => {
  const input = CHAT_INPUTS.get(caseFile.id);
  if (input === undefined) {
    throw new Error(`no chat input for ${caseFile.id}`);
  }
  const rejects = caseFile.id === "chat-bad-key";
  const gateway = await startGateway((_request, response) => {
    if (rejects) {
      response.writeHead(401, { "content-type": "application/json" });
      response.end(BAD_KEY_BODY);
      return;
    }
    serverSentEvents(response, caseFile.upstreamEvents);
  });
  const client = createGatewayClient();
  const params = buildChatCompletionParams(input);
  const signal = new AbortController().signal;
  if (rejects) {
    await expect(client.streamChatCompletion(configFor(caseFile, gateway.url), params, signal)).rejects.toThrow(BAD_KEY_MESSAGE);
  } else {
    const chunks = await client.streamChatCompletion(configFor(caseFile, gateway.url), params, signal);
    const parts: ResponsePart[] = [];
    for await (const part of responseParts(chunks)) {
      parts.push(part);
    }
    expect(parts).toEqual(EXPECTED_PARTS.get(caseFile.id));
  }
  const recorded = expectRecordedRequest(caseFile, gateway);
  const recordedBody: unknown = JSON.parse(recorded.body);
  expect(recordedBody).toEqual(caseFile.request.body);
};

const runCase = async (caseFile: CaseFile): Promise<void> => {
  if (CHAT_INPUTS.has(caseFile.id)) {
    await runChatCase(caseFile);
    return;
  }
  if (FIXTURE_CASES.has(caseFile.id)) {
    await runFixtureCase(caseFile);
    return;
  }
  if (caseFile.id === "model-group-info-bad-key") {
    await runDiscoveryBadKeyCase(caseFile);
    return;
  }
  throw new Error(`no contract check for ${caseFile.id}`);
};

describe("VS Code extension contract", () => {
  it("covers at least the nine oracle cases", () => {
    expect(cases.length).toBeGreaterThanOrEqual(9);
  });

  for (const caseFile of cases) {
    describe(caseFile.id, () => {
      it(`${caseFile.name} goes over the wire as the extension sends it`, async () => {
        await runCase(caseFile);
      });
    });
  }
});
