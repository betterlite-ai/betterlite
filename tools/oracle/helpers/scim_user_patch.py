from typing import Final, TypedDict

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


def run(input_value: Input) -> JsonValue:
    user = USER.validate_python(
        {
            "user_id": "subject",
            "teams": input_value["teams"],
            "metadata": input_value["metadata"],
        }
    )
    patch = SCIMPatchOp.model_validate(input_value["patch"])
    updates, teams = _apply_patch_ops(user, patch)
    return JSON.validate_python({**updates, "teams": sorted(teams)})
