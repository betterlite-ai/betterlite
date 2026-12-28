import { resetTeamMemberBudget } from "@/app/(dashboard)/hooks/teams/useResetTeamMemberBudget";
import { resetTeamMemberSpend } from "@/app/(dashboard)/hooks/teams/useResetTeamMemberSpend";
import { fetchTeamMetadataSchema } from "@/app/(dashboard)/hooks/teams/useTeamMetadataSchema";
import {
  getDefaultTeamSettings,
  getTeamPermissionsCall,
  setGlobalLitellmHeaderName,
  teamBulkMemberAddCall,
  teamCreateCall,
  teamDeleteCall,
  teamInfoCall,
  teamMemberAddCall,
  teamMemberDeleteCall,
  teamMemberUpdateCall,
  teamPermissionsUpdateCall,
  teamUpdateCall,
  updateDefaultTeamSettings,
} from "@/components/networking";
import * as runtime from "@/lib/http/runtime";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const token = "sk-session";
const team = { team_id: "core", team_alias: "Core" };
const member = { user_id: "ann", role: "user" };
const fields = [{ key: "cost_center", label: "Cost center" }];
const defaults = {
  models: ["gpt-4o"],
  max_budget: 12.5,
  budget_duration: "7d",
  tpm_limit: 500,
  rpm_limit: 10,
  team_member_permissions: ["/key/generate"],
  organization_id: null,
};
const headers = { "Content-Type": "application/json", "X-Session": "Bearer sk-session" };
const get = (path: string) => ({ method: "GET", path, headers, body: null });
const post = (path: string, body: unknown) => ({ method: "POST", path, headers, body });
const calls: { path: string; method?: string; headers?: HeadersInit; body: unknown }[] = [];
const reply = (data: unknown, status = 200) =>
  new Response(JSON.stringify(data), { status, headers: { "Content-Type": "application/json" } });

beforeEach(() => {
  calls.length = 0;
  setGlobalLitellmHeaderName("X-Session");
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string, init: RequestInit = {}) => {
      const { pathname, search } = new URL(url, window.location.origin);
      calls.push({
        path: pathname + search,
        method: init.method,
        headers: init.headers,
        body: init.body ? JSON.parse(String(init.body)) : null,
      });
      if (pathname === "/team/metadata_schema") return reply({ fields });
      if (pathname === "/get/default_team_settings") return reply({ values: defaults, field_schema: {} });
      if (pathname === "/team/permissions_list")
        return reply({ team_member_permissions: defaults.team_member_permissions });
      if (pathname === "/team/info") return reply({ team_info: team, keys: [], team_memberships: [] });
      if (pathname === "/team/update") return reply({ team_id: "core", data: team });
      return reply(team);
    }),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  setGlobalLitellmHeaderName();
});

it("posts parsed team grants, sends logging as metadata and reads detail before deleting", async () => {
  const form = {
    team_alias: "Core",
    organization_id: "org",
    models: ["gpt-4o"],
    max_budget: 12.5,
    budget_duration: "30d",
    tpm_limit: 500,
    rpm_limit: 10,
    team_member_budget: 5,
    team_member_budget_duration: "7d",
    object_permission: { vector_stores: ["vs-1"] },
    access_group_ids: ["readers"],
    model_max_budget: { "gpt-4o": { budget_limit: 5, time_period: "7d" } },
  };
  const metadata = { cost_center: "Ops" };
  await expect(teamCreateCall(token, { ...form, metadata: JSON.stringify(metadata) })).resolves.toEqual(team);
  const edit = {
    team_id: "core",
    max_budget: null,
    tpm_limit: null,
    rpm_limit: 0,
    default_team_member_models: ["gpt-4o"],
    model_aliases: { fast: "gpt-4o" },
    router_settings: { num_retries: 2 },
    metadata: {
      logging: [{ callback_name: "langfuse", callback_type: "success", callback_vars: {} }],
      guardrails: ["redact"],
      policies: ["audit"],
    },
  };
  await expect(teamUpdateCall(token, edit)).resolves.toEqual({ team_id: "core", data: team });
  await expect(teamInfoCall(token, "core")).resolves.toEqual({ team_info: team, keys: [], team_memberships: [] });
  await teamDeleteCall(token, "core");
  expect(calls).toEqual([
    post("/team/new", { ...form, metadata }),
    post("/team/update", edit),
    get("/team/info?team_id=core"),
    post("/team/delete", { team_ids: ["core"] }),
  ]);
});

it("rejects malformed metadata before sending any team grant", async () => {
  await expect(teamCreateCall(token, { metadata: "{" })).rejects.toThrow("Failed to parse metadata");
  expect(calls).toHaveLength(0);
});

