from typing import Final, Literal, NotRequired, TypedDict

from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import LiteLLM_OrganizationTableWithMembers as OrganizationWithMembers
from litellm.proxy.management_endpoints import team_endpoints
from litellm.router import Router
from pydantic import JsonValue, TypeAdapter


class Tag(TypedDict):
    function: str


class ValidateCall(TypedDict):
    function: Literal["validate_team_org_change"]
    team: JsonValue
    organization: JsonValue
    is_proxy_admin: NotRequired[bool]


class MemberIdsCall(TypedDict):
    function: Literal["member_user_ids"]
    members_with_roles: list[dict[str, JsonValue]]


class Input(TypedDict):
    calls: list[JsonValue]


TAG: Final = TypeAdapter(Tag)
VALIDATE_CALL: Final = TypeAdapter(ValidateCall)
MEMBER_IDS_CALL: Final = TypeAdapter(MemberIdsCall)
TEAM: Final = TypeAdapter(LiteLLM_TeamTable)
ORGANIZATION: Final = TypeAdapter(OrganizationWithMembers)
MEMBER_ROWS: Final = TypeAdapter(list[dict[str, object]])


def validate_answer(call: ValidateCall) -> JsonValue:
    team = TEAM.validate_python(call["team"])
    organization = ORGANIZATION.validate_python(call["organization"])
    router = Router(model_list=[])
    admin_flag = call.get("is_proxy_admin")
    return team_endpoints.validate_team_org_change(
        team=team,
        organization=organization,
        llm_router=router,
        is_proxy_admin=admin_flag if admin_flag is not None else False,
    )


def member_ids_answer(call: MemberIdsCall) -> JsonValue:
    rows = MEMBER_ROWS.validate_python(call["members_with_roles"])
    ids = team_endpoints._member_user_ids(rows)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L2074-L2080
    return list(ids)


def answer(call: JsonValue) -> JsonValue:
    function = TAG.validate_python(call)["function"]
    if function == "validate_team_org_change":
        return validate_answer(VALIDATE_CALL.validate_python(call))
    if function == "member_user_ids":
        return member_ids_answer(MEMBER_IDS_CALL.validate_python(call))
    raise ValueError(f"unknown function {function}")


def run(input_value: Input) -> JsonValue:
    answers: list[JsonValue] = [answer(call) for call in input_value["calls"]]
    return {"calls": answers}
