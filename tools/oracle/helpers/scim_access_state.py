from typing import Final, Literal, TypedDict

from litellm.proxy._types import LiteLLM_UserTable
from litellm.proxy.management_endpoints.scim.scim_v2 import (
    _key_was_scim_blocked,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/scim/scim_v2.py#L994
    _scim_active_value,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/scim/scim_v2.py#L1081
    _user_scim_active,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/scim/scim_v2.py#L1091
)
from pydantic import JsonValue, TypeAdapter

Metadata = dict[str, JsonValue]
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)


class ActiveInput(TypedDict):
    operation: Literal["active"]
    metadata: Metadata | None


class UserActiveInput(TypedDict):
    operation: Literal["user_active"]
    user: Metadata


class KeyWasBlockedInput(TypedDict):
    operation: Literal["key_was_scim_blocked"]
    metadata: Metadata | None


Input = ActiveInput | UserActiveInput | KeyWasBlockedInput


def run(input_value: Input) -> bool | None:
    match input_value["operation"]:
        case "active":
            return _scim_active_value(input_value.get("metadata"))
        case "user_active":
            return _user_scim_active(USER.validate_python(input_value["user"]))
        case "key_was_scim_blocked":
            return _key_was_scim_blocked(input_value.get("metadata"))