it("keeps adds nested and flattens only submitted fields for edits and removals", async () => {
  const email = { user_email: "ann@example.org" };
  const limits = {
    max_budget_in_team: 0,
    tpm_limit: 300,
    rpm_limit: 0,
    budget_duration: "7d",
    allowed_models: ["gpt-4o"],
    temp_budget_increase: 1.5,
    temp_budget_expiry: "2030-01-01T00:00:00Z",
  };
  const add = { role: "user", user_id: null, ...email, ...limits };
  await teamMemberAddCall(token, "core", add);
  await teamMemberUpdateCall(token, "core", member);
  await teamMemberUpdateCall(token, "core", { ...member, ...email, ...limits });
  await teamMemberUpdateCall(token, "core", {
    ...member,
    max_budget_in_team: undefined,
    tpm_limit: null,
    rpm_limit: undefined,
    budget_duration: "",
    allowed_models: [],
    temp_budget_increase: undefined,
    temp_budget_expiry: "",
  });
  await teamMemberDeleteCall(token, "core", { ...member, ...email });
  expect(calls).toEqual([
    post("/team/member_add", { team_id: "core", member: add }),
    post("/team/member_update", { team_id: "core", ...member }),
    post("/team/member_update", { team_id: "core", ...member, ...email, ...limits }),
    post("/team/member_update", {
      team_id: "core",
      ...member,
      max_budget_in_team: null,
      tpm_limit: null,
      rpm_limit: null,
      budget_duration: null,
      allowed_models: [],
      temp_budget_increase: null,
      temp_budget_expiry: null,
    }),
    post("/team/member_delete", { team_id: "core", user_id: "ann", ...email }),
  ]);
});

it("uses exclusive bulk targets and keeps a zero budget", async () => {
  await teamBulkMemberAddCall(token, "core", [member], 0);
  await teamBulkMemberAddCall(token, "core", null, undefined, true);
  expect(calls).toEqual([
    post("/team/bulk_member_add", { team_id: "core", members: [member], max_budget_in_team: 0 }),
    post("/team/bulk_member_add", { team_id: "core", all_users: true }),
  ]);
});

it.each([
  ["add", () => teamMemberAddCall(token, "core", member)],
  ["bulk", () => teamBulkMemberAddCall(token, "core", [member])],
  ["edit", () => teamMemberUpdateCall(token, "core", member)],
] as const)("preserves the proxy detail on a failed member %s", async (_, send) => {
  const raw = { detail: { error: "access denied" } };
  vi.mocked(globalThis.fetch).mockResolvedValueOnce(reply(raw, 403));
  await expect(send()).rejects.toMatchObject({ message: "access denied", raw });
});

it("sends a zero spend and no budget body through the typed client", async () => {
  const seen: Request[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (request: Request) => {
      seen.push(request);
      return reply({});
    }),
  );
  vi.spyOn(runtime, "getAuthToken").mockReturnValue(token);
  const target = { teamId: "core", userId: "ann" };
  await resetTeamMemberSpend(target);
  await resetTeamMemberBudget(target);
  expect(
    seen.map((request) => [request.method, new URL(request.url).pathname, request.headers.get("X-Session")]),
  ).toEqual(
    ["reset_spend", "reset_budget"].map((action) => ["POST", "/team/core/member/ann/" + action, "Bearer sk-session"]),
  );
  expect(await seen[0].json()).toEqual({ reset_to: 0 });
  expect(seen[1].body).toBeNull();
});

it("consumes schema fields and sends edited defaults and permission arrays directly", async () => {
  await expect(fetchTeamMetadataSchema(token)).resolves.toEqual(fields);
  await expect(getDefaultTeamSettings(token)).resolves.toMatchObject({ values: defaults });
  await updateDefaultTeamSettings(token, defaults);
  await teamPermissionsUpdateCall(token, "core", defaults.team_member_permissions);
  await expect(getTeamPermissionsCall(token, "core")).resolves.toMatchObject({
    team_member_permissions: ["/key/generate"],
  });
  expect(calls).toEqual([
    get("/team/metadata_schema"),
    get("/get/default_team_settings"),
    { ...post("/update/default_team_settings", defaults), method: "PATCH" },
    post("/team/permissions_update", { team_id: "core", team_member_permissions: ["/key/generate"] }),
    get("/team/permissions_list?team_id=core"),
  ]);
});

it("removes a member identified by email alone without copying role or limits", async () => {
  const identity = { user_email: "ann@example.org" };
  await teamMemberDeleteCall(token, "core", { ...identity, role: "user", max_budget_in_team: 10 });
  expect(calls).toEqual([post("/team/member_delete", { team_id: "core", ...identity })]);
});

it.each([
  ["add", () => teamMemberAddCall(token, "core", member), "Failed to add team member"],
  ["bulk", () => teamBulkMemberAddCall(token, "core", [member]), "Failed to bulk add team members"],
  ["edit", () => teamMemberUpdateCall(token, "core", member), "Failed to add team member"],
] as const)("uses the retained fallback for non-JSON member %s failures", async (_, send, message) => {
  vi.mocked(globalThis.fetch).mockResolvedValueOnce(new Response("unavailable", { status: 503 }));
  await expect(send()).rejects.toMatchObject({ message, raw: {} });
});
