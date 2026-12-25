from typing import TypedDict

import litellm
from litellm.proxy.management_helpers.utils import get_new_internal_user_defaults
from pydantic import JsonValue, TypeAdapter


class Input(TypedDict):
    user_id: str
    user_email: str | None
    default_internal_user_params: dict[str, JsonValue] | None
    max_internal_user_budget: float | None
    internal_user_budget_duration: str | None


def run(input_value: dict[str, JsonValue]) -> JsonValue:
    parsed = TypeAdapter(Input).validate_python(input_value)
    litellm.default_internal_user_params = parsed["default_internal_user_params"]
    litellm.max_internal_user_budget = parsed["max_internal_user_budget"]
    litellm.internal_user_budget_duration = parsed["internal_user_budget_duration"]
    defaults = get_new_internal_user_defaults(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/utils.py#L161-L177
        user_id=parsed["user_id"],
        user_email=parsed["user_email"],
    )
    return TypeAdapter(JsonValue).validate_python(defaults)
