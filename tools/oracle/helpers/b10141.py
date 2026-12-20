import asyncio
from typing import Final, TypedDict

from litellm.models.team import LiteLLM_TeamTable, Member
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy._types import TeamMemberAddRequest
from litellm.proxy.management_endpoints.team_endpoints import (
    _update_team_members_list,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L2956-L2972
)
from pydantic import JsonValue, TypeAdapter

JSON: Final = TypeAdapter(JsonValue)


class MergeCall(TypedDict):
    request: dict[str, JsonValue]
    team: dict[str, JsonValue]
    updated_users: list[dict[str, JsonValue]]


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    call = TypeAdapter(MergeCall).validate_python(input_value)
    return merge_answer(call)


def merge_answer(call: MergeCall) -> JsonValue:
    request = TypeAdapter(TeamMemberAddRequest).validate_python(call["request"])
    team = TypeAdapter(LiteLLM_TeamTable).validate_python(call["team"])
    updated_users = TypeAdapter(list[LiteLLM_UserTable]).validate_python(call["updated_users"])
    asyncio.run(_update_team_members_list(request, team, updated_users))
    return JSON.validate_json(TypeAdapter(list[Member]).dump_json(team.members_with_roles))
