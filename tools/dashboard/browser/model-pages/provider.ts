import type { Server, ServerResponse } from "http";
import { CHAT, MOCK_CREATED, MOCK_MODEL, answerJson, serveProvider, streamParts } from "../shared/provider";
import { member } from "../admin-pages/flows";

const RESPONSES = "/v1/responses";
const EMBEDDINGS = "/v1/embeddings";
const IMAGES = "/v1/images/generations";

// Every chat reply streams in these two parts, and every Responses turn answers this text.
export const CHAT_REPLY = ["pong ", "from the mock"];
export const RESPONSES_REPLY = "Seven is prime.";

// One call the gateway sent the mock: the provider path, the model it named and whether it asked for a stream.
export interface ProviderCall {
  readonly path: string;
  readonly model: string;
  readonly stream: boolean;
}

const USAGE = { input_tokens: 6, output_tokens: 3, total_tokens: 9 };

const completion = {
  id: "chatcmpl-model-pages",
  object: "chat.completion",
  created: MOCK_CREATED,
  model: MOCK_MODEL,
  choices: [{ index: 0, finish_reason: "stop", message: { role: "assistant", content: CHAT_REPLY.join("") } }],
  usage: { prompt_tokens: 5, completion_tokens: 3, total_tokens: 8 },
};

const embedding = {
  object: "list",
  data: [{ object: "embedding", index: 0, embedding: [0.25, -0.5, 0.75] }],
  model: "text-embedding-3-small",
  usage: { prompt_tokens: 2, total_tokens: 2 },
};

// One 1x1 PNG as the generated image.
const image = {
  created: MOCK_CREATED,
  data: [
    {
      b64_json: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==",
    },
  ],
};

const responseObject = (id: string, status: string, output: unknown[]) => ({
  id,
  object: "response",
  created_at: MOCK_CREATED,
  status,
  model: MOCK_MODEL,
  output,
  parallel_tool_calls: true,
  tools: [],
  tool_choice: "auto",
});

const finished = (id: string) => ({
  ...responseObject(id, "completed", [
    {
      type: "message",
      id: `msg_${id}`,
      status: "completed",
      role: "assistant",
      content: [{ type: "output_text", text: RESPONSES_REPLY, annotations: [] }],
    },
  ]),
  usage: USAGE,
});

// One Responses turn as OpenAI streams it: created, one text delta, completed, then [DONE].
const streamTurn = (response: ServerResponse, id: string): void => {
  const events = [
    { type: "response.created", sequence_number: 0, response: responseObject(id, "in_progress", []) },
    {
      type: "response.output_text.delta",
      sequence_number: 1,
      item_id: `msg_${id}`,
      output_index: 0,
      content_index: 0,
      delta: RESPONSES_REPLY,
    },
    { type: "response.completed", sequence_number: 2, response: finished(id) },
  ];
  response.writeHead(200, { "content-type": "text/event-stream" });
  events.forEach((event) => {
    response.write(`data: ${JSON.stringify(event)}\n\n`);
  });
  response.end("data: [DONE]\n\n");
};

const answer = (call: ProviderCall, id: string, response: ServerResponse): void => {
  if (call.path === EMBEDDINGS) {
    answerJson(response, embedding);
    return;
  }
  if (call.path === IMAGES) {
    answerJson(response, image);
    return;
  }
  if (call.path === RESPONSES) {
    if (call.stream) {
      streamTurn(response, id);
      return;
    }
    answerJson(response, finished(id));
    return;
  }
  if (call.stream) {
    streamParts(response, `chatcmpl-${id}`, CHAT_REPLY);
    return;
  }
  answerJson(response, completion);
};

// Records every call and answers chat completions and Responses turns, plain or streamed, embeddings and image generations, for any model.
export const startProvider = (calls: ProviderCall[]): Promise<Server> =>
  serveProvider(
    ({ path, body }, response) => {
      const model = member(body, "model");
      const call = { path, model: typeof model === "string" ? model : "", stream: member(body, "stream") === true };
      calls.push(call);
      answer(call, `resp_${String(calls.length)}`, response);
    },
    [CHAT, RESPONSES, EMBEDDINGS, IMAGES],
  );
