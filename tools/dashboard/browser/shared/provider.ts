import { once } from "events";
import { createServer, type Server, type ServerResponse } from "http";
import { text } from "stream/consumers";
import { dashboard } from "./environment";

// One call the gateway sent the mock provider: its path and its parsed JSON body.
export interface ProviderRequest {
  readonly path: string;
  readonly body: unknown;
}

// Listens on the port the Rust test gave the gateway as OPENAI_API_BASE, so the gateway reaches no real provider.
export const serveProvider = async (
  answer: (request: ProviderRequest, response: ServerResponse) => void,
): Promise<Server> => {
  if (dashboard.providerPort === null) {
    throw new Error("DASHBOARD_PROVIDER_PORT is not set: run this spec through its tools/dashboard-browser test");
  }
  const server = createServer((request, response) => {
    void text(request).then((raw) => {
      const body: unknown = JSON.parse(raw);
      answer({ path: new URL(request.url ?? "/", "http://provider.invalid").pathname, body }, response);
    });
  });
  server.listen(Number(dashboard.providerPort), "127.0.0.1");
  await once(server, "listening");
  return server;
};
