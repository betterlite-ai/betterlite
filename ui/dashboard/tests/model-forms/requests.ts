import { afterEach, beforeEach, vi } from "vitest";

export const requests: { method?: string; path: string; body: unknown }[] = [];
const reply = (data: unknown) =>
  new Response(JSON.stringify(data), { headers: { "Content-Type": "application/json" } });

beforeEach(() => {
  requests.length = 0;
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit = {}) => {
      const { pathname, search } = new URL(url, window.location.origin);
      requests.push({
        method: init.method,
        path: pathname + search,
        body: init.body ? JSON.parse(String(init.body)) : null,
      });
      if (pathname === "/health/test_connection") return reply({ status: "success" });
      if (pathname === "/model/new") return reply({ model_id: "created" });
      return reply({ data: [{ id: "group-a" }] });
    }),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
});
