import BulkEditUsers from "@/app/(dashboard)/users/_components/BulkEditUsers";
import { teamBulkMemberAddCall, userBulkUpdateUserCall } from "@/components/networking";
import { toast } from "@/lib/toast";
import userEvent, { PointerEventsCheckLevel } from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { chooseSelectOption, fireEvent, renderWithProviders, screen, waitFor } from "../test-utils";
import { member, post, recordRequests, roles, team, token } from "./transport";

const update = "/user/bulk_update";
const assign = "/team/bulk_member_add";
const selected = [member, { user_id: "ben", user_role: "internal_user", user_email: null }];
const results = [
  { user_id: "ann", user_email: "ann@example.org", success: true, updated_user: { user_id: "ann", data: member } },
  { user_id: "ben", user_email: null, success: false, error: "Cannot update" },
];
const updates = { results, total_requested: 2, successful_updates: 1, failed_updates: 1 };
const additions = { results, total_requested: 2, successful_additions: 1, failed_additions: 1 };
const patch = { metadata: { office: "Oslo" } };

it.each([false, true])("submits only changed bulk fields and assigns teams with all users=%s", async (all) => {
  const user = userEvent.setup({ pointerEventsCheck: PointerEventsCheckLevel.Never });
  const done = vi.fn();
  const calls = recordRequests(({ path }) => Response.json(path === update ? updates : additions));
  renderWithProviders(
    <BulkEditUsers
      open
      allowAllUsers
      accessToken={token}
      userRole="Admin"
      userModels={["gpt-4o"]}
      possibleUIRoles={roles}
      selectedUsers={selected}
      teams={[team]}
      onSuccess={done}
      onCancel={vi.fn()}
    />,
  );
  expect(screen.queryByPlaceholderText("Max spend ($)")).not.toBeInTheDocument();
  if (all) await user.click(screen.getByRole("checkbox", { name: /Update ALL users/ }));
  await user.click(screen.getByRole("checkbox", { name: "Add selected users to teams" }));
  await chooseSelectOption(user, screen.getByPlaceholderText("Select teams to add users to"), "Core");
  await user.keyboard("{Escape}");
  if (!all) fireEvent.change(screen.getByPlaceholderText("Max budget per user in team"), { target: { value: "2.5" } });
  fireEvent.change(screen.getByLabelText("Metadata"), { target: { value: '{"office":"Oslo"}' } });
  await user.click(await screen.findByRole("button", { name: "Save Changes" }));
  await waitFor(() => expect(done).toHaveBeenCalledOnce());
  const members = [
    { user_id: "ann", user_email: "ann@example.org", role: "user" },
    { user_id: "ben", user_email: null, role: "user" },
  ];
  expect(calls).toEqual([
    post(
      update,
      all
        ? { all_users: true, user_updates: patch }
        : {
            users: [
              { user_id: "ann", ...patch },
              { user_id: "ben", ...patch },
            ],
          },
    ),
    post(assign, all ? { team_id: "core", all_users: true } : { team_id: "core", members, max_budget_in_team: 2.5 }),
  ]);
  const message = all ? "Updated all users (2 total)" : "Updated 2 user(s)";
  expect(toast.success).toHaveBeenCalledWith(message + ". Added users to 1 team(s) (1 total additions)");
});

it("preserves the per-row outcomes and counts and refuses an empty selection", async () => {
  const calls = recordRequests(({ path }) => Response.json(path === update ? updates : additions));
  await expect(userBulkUpdateUserCall(token, patch, [])).rejects.toThrow("Must provide either userIds");
  expect(await userBulkUpdateUserCall(token, patch, ["ann", "ben"])).toEqual(updates);
  const members = [
    { user_id: "ann", role: "user" },
    { user_id: "ben", role: "user" },
  ];
  expect(await teamBulkMemberAddCall(token, "core", members, 0)).toEqual(additions);
  expect(calls).toEqual([
    post(update, {
      users: [
        { user_id: "ann", ...patch },
        { user_id: "ben", ...patch },
      ],
    }),
    post(assign, { team_id: "core", members, max_budget_in_team: 0 }),
  ]);
});
