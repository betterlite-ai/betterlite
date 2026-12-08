import json
from types import MappingProxyType, SimpleNamespace
from typing import Literal, NotRequired, TypeAlias, TypedDict, cast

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


class PatchDict(TypedDict):
    user_id: NotRequired[str]
    user_email: NotRequired[str]
    max_budget_in_team: NotRequired[float]
    tpm_limit: NotRequired[int]
    rpm_limit: NotRequired[int]
    budget_duration: NotRequired[str]
    allowed_models: NotRequired[list[str]]


class BudgetDict(TypedDict):
    budget_id: str | None
    max_budget: float | None
    tpm_limit: int | None
    rpm_limit: int | None
    budget_duration: str | None
    allowed_models: list[str]


class MembershipDict(TypedDict):
    user_id: str
    team_id: str
    budget_id: str | None
    litellm_budget_table: BudgetDict | None


class StripCall(TypedDict):
    op: Literal["strip_system_managed_metadata_keys"]
    metadata: dict[str, JsonValue] | None


class PresenceCall(TypedDict):
    op: Literal["should_create_budget"]
    team_member_budget: NotRequired[float | None]
    team_member_rpm_limit: NotRequired[int | None]
    team_member_tpm_limit: NotRequired[int | None]
    team_member_budget_duration: NotRequired[str | None]


class RosterCall(TypedDict):
    op: Literal["roster_user_id"]
    user_id: str | None
    user_email: str | None
    roster: list[MemberDict]


class ResultCall(TypedDict):
    op: Literal["result"]
    patch: PatchDict
    user_id: str | None
    error: str | None
    budgets: dict[str, BudgetDict]
    team_default_max_budget: float | None


class AuditCall(TypedDict):
    op: Literal["limits_audit_value"]
    memberships: list[MembershipDict]


Input: TypeAlias = StripCall | PresenceCall | RosterCall | ResultCall | AuditCall


def strip_metadata(metadata: dict[str, JsonValue] | None) -> dict[str, JsonValue] | None:
    TeamMemberBudgetHandler.strip_system_managed_metadata_keys(metadata)
    return metadata


def budget_table(value: BudgetDict) -> LiteLLM_BudgetTable:
    return LiteLLM_BudgetTable(
        budget_id=value["budget_id"],
        max_budget=value["max_budget"],
        tpm_limit=value["tpm_limit"],
        rpm_limit=value["rpm_limit"],
        budget_duration=value["budget_duration"],
        allowed_models=value["allowed_models"],
    )


def audit_budget(value: BudgetDict) -> SimpleNamespace:
    return SimpleNamespace(
        max_budget=value["max_budget"],
        tpm_limit=value["tpm_limit"],
        rpm_limit=value["rpm_limit"],
        budget_duration=value["budget_duration"],
        budget_reset_at=None,
        allowed_models=value["allowed_models"],
    )


def audit_row(value: MembershipDict) -> SimpleNamespace:
    budget_value = value["litellm_budget_table"]
    budget = None if budget_value is None else audit_budget(budget_value)
    return SimpleNamespace(
        user_id=value["user_id"],
        budget_id=value["budget_id"],
        litellm_budget_table=budget,
    )


def run(input_value: Input) -> JsonValue:
    match input_value["op"]:
        case "strip_system_managed_metadata_keys":
            return strip_metadata(input_value["metadata"])
        case "should_create_budget":
            return TeamMemberBudgetHandler.should_create_budget(
                team_member_budget=input_value.get("team_member_budget"),
                team_member_rpm_limit=input_value.get("team_member_rpm_limit"),
                team_member_tpm_limit=input_value.get("team_member_tpm_limit"),
                team_member_budget_duration=input_value.get("team_member_budget_duration"),
            )
        case "roster_user_id":
            patch = TeamMemberBudgetPatch.model_validate(
                {"user_id": input_value["user_id"], "user_email": input_value["user_email"]}
            )
            members = [Member.model_validate(member) for member in input_value["roster"]]
            return bulk_team_member_budgets._roster_user_id(  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L68-L72
                patch,
                members,
            )
        case "result":
            patch = TeamMemberBudgetPatch.model_validate(input_value["patch"])
            budget_of = MappingProxyType(
                {
                    user_id: budget_table(budget)
                    for user_id, budget in input_value["budgets"].items()
                }
            )
            outcome = bulk_team_member_budgets._result(  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L137-L165
                patch,
                input_value["user_id"],
                input_value["error"],
                budget_of,  # type: ignore[arg-type]  # pyright: ignore[reportArgumentType]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L137-L165
                input_value["team_default_max_budget"],
            )
            return cast(JsonValue, outcome.model_dump(mode="json"))  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/proxy/management_endpoints/team_endpoints.py#L189-L203
        case "limits_audit_value":
            rows = [audit_row(row) for row in input_value["memberships"]]
            serialized = bulk_team_member_budgets._limits_audit_value(  # noqa: E501, SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L128-L134
                rows,  # type: ignore[arg-type]  # pyright: ignore[reportArgumentType]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L128-L134
            )
            return cast(JsonValue, json.loads(serialized))  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_team_member_budgets.py#L128-L134
    raise ValueError(f"unsupported team_member_budgets op {input_value['op']}")
