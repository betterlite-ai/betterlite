import json
from typing import Final, TypedDict

from fastapi import HTTPException
from litellm.proxy.a2a.agent_card import (
    SUPPORTED_A2A_PROTOCOL_VERSIONS as SUPPORTED_VERSIONS,
)
from litellm.proxy.a2a.agent_card import (
    merge_agent_card,
    normalize_protocol_version,
)
from pydantic import JsonValue, TypeAdapter


class Input(TypedDict):
    upstream: dict[str, JsonValue]
    agent_id: str
    proxy_base: str
    agent_name: str


NAME: Final[TypeAdapter[str | None]] = TypeAdapter(str | None)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


def validate_protocol_version(upstream: dict[str, JsonValue]) -> None:
    version = upstream.get("protocolVersion")
    if version is not None and normalize_protocol_version(version) is None:
        supported = ", ".join(SUPPORTED_VERSIONS)
        raise HTTPException(
            status_code=400,
            detail=f"Unsupported protocolVersion '{version}'. Supported versions: {supported}.",
        )


def run(value: Input) -> JsonValue:
    validate_protocol_version(value["upstream"])
    card_name = NAME.validate_python(value["upstream"].get("name"))
    merged = merge_agent_card(
        value["upstream"],
        proxy_url=f"{value['proxy_base']}/a2a/{value['agent_id']}",
        proxy_base_url=value["proxy_base"],
        name=card_name or value["agent_name"],
    )
    return JSON.validate_json(json.dumps(merged))
