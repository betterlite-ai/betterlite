import { getUiConfig, setGlobalLitellmHeaderName } from "@/components/networking";
import { vi } from "vitest";

export interface SentRequest {
  method: string;
  origin: string;
  path: string;
  headers: Record<string, string>;
  body: unknown;
}

export const jsonReply = (data: unknown, status = 200): Response =>
  new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });

// Only the transport is replaced, so every request still goes through the page's own networking code.
export const stubFetch = (answer: (request: SentRequest) => Response): SentRequest[] => {
  const sent: SentRequest[] = [];
  const transport = vi.fn(async (input: string | URL, init: RequestInit = {}) => {
    const { origin, pathname, search } = new URL(String(input), window.location.origin);
    const request = {
      method: init.method ?? "GET",
      origin,
      path: pathname + search,
      headers: { ...(init.headers as Record<string, string> | undefined) },
      body: init.body ? JSON.parse(String(init.body)) : null,
    };
    sent.push(request);
    return answer(request);
  });
  vi.stubGlobal("fetch", transport);
  return sent;
};

export const GATEWAY = "https://gateway.example";
export const DISCOVERED_AUTH = { "Content-Type": "application/json", "x-litellm-api-key": "Bearer sk-cost-admin" };

// The dashboard learns its API base and root path from the proxy's well-known UI config, as it does behind a reverse proxy.
export const discoverGatewayBase = async () => {
  stubFetch(() => jsonReply({ server_root_path: "/litellm", proxy_base_url: GATEWAY }));
  await getUiConfig();
  setGlobalLitellmHeaderName("x-litellm-api-key");
};

export const forgetGatewayBase = () => {
  setGlobalLitellmHeaderName();
  vi.unstubAllGlobals();
};
