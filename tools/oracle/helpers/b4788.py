from collections.abc import Mapping
from typing import Literal, TypeAlias, TypedDict

from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.agent_endpoints.a2a_endpoints import (
    _caller_identity_headers,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/agent_endpoints/a2a_endpoints.py#L148-L163
    _forwarding_headers,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/agent_endpoints/a2a_endpoints.py#L175-L191
    _jsonrpc_error,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/agent_endpoints/a2a_endpoints.py#L194-L208
    _validate_push_notification_url,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/agent_endpoints/a2a_endpoints.py#L135-L145
)
from litellm.types.agents import AgentCaller
from pydantic import JsonValue, TypeAdapter


class JsonrpcErrorCall(TypedDict):
    operation: Literal["jsonrpc_error"]
    request_id: JsonValue
    code: int
    message: str


class CallerIds(TypedDict):
    user_id: str | None
    team_id: str | None


class CallerIdentityCall(TypedDict):
    operation: Literal["caller_identity_headers"]
    agent_caller: CallerIds | None
    user_id: str | None
    team_id: str | None


class ForwardingCall(TypedDict):
    operation: Literal["forwarding_headers"]
    caller_identity: list[tuple[str, str]]
    trace_id: str | None
    agent_extra_headers: list[tuple[str, str]] | None
    backend_auth: list[tuple[str, str]] | None


class PushUrlCall(TypedDict):
    operation: Literal["validate_push_url"]
    url: str


Input: TypeAlias = JsonrpcErrorCall | CallerIdentityCall | ForwardingCall | PushUrlCall

JSON: TypeAdapter[JsonValue] = TypeAdapter(JsonValue)


def header_pairs(headers: Mapping[str, str]) -> JsonValue:
    pairs: list[list[str]] = [[name, value] for name, value in headers.items()]
    return JSON.validate_python(pairs)


def jsonrpc_error(call: JsonrpcErrorCall) -> JsonValue:
    response = _jsonrpc_error(call["request_id"], call["code"], call["message"])
    return JSON.validate_json(bytes(response.body))


def caller_identity_headers(call: CallerIdentityCall) -> JsonValue:
    key = UserAPIKeyAuth(user_id=call["user_id"], team_id=call["team_id"])
    caller = call["agent_caller"]
    if caller is not None:
        key.agent_caller = AgentCaller(user_id=caller["user_id"], team_id=caller["team_id"])
    return header_pairs(_caller_identity_headers(key))


def optional_headers(pairs: list[tuple[str, str]] | None) -> dict[str, str] | None:
    if pairs is None:
        return None
    return dict(pairs)


def forwarding_headers(call: ForwardingCall) -> JsonValue:
    request_data: dict[str, str] = {}
    trace_id = call["trace_id"]
    if trace_id is not None:
        request_data["litellm_trace_id"] = trace_id
    merged = _forwarding_headers(
        dict(call["caller_identity"]),
        request_data,
        optional_headers(call["agent_extra_headers"]),
        optional_headers(call["backend_auth"]),
    )
    if merged is None:
        return None
    return header_pairs(merged)


def validate_push_url(call: PushUrlCall) -> JsonValue:
    _validate_push_notification_url(call["url"])
    return None


def run(input_value: Input) -> JsonValue:
    if input_value["operation"] == "jsonrpc_error":
        return jsonrpc_error(input_value)
    if input_value["operation"] == "caller_identity_headers":
        return caller_identity_headers(input_value)
    if input_value["operation"] == "forwarding_headers":
        return forwarding_headers(input_value)
    return validate_push_url(input_value)
