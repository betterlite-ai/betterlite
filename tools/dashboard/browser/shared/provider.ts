import { once } from "events";
import { createServer, type Server, type ServerResponse } from "http";
import { text } from "stream/consumers";
import { dashboard } from "./environment";

export const CHAT = "/v1/chat/completions";
// The model and creation time every mock completion carries.
export const MOCK_MODEL = "gpt-4o-mini";
export const MOCK_CREATED = 1768435200;

// One call the gateway sent the mock provider: its path and its parsed JSON body.
export interface ProviderRequest {
  readonly path: string;
  readonly body: unknown;
}

const chunk = (id: string, delta: Record<string, string>, finishReason: string | null): string =>
  `data: ${JSON.stringify({
    id,
    object: "chat.completion.chunk",
    created: MOCK_CREATED,
    model: MOCK_MODEL,
    choices: [{ index: 0, delta, finish_reason: finishReason }],
  })}\n\n`;

// Streams the parts as OpenAI chat chunks, the role with the first one, then a stop chunk and [DONE].
export const streamParts = (response: ServerResponse, id: string, parts: readonly string[]): void => {
  response.writeHead(200, { "content-type": "text/event-stream" });
  parts.forEach((content, index) => {
    response.write(chunk(id, index === 0 ? { role: "assistant", content } : { content }, null));
  });
  response.write(chunk(id, {}, "stop"));
  response.end("data: [DONE]\n\n");
};

export const answerJson = (response: ServerResponse, body: unknown): void => {
  response.writeHead(200, { "content-type": "application/json" });
  response.end(JSON.stringify(body));
};

// Listens on the port the browser support gave every gateway as OPENAI_API_BASE, so no call reaches a real provider; any other path answers 404.
export const serveProvider = async (
  answer: (request: ProviderRequest, response: ServerResponse) => void,
  paths: readonly string[] = [CHAT],
): Promise<Server> => {
  if (dashboard.providerPort === null) {
    throw new Error("DASHBOARD_PROVIDER_PORT is not set: run this spec through its tools/dashboard-browser test");
  }
  const server = createServer((request, response) => {
    void text(request).then((raw) => {
      const path = new URL(request.url ?? "/", "http://provider.invalid").pathname;
      if (!paths.includes(path)) {
        response.writeHead(404, { "content-type": "application/json" });
        response.end(JSON.stringify({ error: { message: `no mock for ${path}` } }));
        return;
      }
      const body: unknown = JSON.parse(raw);
      answer({ path, body }, response);
    });
  });
  server.listen(Number(dashboard.providerPort), "127.0.0.1");
  await once(server, "listening");
  return server;
};
