import json
from types import SimpleNamespace
from typing import Literal, NotRequired, TypedDict, cast

from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.team import Member
from litellm.proxy.management_endpoints.team_endpoints import TeamMemberBudgetHandler
from litellm.proxy.management_helpers import bulk_team_member_budgets
from litellm.types.proxy.management_endpoints.team_endpoints import TeamMemberBudgetPatch
from pydantic import JsonValue


class MemberDict(TypedDict):
    user_id: NotRequired[str]
    user_email: NotRequired[str]
    role: Literal["admin", "user"]

class MembershipDict(TypedDict):
    user_id: str
    team_id: str
    budget_id: str | None
    litellm_budget_table: dict[str, JsonValue] | None

class StripCall(TypedDict):
    op: Literal["strip_system_managed_metadata_keys"]
    metadata: NotRequired[dict[str, JsonValue] | None]

class PresenceCall(TypedDict):
    op: Literal["should_create_budget"]
    team_member_budget: NotRequired[float | None]
    team_member_rpm_limit: NotRequired[int | None]
    team_member_tpm_limit: NotRequired[int | None]
    team_member_budget_duration: NotRequired[str | None]

class RosterCall(TypedDict):
    op: Literal["roster_user_id"]
    user_id: NotRequired[str | None]
    user_email: NotRequired[str | None]
    roster: list[MemberDict]

class ResultCall(TypedDict):
    op: Literal["result"]
    reference: dict[str, JsonValue]
    user_id: NotRequired[str | None]
    error: NotRequired[str | None]
    budgets: dict[str, JsonValue]
    team_default_max_budget: NotRequired[float | None]

class AuditCall(TypedDict):
    op: Literal["limits_audit_value"]
    memberships: list[MembershipDict]

def audit_row(value: MembershipDict) -> SimpleNamespace:
    budget_value = value["litellm_budget_table"]
    return SimpleNamespace(
        user_id=value["user_id"],
        budget_id=value["budget_id"],
        litellm_budget_table=(
            None
            if budget_value is None
            else SimpleNamespace(
                max_budget=budget_value["max_budget"],
                tpm_limit=budget_value["tpm_limit"],
                rpm_limit=budget_value["rpm_limit"],
                budget_duration=budget_value["budget_duration"],
                budget_reset_at=None,
                allowed_models=budget_value["allowed_models"],
            )
        ),
    )

def run(input_value: StripCall | PresenceCall | RosterCall | ResultCall | AuditCall) -> JsonValue:
    match input_value["op"]:
        case "strip_system_managed_metadata_keys":
            TeamMemberBudgetHandler.strip_system_managed_metadata_keys(input_value.get("metadata"))  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L516-L521
            return input_value.get("metadata")
        case "should_create_budget":
            return TeamMemberBudgetHandler.should_create_budget(
                team_member_budget=input_value.get("team_member_budget"),
                team_member_rpm_limit=input_value.get("team_member_rpm_limit"),
                team_member_tpm_limit=input_value.get("team_member_tpm_limit"),
                team_member_budget_duration=input_value.get("team_member_budget_duration"),
            )
        case "roster_user_id":
            patch = TeamMemberBudgetPatch(
                user_id=input_value.get("user_id"), user_email=input_value.get("user_email")
            )
            members = [Member.model_validate(member) for member in input_value["roster"]]
            return bulk_team_member_budgets._roster_user_id(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L68-L72
                patch,
                members,
            )
        case "result":
            budget_of = {
                user_id: LiteLLM_BudgetTable.model_validate(budget)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/budget.py#L16
                for user_id, budget in input_value["budgets"].items()
            }
            outcome = bulk_team_member_budgets._result(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L137-L165
                TeamMemberBudgetPatch.model_validate(input_value["reference"]),
                input_value.get("user_id"),
                input_value.get("error"),
                budget_of,  # type: ignore[arg-type]  # pyright: ignore[reportArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L137-L165
                input_value.get("team_default_max_budget"),
            )
            return cast(JsonValue, outcome.model_dump(mode="json"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/proxy/management_endpoints/team_endpoints.py#L189-L203
        case "limits_audit_value":
            rows = [audit_row(row) for row in input_value["memberships"]]
            serialized = bulk_team_member_budgets._limits_audit_value(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L128-L134
                rows,  # pyright: ignore[reportArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L128-L134
            )
            return cast(JsonValue, json.loads(serialized))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L128-L134
    raise ValueError(f"unsupported team_member_budgets op {input_value['op']}")
