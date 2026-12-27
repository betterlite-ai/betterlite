import { vi, type MockInstance } from "vitest";

export interface SeenRequest {
  method: string;
  path: string;
  authorization: string | null;
  body: unknown;
}

export const jsonReply = (data: unknown): Response =>
  new Response(JSON.stringify(data), { headers: { "Content-Type": "application/json" } });

// Only the transport is replaced, so every request still goes through the page's own networking calls.
export const stubFetch = (
  answer: (path: string, request: { body: unknown; query: URLSearchParams }) => Response,
): SeenRequest[] => {
  const seen: SeenRequest[] = [];
  const transport = vi.fn(async (url: string | URL, init: RequestInit = {}) => {
    const { pathname, search, searchParams } = new URL(String(url), window.location.origin);
    const body = init.body ? JSON.parse(String(init.body)) : null;
    const authorization = new Headers(init.headers).get("authorization");
    seen.push({ method: init.method ?? "GET", path: pathname + search, authorization, body });
    return answer(pathname, { body, query: searchParams });
  });
  vi.stubGlobal("fetch", transport);
  return seen;
};

// A Berlin browser in January reports -60, since getTimezoneOffset counts minutes west of UTC.
export const freezeBerlinWinter = (): MockInstance => {
  const offset = vi.spyOn(Date.prototype, "getTimezoneOffset").mockReturnValue(-60);
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(new Date(2026, 0, 16, 12));
  return offset;
};

export const thawClock = (offset: MockInstance): void => {
  vi.useRealTimers();
  offset.mockRestore();
  vi.unstubAllGlobals();
};
