import type { Server, ServerResponse } from "http";
import { MOCK_CREATED, MOCK_MODEL, answerJson, serveProvider, streamParts } from "../shared/provider";
import { listField, member, textField } from "../admin-pages/flows";

// One chat completion the gateway sent to the mock: whether it streamed, how many tools it offered and its roles.
export interface ProviderCall {
  readonly path: string;
  readonly stream: boolean;
  readonly tools: number;
  readonly roles: string[];
}

// The streamed answer after the tool result, in two chunks.
export const ANSWER = ["u-two spent the most: ", "$9.00 of the $13.00 total."];

// The first, tool-offering completion asks for get_usage_data over B9742's window, as OpenAI sends a tool call.
const TOOL_CALL = {
  id: "chatcmpl-usage-tool",
  object: "chat.completion",
  created: MOCK_CREATED,
  model: MOCK_MODEL,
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

const answer = (call: ProviderCall, response: ServerResponse): void => {
  if (call.stream) {
    streamParts(response, "chatcmpl-usage-answer", ANSWER);
    return;
  }
  answerJson(response, TOOL_CALL);
};

// Records every call the usage chat sends the shared mock and answers it as OpenAI would.
export const startProvider = (calls: ProviderCall[]): Promise<Server> =>
  serveProvider(({ path, body }, response) => {
    const tools = member(body, "tools");
    const call = {
      path,
      stream: member(body, "stream") === true,
      tools: Array.isArray(tools) ? tools.length : 0,
      roles: listField(body, "messages").map((message) => textField(message, "role")),
    };
    calls.push(call);
    answer(call, response);
  });
