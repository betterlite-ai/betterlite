import json
from typing_extensions import Final, NotRequired, TypedDict

from litellm.proxy._types import LiteLLM_UserTable
from litellm.proxy.management_endpoints.scim.scim_v2 import (
    _apply_patch_ops,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/scim/scim_v2.py#L2136
)
from litellm.types.proxy.management_endpoints.scim_v2 import SCIMPatchOp
from pydantic import JsonValue, TypeAdapter

USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Input(TypedDict):
    teams: list[str]
    metadata: dict[str, JsonValue]
    patch: dict[str, JsonValue]


class UserInput(TypedDict):
    user_id: str
    teams: list[str]
    metadata: dict[str, JsonValue]


class Updates(TypedDict):
    user_alias: NotRequired[str | None]
    sso_user_id: NotRequired[str | None]
    metadata: dict[str, JsonValue]


UPDATES: Final[TypeAdapter[Updates]] = TypeAdapter(Updates)
USER_INPUT: Final[TypeAdapter[UserInput]] = TypeAdapter(UserInput)
TEAM_IDS: Final[TypeAdapter[set[str]]] = TypeAdapter(set[str])
TEAM_OUTPUT: Final[TypeAdapter[list[JsonValue]]] = TypeAdapter(list[JsonValue])


def run(input_value: Input) -> JsonValue:
    user_fields: UserInput = USER_INPUT.validate_python(
        {
            "user_id": "subject",
            "teams": input_value["teams"],
            "metadata": input_value["metadata"],
        }
    )
    user = USER.validate_json(json.dumps(user_fields))
    patch = SCIMPatchOp.model_validate(input_value["patch"])
    updates, teams = _apply_patch_ops(user, patch)
    typed_updates: Updates = UPDATES.validate_json(json.dumps(updates))
    team_set: set[str] = TEAM_IDS.validate_python(teams)
    ordered_teams: list[str] = sorted(team_set)
    typed_teams = TEAM_OUTPUT.validate_python(ordered_teams)
    result: dict[str, JsonValue] = {**typed_updates, "teams": typed_teams}
    return JSON.validate_python(result)
