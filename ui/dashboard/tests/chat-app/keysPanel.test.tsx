import KeysPanel from "@/components/chat/KeysPanel";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { renderWithProviders, screen, testQueryClient, waitFor, within } from "../test-utils";

const LIST =
  "/key/list?user_id=chat-user&page=1&size=100&return_full_object=true&include_team_keys=true&include_created_by_keys=true&substring_matching=true";

const keys = [
  {
    token: "hash-laptop",
    key_name: "sk-...lptp",
    key_alias: "chat-laptop",
    spend: 1.25,
    max_budget: null,
    expires: null,
    created_at: "2026-01-02T00:00:00Z",
    tpm_limit: null,
    rpm_limit: null,
    duration: null,
  },
  {
    token_id: "hash-expired",
    key_name: "sk-...xprd",
    key_alias: null,
    spend: 0,
    max_budget: null,
    expires: "2025-01-01T00:00:00",
    created_at: "2024-12-01T00:00:00Z",
    tpm_limit: null,
    rpm_limit: null,
    duration: null,
  },
];

const requests: { method?: string; path: string; body: unknown }[] = [];
const reply = (data: unknown) =>
  new Response(JSON.stringify(data), { headers: { "Content-Type": "application/json" } });

beforeEach(() => {
  requests.length = 0;
  testQueryClient.clear();
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit = {}) => {
      const { pathname, search } = new URL(url, window.location.origin);
      requests.push({
        method: init.method,
        path: pathname + search,
        body: init.body ? JSON.parse(String(init.body)) : null,
      });
      return pathname === "/key/list"
        ? reply({ keys, total_count: 2, current_page: 1, total_pages: 1 })
        : reply({ key: "sk-rotated-secret" });
    }),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
});

const openRotate = async (user: ReturnType<typeof userEvent.setup>, rowName: RegExp) => {
  const row = await screen.findByRole("row", { name: rowName });
  await user.click(within(row).getByRole("button", { name: "Rotate" }));
  return screen.findByRole("dialog");
};

const rotations = () => requests.filter((request) => request.method === "POST");

it("lets a user without a premium claim rotate a key and sends only the filled fields", async () => {
  const user = userEvent.setup();
  renderWithProviders(<KeysPanel accessToken="sk-session" userId="chat-user" premiumUser={false} />);

  const dialog = await openRotate(user, /chat-laptop/);
  expect(requests[0]).toEqual({ method: "GET", path: LIST, body: null });
  expect(screen.getByText(/Rotate keys to generate new credentials/)).toBeInTheDocument();
  await user.type(within(dialog).getByPlaceholderText("e.g. 24h, 2d"), "24h");
  await user.click(within(dialog).getByRole("button", { name: "Rotate" }));

  expect(await within(dialog).findByText("sk-rotated-secret")).toBeInTheDocument();
  expect(rotations()).toEqual([
    { method: "POST", path: "/key/hash-laptop/regenerate", body: { key_alias: "chat-laptop", grace_period: "24h" } },
  ]);
  await waitFor(() => expect(requests.filter((request) => request.path === LIST)).toHaveLength(2));
});

it("falls back to token_id and makes an expired key take a new duration first", async () => {
  const user = userEvent.setup();
  renderWithProviders(<KeysPanel accessToken="sk-session" userId="chat-user" premiumUser={false} />);

  const dialog = await openRotate(user, /sk-\.\.\.xprd/);
  await user.type(within(dialog).getByPlaceholderText("e.g. 24h, 2d"), "tomorrow");
  await user.click(within(dialog).getByRole("button", { name: "Rotate" }));
  expect(within(dialog).getByText("Expiration is required for expired keys")).toBeInTheDocument();
  expect(within(dialog).getByText("Must be a duration like 24h, 2d")).toBeInTheDocument();
  expect(rotations()).toEqual([]);

  await user.clear(within(dialog).getByPlaceholderText("e.g. 24h, 2d"));
  await user.type(within(dialog).getByPlaceholderText("e.g. 30s, 30h, 30d"), "30d");
  await user.click(within(dialog).getByRole("button", { name: "Rotate" }));

  expect(await within(dialog).findByText("sk-rotated-secret")).toBeInTheDocument();
  expect(rotations()).toEqual([{ method: "POST", path: "/key/hash-expired/regenerate", body: { duration: "30d" } }]);
});
