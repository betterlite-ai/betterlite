import ApiKeysDashboard from "@/app/(dashboard)/api-keys/ApiKeysDashboard";
import { render } from "@testing-library/react";
import type { ReactNode } from "react";
import { expect, it, vi } from "vitest";

const { params, create } = vi.hoisted(() => ({ params: new URLSearchParams(), create: vi.fn() }));
vi.mock("next/navigation", () => ({ useSearchParams: () => params }));
vi.mock("@/app/(dashboard)/hooks/teams/useTeams", () => ({ teamListCall: () => new Promise(() => {}) }));
vi.mock("@/components/VirtualKeysPage/VirtualKeysTable", () => ({
  VirtualKeysTable: ({ headerActions }: { headerActions: ReactNode }) => headerActions,
}));
vi.mock("@/components/organisms/create_key_button", () => ({
  default: (props: unknown) => {
    create(props);
    return null;
  },
}));

it("prefills only a requested create dialog, validating ownership and bounding deep link values", () => {
  const long = "x".repeat(257);
  params.set("key_alias", " " + long);
  const closed = render(<ApiKeysDashboard />);
  expect(create).toHaveBeenLastCalledWith(expect.objectContaining({ autoOpenCreate: false, prefillData: undefined }));
  closed.unmount();
  params.set("create", "true");
  params.set("team_id", " core ");
  params.set("owned_by", "service_account");
  params.set("key_type", "management");
  params.set("models", [long, " ", ...Array(98).fill(" gpt-4o "), "excluded"].join(","));
  const opened = render(<ApiKeysDashboard />);
  expect(create).toHaveBeenLastCalledWith(
    expect.objectContaining({
      autoOpenCreate: true,
      prefillData: {
        team_id: "core",
        owned_by: "service_account",
        key_type: "management",
        key_alias: long.slice(1),
        models: [long.slice(1), ...Array(98).fill("gpt-4o")],
      },
    }),
  );
  opened.unmount();
  params.set("owned_by", "unknown");
  params.set("key_type", "unknown");
  params.set("models", " , ");
  render(<ApiKeysDashboard />);
  expect(create).toHaveBeenLastCalledWith(
    expect.objectContaining({
      prefillData: expect.objectContaining({ owned_by: undefined, key_type: undefined, models: undefined }),
    }),
  );
});
