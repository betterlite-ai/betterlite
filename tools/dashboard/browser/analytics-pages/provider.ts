import { once } from "events";
import { createServer, type Server, type ServerResponse } from "http";
import { text } from "stream/consumers";
import { dashboard } from "../shared/environment";
import { listField, member, textField } from "../admin-pages/flows";

// One chat completion the gateway sent to the mock: whether it streamed, how many tools it offered and its roles.
export interface ProviderCall {
  readonly path: string;
  readonly stream: boolean;
  readonly tools: number;
  readonly roles: string[];
}

const MODEL = "gpt-4o-mini";
const CREATED = 1768435200;
// The streamed answer after the tool result, in two chunks.
export const ANSWER = ["u-two spent the most: ", "$9.00 of the $13.00 total."];

// The first, tool-offering completion asks for get_usage_data over B9742's window, as OpenAI sends a tool call.
const TOOL_CALL = {
  id: "chatcmpl-usage-tool",
  object: "chat.completion",
  created: CREATED,
  model: MODEL,
  choices: [
    {
      index: 0,
      finish_reason: "tool_calls",
      message: {
        role: "assistant",
        content: null,
        tool_calls: [
          {
            id: "call-usage-1",
            type: "function",
            function: { name: "get_usage_data", arguments: '{"start_date":"2026-01-14","end_date":"2026-01-16"}' },
          },
        ],
      },
    },
  ],
  usage: { prompt_tokens: 120, completion_tokens: 18, total_tokens: 138 },
};

const chunk = (delta: Record<string, string>, finishReason: string | null): string =>
  `data: ${JSON.stringify({
    id: "chatcmpl-usage-answer",
    object: "chat.completion.chunk",
    created: CREATED,
    model: MODEL,
    choices: [{ index: 0, delta, finish_reason: finishReason }],
  })}\n\n`;

const answer = (call: ProviderCall, response: ServerResponse): void => {
  if (call.path !== "/v1/chat/completions") {
    response.writeHead(404, { "content-type": "application/json" });
    response.end(JSON.stringify({ error: { message: `no mock for ${call.path}` } }));
    return;
  }
  if (!call.stream) {
    response.writeHead(200, { "content-type": "application/json" });
    response.end(JSON.stringify(TOOL_CALL));
    return;
  }
  response.writeHead(200, { "content-type": "text/event-stream" });
  response.write(chunk({ role: "assistant", content: ANSWER[0] ?? "" }, null));
  response.write(chunk({ content: ANSWER[1] ?? "" }, null));
  response.write(chunk({}, "stop"));
  response.end("data: [DONE]\n\n");
};

// Listens on the port dashboard_analytics_pages.rs gave the gateway as OPENAI_API_BASE and records every call.
export const startProvider = async (calls: ProviderCall[]): Promise<Server> => {
  if (dashboard.providerPort === null) {
    throw new Error("DASHBOARD_PROVIDER_PORT is not set: run this spec through dashboard_analytics_pages.rs");
  }
  const server = createServer((request, response) => {
    void text(request).then((raw) => {
      const body: unknown = JSON.parse(raw);
      const tools = member(body, "tools");
      const call = {
        path: new URL(request.url ?? "/", "http://provider.invalid").pathname,
        stream: member(body, "stream") === true,
        tools: Array.isArray(tools) ? tools.length : 0,
        roles: listField(body, "messages").map((message) => textField(message, "role")),
      };
      calls.push(call);
      answer(call, response);
    });
  });
  server.listen(Number(dashboard.providerPort), "127.0.0.1");
  await once(server, "listening");
  return server;
};
