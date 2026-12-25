import json
from typing import Final, NotRequired

from litellm.proxy._types import LiteLLM_UserTable
from litellm.proxy.management_endpoints.scim.scim_v2 import (
    _apply_patch_ops,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/scim/scim_v2.py#L2136
)
from litellm.types.proxy.management_endpoints.scim_v2 import SCIMPatchOp
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)


class Input(TypedDict):
    teams: list[str]
    metadata: dict[str, JsonValue]
    patch: dict[str, JsonValue]


class UserInput(TypedDict):
    user_id: str
    teams: list[str]
    metadata: dict[str, JsonValue]


class Output(TypedDict):
    user_alias: NotRequired[str | None]
    sso_user_id: NotRequired[str | None]
    metadata: dict[str, JsonValue]
    teams: list[str]


OUTPUT: Final[TypeAdapter[Output]] = TypeAdapter(Output)


def run(input_value: Input) -> JsonValue:
    user_fields = UserInput(
        user_id="subject",
        teams=input_value["teams"],
        metadata=input_value["metadata"],
    )
    user = USER.validate_json(json.dumps(user_fields))
    patch = SCIMPatchOp.model_validate(input_value["patch"])
    updates, teams = _apply_patch_ops(user, patch)
    updates["teams"] = sorted(teams)
    result = OUTPUT.validate_json(json.dumps(updates))
    return JSON.validate_python(result)
