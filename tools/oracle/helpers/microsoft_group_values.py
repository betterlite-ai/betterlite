import asyncio
from typing import NotRequired, TypedDict, cast

import litellm
from litellm.proxy._types import NewTeamRequest
from litellm.proxy.management_endpoints import ui_sso
from litellm.types.proxy.management_endpoints.ui_sso import DefaultTeamSSOParams
from pydantic import JsonValue

PROJECTED = (
    "team_id",
    "team_alias",
    "organization_id",
    "team_member_permissions",
    "models",
    "tpm_limit",
    "rpm_limit",
    "max_budget",
    "budget_duration",
)


class Input(TypedDict):
    function: str
    page: NotRequired[dict[str, JsonValue]]
    default_team_params: NotRequired[dict[str, JsonValue]]
    team_id: NotRequired[str]
    team_name: NotRequired[str | None]
    params: NotRequired[dict[str, JsonValue]]


def required(value: str | None, function: str, name: str) -> str:
    if value is None:
        raise ValueError(f"the {function} function needs a {name}")
    return value


def projection(request: NewTeamRequest) -> JsonValue:
    dumped = cast(dict[str, JsonValue], request.model_dump())  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L2164-L2205
    return {name: dumped.get(name) for name in PROJECTED}


def graph_projection(input_value: Input) -> JsonValue:
    page = input_value.get("page")
    if page is None:
        raise ValueError("the graph_projection function needs a page")
    response = asyncio.run(ui_sso.MicrosoftSSOHandler._cast_graph_api_response_dict(response=page))  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/ui_sso.py#L4530-L4556
    group_ids = ui_sso.MicrosoftSSOHandler._get_group_ids_from_graph_api_response(response=response)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/ui_sso.py#L4519-L4528
    return cast(JsonValue, {"response": response, "group_ids": group_ids})  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/proxy/management_endpoints/ui_sso.py#L42-L47


def dictionary_defaults(input_value: Input) -> JsonValue:
    defaults = input_value.get("default_team_params")
    if defaults is None:
        raise ValueError("the dictionary_defaults function needs default_team_params")
    team_id = required(input_value.get("team_id"), "dictionary_defaults", "team_id")
    team_name = input_value.get("team_name")
    request = NewTeamRequest(team_id=team_id, team_alias=team_name)
    overlaid = ui_sso.MicrosoftSSOHandler._cast_and_deepcopy_litellm_default_team_params(default_team_params=defaults, team_request=request, litellm_team_id=team_id, litellm_team_name=team_name)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/ui_sso.py#L3356-L3439
    return projection(overlaid)


def typed_defaults(input_value: Input) -> JsonValue:
    params = input_value.get("params")
    if params is None:
        raise ValueError("the typed_defaults function needs params")
    team_id = required(input_value.get("team_id"), "typed_defaults", "team_id")
    team_name = input_value.get("team_name")
    typed = DefaultTeamSSOParams.model_validate(params)
    litellm.default_team_params = typed
    try:
        request = NewTeamRequest(team_id=team_id, team_alias=team_name)
        overlaid = ui_sso.MicrosoftSSOHandler._cast_and_deepcopy_litellm_default_team_params(default_team_params=typed, team_request=request, litellm_team_id=team_id, litellm_team_name=team_name)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/ui_sso.py#L3356-L3439
    finally:
        litellm.default_team_params = None
    return projection(overlaid)


def run(input_value: Input) -> JsonValue:
    function = input_value["function"]
    if function == "graph_projection":
        return graph_projection(input_value)
    if function == "dictionary_defaults":
        return dictionary_defaults(input_value)
    if function == "typed_defaults":
        return typed_defaults(input_value)
    raise ValueError(f"unsupported microsoft_group_values function {function}")
