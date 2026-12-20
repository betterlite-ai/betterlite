from typing import Final, Literal, NotRequired, TypedDict

from litellm.models.team import LiteLLM_TeamTable, Member
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints.team_endpoints import (
    _member_already_in_team,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L2948-L2953
    _resolve_member_identity,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L2916-L2945
    _validate_member_user_id_provisioning,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L3120-L3153
)
from pydantic import JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)


class ResolveCall(TypedDict):
    op: Literal["resolve_member_identity"]
    member: dict[str, JsonValue]
    updated_users: list[dict[str, JsonValue]]


class RosterCall(TypedDict):
    op: Literal["member_already_in_team"]
    member: dict[str, JsonValue]
    members_with_roles: list[dict[str, JsonValue]]


class ProvisioningCall(TypedDict):
    op: Literal["validate_member_user_id_provisioning"]
    members: list[dict[str, JsonValue]]
    existing_user_ids: list[str]
    user_role: NotRequired[str]


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    operation = TypeAdapter(str).validate_python(input_value.get("op"))
    match operation:
        case "resolve_member_identity":
            return resolve_answer(TypeAdapter(ResolveCall).validate_python(input_value))
        case "member_already_in_team":
            return roster_answer(TypeAdapter(RosterCall).validate_python(input_value))
        case "validate_member_user_id_provisioning":
            return provisioning_answer(TypeAdapter(ProvisioningCall).validate_python(input_value))
        case _:
            raise ValueError(f"unknown member_identity operation: {operation}")


def resolve_answer(call: ResolveCall) -> JsonValue:
    member = TypeAdapter(Member).validate_python(call["member"])
    updated_users = TypeAdapter(list[LiteLLM_UserTable]).validate_python(call["updated_users"])
    resolved = _resolve_member_identity(member, updated_users)
    return JSON.validate_json(resolved.model_dump_json())


def roster_answer(call: RosterCall) -> JsonValue:
    member = TypeAdapter(Member).validate_python(call["member"])
    roster = TypeAdapter(list[Member]).validate_python(call["members_with_roles"])
    team = LiteLLM_TeamTable(team_id="case-team", members_with_roles=roster)
    return JSON.validate_python(_member_already_in_team(member, team))


def provisioning_answer(call: ProvisioningCall) -> JsonValue:
    members = TypeAdapter(list[Member]).validate_python(call["members"])
    role = call.get("user_role")
    caller = UserAPIKeyAuth(user_role=None if role is None else LitellmUserRoles(role))
    _validate_member_user_id_provisioning(members, frozenset(call["existing_user_ids"]), caller)
    return None
