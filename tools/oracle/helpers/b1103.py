import asyncio
import json
from collections.abc import Awaitable, Callable
from datetime import UTC, datetime
from typing import Final, TypeAlias, TypedDict, cast
from urllib.parse import urlsplit

import litellm
from litellm.proxy import litellm_pre_call_utils, proxy_server
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.policy_engine.attachment_registry import get_attachment_registry
from litellm.proxy.policy_engine.policy_registry import get_policy_registry
from litellm.types.utils import CredentialItem
from pydantic import JsonValue, TypeAdapter
from starlette.datastructures import QueryParams
from starlette.requests import Request
from starlette.types import Scope
from typing_extensions import override


class RequestSpec(TypedDict):
    method: str
    url: str
    route: str
    query: list[tuple[str, str]]
    query_unavailable: bool
    headers: list[tuple[str, str]]
    client_host: str | None
    received_at: float


class CredentialSpec(TypedDict):
    credential_name: str
    credential_values: dict[str, JsonValue]


class Call(TypedDict):
    data: dict[str, JsonValue]
    request: RequestSpec
    principal: dict[str, JsonValue]
    via_virtual_key: bool
    version: str | None
    general_settings: dict[str, JsonValue] | None
    litellm_settings: dict[str, JsonValue]
    carried_budget: dict[str, JsonValue]
    credentials: list[CredentialSpec]
    policies: dict[str, dict[str, JsonValue]]


class Input(TypedDict):
    calls: list[Call]


class Answer(TypedDict):
    calls: list[JsonValue]


class UnavailableQueryRequest(Request):
    @property
    @override
    def query_params(self) -> QueryParams:
        raise KeyError("query_params")


PolicyConfig: TypeAlias = dict[str, object]
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
METADATA: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
POLICIES: Final[TypeAdapter[dict[str, PolicyConfig]]] = TypeAdapter(dict[str, PolicyConfig])
TEXT_LIST: Final[TypeAdapter[list[str]]] = TypeAdapter(list[str])
AUTH: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
INTAKE: Final = cast(Callable[[dict[str, JsonValue], Request, UserAPIKeyAuth, proxy_server.ProxyConfig, dict[str, JsonValue] | None, str | None], Awaitable[dict[str, JsonValue]]], litellm_pre_call_utils.add_litellm_data_to_request)  # noqa: E501  # pyright: ignore[reportUnknownArgumentType, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/litellm_pre_call_utils.py#L1993-L2000


def module_flag(settings: dict[str, JsonValue], name: str) -> JsonValue:
    value = settings.get(name)
    return False if value is None else value


def apply_module_settings(
    settings: dict[str, JsonValue], credentials: list[CredentialSpec]
) -> None:
    forward = module_flag(settings, "forward_llm_provider_auth_headers")
    object.__setattr__(litellm, "forward_llm_provider_auth_headers", forward)
    overwrite = module_flag(settings, "overwrite_user_with_key_hash")
    object.__setattr__(litellm, "overwrite_user_with_key_hash", overwrite)
    turn_off = module_flag(settings, "turn_off_message_logging")
    object.__setattr__(litellm, "turn_off_message_logging", turn_off)
    enabled = settings.get("enable_model_config_credential_overrides")
    litellm.enable_model_config_credential_overrides = enabled is True
    items: list[CredentialItem] = []
    for item in credentials:
        info: dict[str, JsonValue] = {}
        items.append(
            CredentialItem(
                credential_name=item["credential_name"],
                credential_info=info,
                credential_values=item["credential_values"],
            )
        )
    litellm.credential_list = items
    proxy_server.premium_user = True


def install_policies(policies: dict[str, dict[str, JsonValue]]) -> None:
    registry = get_policy_registry()
    registry.clear()
    registry.load_policies(POLICIES.validate_python(policies))
    get_attachment_registry().clear()


# LiteLLM builds these lists from sets, so sorting both answers compares membership
def sort_set_lists(slot: dict[str, JsonValue]) -> None:
    guardrails = slot.get("guardrails")
    if guardrails is not None:
        names: list[str] = sorted(TEXT_LIST.validate_python(guardrails))
        slot["guardrails"] = JSON.validate_python(names)
    applied = slot.get("applied_policies")
    if applied is not None:
        applied_names: list[str] = sorted(TEXT_LIST.validate_python(applied))
        slot["applied_policies"] = JSON.validate_python(applied_names)


def scope_for(spec: RequestSpec) -> Scope:
    parts = urlsplit(spec["url"])
    hostname = parts.hostname if parts.hostname is not None else "proxy.local"
    port = parts.port if parts.port is not None else 80
    client = (spec["client_host"], 0) if spec["client_host"] is not None else None
    received_at = datetime.fromtimestamp(spec["received_at"], UTC)
    return {
        "type": "http",
        "scheme": parts.scheme,
        "method": spec["method"],
        "path": parts.path,
        "query_string": parts.query.encode(),
        "headers": [
            (name.encode(), value.encode()) for name, value in spec["headers"]
        ],
        "server": (hostname, port),
        "client": client,
        "state": {"litellm_received_at": received_at},
    }


def request_for(spec: RequestSpec) -> Request:
    scope = scope_for(spec)
    if spec["query_unavailable"]:
        return UnavailableQueryRequest(scope)
    return Request(scope)


def proxy_config_for(settings: dict[str, JsonValue]) -> proxy_server.ProxyConfig:
    config = proxy_server.ProxyConfig()
    config.update_config_state({"litellm_settings": settings})
    return config


async def run_call(call: Call) -> JsonValue:
    spec = call["request"]
    request = request_for(spec)
    apply_module_settings(call["litellm_settings"], call["credentials"])
    install_policies(call["policies"])
    auth = AUTH.validate_python(call["principal"])
    auth.via_virtual_key = call["via_virtual_key"]
    data: dict[str, JsonValue] = dict(call["data"])
    # the chat route selects the metadata slot, and the callable mutates this same object
    slot: dict[str, JsonValue] = METADATA.validate_python(data.get("metadata"))
    data["metadata"] = slot
    returned: dict[str, JsonValue] = await INTAKE(
        data,
        request,
        auth,
        proxy_config_for(call["litellm_settings"]),
        call["general_settings"],
        call["version"],
    )
    # Normalize the model and receive timestamp for JSON output.
    slot.pop("user_api_key_auth", None)
    slot["litellm_received_at"] = spec["received_at"]
    sort_set_lists(slot)
    # the callable leaves tuples where JSON has arrays
    encoded: str = json.dumps(returned)
    return JSON.validate_json(encoded)


async def run_calls(input_value: Input) -> Answer:
    calls = [await run_call(call) for call in input_value["calls"]]
    return Answer(calls=calls)


def run(input_value: Input) -> JsonValue:
    answer: Answer = asyncio.run(run_calls(input_value))
    return JSON.validate_python(answer)
