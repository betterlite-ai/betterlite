import { setGlobalLitellmHeaderName, switchToWorkerUrl } from "@/components/networking";
import { vi } from "vitest";

export const BASE = "http://proxy.test:4000/gateway";
export const SESSION = "sk-session";

export interface SentRequest {
  method: string;
  path: string;
  auth: string | null;
  body: unknown;
}

export const jsonReply = (data: unknown, status = 200): Response =>
  new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });

// Only the transport is replaced, so every request still goes through the page's own apiClient.
export const stubProxy = (answer: (request: SentRequest) => Response): SentRequest[] => {
  const sent: SentRequest[] = [];
  switchToWorkerUrl(BASE);
  setGlobalLitellmHeaderName("X-Session");
  const transport = vi.fn(async (input: string | URL, init: RequestInit = {}) => {
    const { pathname, search } = new URL(String(input), window.location.origin);
    const request = {
      method: init.method ?? "GET",
      path: pathname.replace(/^\/gateway/, "") + search,
      auth: new Headers(init.headers).get("X-Session"),
      body: init.body === undefined ? undefined : JSON.parse(String(init.body)),
    };
    sent.push(request);
    return answer(request);
  });
  vi.stubGlobal("fetch", transport);
  return sent;
};

export const restoreProxy = () => {
  vi.unstubAllGlobals();
  switchToWorkerUrl(null);
  setGlobalLitellmHeaderName();
};

export const writes = (sent: SentRequest[]) => sent.filter((request) => request.method !== "GET");
