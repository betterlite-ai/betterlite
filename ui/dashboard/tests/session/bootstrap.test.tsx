import { revokeSessionAndClearClientState, useLogout } from "@/app/(dashboard)/hooks/useLogout";
import useAuthorized from "@/app/(dashboard)/hooks/useAuthorized";
import LoginPage from "@/app/login/LoginPage";
import { getProxyBaseUrl, loginCall, setGlobalLitellmHeaderName } from "@/components/networking";
import { AuthProvider, useAuth } from "@/contexts/AuthContext";
import { QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, renderHook, renderWithProviders, screen, testQueryClient, waitFor } from "../test-utils";

vi.unmock("@/app/(dashboard)/hooks/useAuthorized");

const router = vi.hoisted(() => ({ push: vi.fn(), replace: vi.fn() }));
vi.mock("next/navigation", () => ({ useRouter: () => router }));
vi.mock("@/app/(dashboard)/hooks/proxySettings/useProxySettings", () => ({
  default: () => ({ PROXY_LOGOUT_URL: "https://idp.example/logout" }),
}));

type Call = { url: string; init: RequestInit };

const DISCOVERY = "/litellm/.well-known/litellm-ui-config";
const ORIGIN = "http://proxy.example";
const config = {
  server_root_path: "/gateway",
  proxy_base_url: null,
  auto_redirect_to_sso: false,
  admin_ui_disabled: false,
  sso_configured: false,
};
const calls: Call[] = [];
let releaseDiscovery: () => void = () => undefined;
const originalLocation = window.location;

const reply = (data: unknown, status = 200) =>
  new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });

const encode = (part: Record<string, unknown>) =>
  btoa(JSON.stringify(part)).replace(/=+$/, "").replace(/\+/g, "-").replace(/\//g, "_");

const signIn = (claims: Record<string, unknown>) => {
  const payload = encode({ exp: Math.floor(Date.now() / 1000) + 3600, ...claims });
  document.cookie = `token=${encode({ alg: "HS256", typ: "JWT" })}.${payload}.signature; path=/`;
};

const answer = async (url: string, init: RequestInit = {}) => {
  calls.push({ url, init });
  if (url.endsWith(DISCOVERY)) {
    await new Promise<void>((resolve) => {
      releaseDiscovery = resolve;
    });
    return reply(config);
  }
  if (url.endsWith("/v2/login")) return reply({ token: "jwt", redirect_url: `${ORIGIN}/gateway/ui/?login=success` });
  if (url.endsWith("/v3/login/exchange")) return reply({ token: "exchanged-token" });
  if (url.endsWith("/session/logout")) return reply({ message: "Session revoked." });
  return reply({ detail: `unexpected ${url}` }, 404);
};

const placeAt = (pathname: string, search = "") =>
  Object.defineProperty(window, "location", {
    value: {
      origin: ORIGIN,
      hostname: "proxy.example",
      protocol: "http:",
      pathname,
      search,
      href: `${ORIGIN}${pathname}${search}`,
      replace: vi.fn(),
    },
    writable: true,
  });

const QueryWrapper = ({ children }: { children: ReactNode }) => (
  <QueryClientProvider client={testQueryClient}>{children}</QueryClientProvider>
);

const Probe = () => {
  const auth = useAuth();
  return <p>{auth.authLoading ? "loading" : `ready ${getProxyBaseUrl()} ${auth.accessToken ?? "anonymous"}`}</p>;
};

const discover = async () => {
  render(
    <AuthProvider>
      <Probe />
    </AuthProvider>,
  );
  await waitFor(() => expect(calls.map((call) => call.url)).toContain(DISCOVERY));
  expect(screen.getByText("loading")).toBeInTheDocument();
  await act(async () => releaseDiscovery());
};

beforeEach(() => {
  calls.length = 0;
  testQueryClient.clear();
  router.push.mockReset();
  router.replace.mockReset();
  document.cookie = "token=; Max-Age=0; Path=/";
  document.head.querySelectorAll('link[rel~="icon"]').forEach((link) => link.remove());
  placeAt("/gateway/ui/login/");
  vi.stubGlobal("fetch", vi.fn(answer));
});

afterEach(() => {
  Object.defineProperty(window, "location", { value: originalLocation, writable: true });
  vi.unstubAllGlobals();
  setGlobalLitellmHeaderName();
});

describe("startup handoff", () => {
  it("keeps authLoading until discovery answers, then appends the scalar root to the current origin", async () => {
    await discover();
    expect(await screen.findByText(`ready ${ORIGIN}/gateway anonymous`)).toBeInTheDocument();
    expect(calls[0].url).toBe(DISCOVERY);
  });

  it("links the configured favicon under the discovered root", async () => {
    await discover();
    await screen.findByText(`ready ${ORIGIN}/gateway anonymous`);
    const icons = Array.from(document.head.querySelectorAll('link[rel~="icon"]'));
    expect(icons.map((link) => link.getAttribute("href"))).toEqual([`${ORIGIN}/gateway/get_favicon`]);
  });

  it("sends the cookie JWT's key claim under the header the JWT names", async () => {
    signIn({ key: "sk-session", auth_header_name: "X-Session", user_role: "proxy_admin" });
    await discover();
    expect(await screen.findByText(`ready ${ORIGIN}/gateway sk-session`)).toBeInTheDocument();
    await revokeSessionAndClearClientState("sk-session");
    const revoke = calls.find((call) => call.url.endsWith("/session/logout"));
    expect(revoke?.url).toBe(`${ORIGIN}/gateway/session/logout`);
    expect(new Headers(revoke?.init.headers).get("X-Session")).toBe("Bearer sk-session");
    expect(new Headers(revoke?.init.headers).get("Authorization")).toBeNull();
  });
});

describe("sign-in", () => {
  it("posts JSON credentials to the discovered base with cookies included", async () => {
    await discover();
    await screen.findByText(`ready ${ORIGIN}/gateway anonymous`);
    const response = await loginCall("admin", "secret");
    const login = calls.find((call) => call.url.endsWith("/v2/login"));
    expect(login?.url).toBe(`${ORIGIN}/gateway/v2/login`);
    expect(login?.init).toMatchObject({ method: "POST", credentials: "include" });
    expect(new Headers(login?.init.headers).get("Content-Type")).toBe("application/json");
    expect(JSON.parse(String(login?.init.body))).toEqual({ username: "admin", password: "secret" });
    expect(response.redirect_url).toBe(`${ORIGIN}/gateway/ui/?login=success`);
  });

  it("sends an already signed-in visitor to the dashboard under the root path", async () => {
    signIn({ key: "sk-session" });
    renderWithProviders(<LoginPage />);
    await waitFor(() => expect(calls.map((call) => call.url)).toContain(DISCOVERY));
    await act(async () => releaseDiscovery());
    await waitFor(() => expect(router.replace).toHaveBeenCalledWith("/gateway/ui/"));
  });

  it("finishes a worker code exchange on the dashboard under the root path", async () => {
    placeAt("/gateway/ui/login/", "?code=abc123");
    renderWithProviders(<LoginPage />);
    await waitFor(() => expect(calls.map((call) => call.url)).toContain(DISCOVERY));
    await act(async () => releaseDiscovery());
    await waitFor(() => expect(router.replace).toHaveBeenCalledWith("/gateway/ui/?login=success"));
    expect(calls.map((call) => call.url)).toContain(`${ORIGIN}/gateway/v3/login/exchange`);
  });
});

describe("session use and sign-out", () => {
  it("reads the session claims after discovery without redirecting", async () => {
    signIn({ key: "sk-session", user_id: "default_user_id", user_role: "proxy_admin" });
    const { result } = renderHook(() => useAuthorized(), {
      wrapper: QueryWrapper,
    });
    await waitFor(() => expect(calls.map((call) => call.url)).toContain(DISCOVERY));
    await act(async () => releaseDiscovery());
    await waitFor(() => expect(result.current.isLoading).toBe(false));
    expect(result.current).toMatchObject({ isAuthorized: true, accessToken: "sk-session", userId: "default_user_id" });
    expect(window.location.replace).not.toHaveBeenCalled();
  });

  it("revokes the session before clearing client state and then follows the logout URL", async () => {
    signIn({ key: "sk-session" });
    localStorage.setItem("litellm_selected_worker_id", "w1");
    localStorage.setItem("litellm_worker_url", "https://worker.example");
    const cookieAtRevoke: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string, init: RequestInit = {}) => {
        cookieAtRevoke.push(document.cookie);
        return answer(url, init);
      }),
    );
    const { result } = renderHook(() => useLogout("sk-session"));
    act(() => result.current());
    await waitFor(() => expect(window.location.href).toBe("https://idp.example/logout"));
    expect(calls.map((call) => call.url)).toEqual([`${getProxyBaseUrl()}/session/logout`]);
    expect(cookieAtRevoke[0]).toContain("token=");
    expect(document.cookie).not.toContain("token=ey");
    expect(localStorage.getItem("litellm_selected_worker_id")).toBeNull();
    expect(localStorage.getItem("litellm_worker_url")).toBeNull();
  });
});
