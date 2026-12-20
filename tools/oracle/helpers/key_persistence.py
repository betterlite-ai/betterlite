import re
from typing import Final, TypedDict

import litellm
from litellm.proxy.management_endpoints.key_management_endpoints import (
    metadata_json_with_limits,
)
from pydantic import JsonValue, TypeAdapter

_JSON: Final = TypeAdapter(JsonValue)
_ENCRYPTED: Final = re.compile("litellm_enc::[A-Za-z0-9+/=_-]*")
_MASKED: Final = "litellm_enc::<masked>"


class LimitsInput(TypedDict):
    salt_key: str
    metadata: dict[str, JsonValue] | None
    model_rpm_limit: dict[str, JsonValue] | None
    model_tpm_limit: dict[str, JsonValue] | None
    mcp_rpm_limit: dict[str, int] | None
    tag_rpm_limit: dict[str, int] | None
    guardrails: list[str] | None
    policies: list[str] | None
    prompts: list[str] | None


def run(input_value: LimitsInput) -> JsonValue:
    litellm.suppress_debug_info = True
    encoded = metadata_json_with_limits(
        input_value["metadata"],
        model_rpm_limit=input_value["model_rpm_limit"],
        model_tpm_limit=input_value["model_tpm_limit"],
        mcp_rpm_limit=input_value["mcp_rpm_limit"],
        tag_rpm_limit=input_value["tag_rpm_limit"],
        guardrails=input_value["guardrails"],
        policies=input_value["policies"],
        prompts=input_value["prompts"],
    )
    return _JSON.validate_json(_ENCRYPTED.sub(_MASKED, encoded))
