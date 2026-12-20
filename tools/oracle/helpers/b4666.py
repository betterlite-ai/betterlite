from datetime import datetime
from typing import Literal, TypeAlias, TypedDict

from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _bridge_grant_from_token_response as grant,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L573
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _bridge_mint_error_response as error_response,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L649
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _BridgeMintReady as Ready,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L637
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _classify_upstream_lifetime as lifetime,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L551
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _finish_bridge_mint as finish_mint,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L894
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _key_resolution_failure_to_mint_error as mint_failure,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L734
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _refresh_key_failure_to_mint_error as refresh_failure,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L838
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _upstream_refresh_credential as refresh,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L936
)
from litellm.proxy._experimental.mcp_server.bridge_token_flow import (
    _upstream_rejection_to_mint_error as rejection,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L751
)
from litellm.proxy._experimental.mcp_server.outbound_credentials.bridge_credentials import (
    envelope_keys_from_master_key,
)
from litellm.proxy._experimental.mcp_server.outbound_credentials.envelope import (
    UpstreamTokenGrant,
    user_identity,
)
from litellm.types.mcp import MCPTransport
from litellm.types.mcp_server.mcp_server_manager import MCPServer
from pydantic import JsonValue, TypeAdapter
from starlette.responses import JSONResponse

ErrorName: TypeAlias = Literal[
    "no_identity", "jwt_client_policy_unsupported", "invalid_refresh",
    "identity_unavailable", "identity_faulted", "identity_unresolvable",
    "not_configured", "no_upstream_token", "upstream_token_expired",
    "upstream_lifetime_unrepresentable", "too_large",
]
Failure: TypeAlias = Literal["no_active_key", "unavailable", "faulted", "unresolvable"]


class LifetimeCall(TypedDict):
    function: Literal["classify_lifetime"]
    values: list[JsonValue]


class ResponseCall(TypedDict):
    function: Literal["grant_from_response", "refresh_credential"]
    responses: list[JsonValue]


class ErrorCall(TypedDict):
    function: Literal["error_response"]
    errors: list[ErrorName]


class LiftCall(TypedDict):
    function: Literal["lift_failure"]


class FinishCall(TypedDict):
    function: Literal["finish"]
    response: JsonValue
    now: str


Input: TypeAlias = LifetimeCall | ResponseCall | ErrorCall | LiftCall | FinishCall


def grant_result(value: JsonValue) -> JsonValue:
    result = grant(value)
    match result:
        case UpstreamTokenGrant():
            return {
                "access_token": result.access_token.get_secret_value(),
                "token_type": result.token_type,
                "refresh_token": None,
                "scope": result.scope,
                "expires_in": result.expires_in,
            }
        case "no_access_token" | "expired_lifetime":
            return result


def refresh_result(value: JsonValue) -> JsonValue:
    result = refresh(value)
    if result is None:
        return None
    return {
        "refresh_token": result.refresh_token.get_secret_value(),
        "scope": result.scope,
        "expires_in": result.expires_in,
    }


def rendered_error(error: ErrorName) -> JsonValue:
    result = error_response(error)
    return {
        "status": result.status_code,
        "body": TypeAdapter(JsonValue).validate_json(bytes(result.body)),
    }


def finish(call: FinishCall) -> JsonValue:
    ready = Ready(
        identity=user_identity("server", "user"),
        keys=envelope_keys_from_master_key("oracle-bridge-master"),
    )
    result = finish_mint(
        ready,
        MCPServer(server_id="server", name="server", transport=MCPTransport.http),
        call["response"],
        datetime.fromisoformat(call["now"]),
    )
    match result:
        case str():
            return result
        case JSONResponse():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/bridge_token_flow.py#L894-L933
            return TypeAdapter(JsonValue).validate_json(bytes(result.body))


def run(value: Input) -> JsonValue:
    match value["function"]:
        case "classify_lifetime":
            return [lifetime(item) for item in value["values"]]
        case "grant_from_response":
            return [grant_result(item) for item in value["responses"]]
        case "refresh_credential":
            return [refresh_result(item) for item in value["responses"]]
        case "error_response":
            return [rendered_error(item) for item in value["errors"]]
        case "lift_failure":
            failures: list[Failure] = [
                "no_active_key", "unavailable", "faulted", "unresolvable"
            ]
            return {
                "failures": [
                    {"mint": mint_failure(item), "refresh": refresh_failure(item)}
                    for item in failures
                ],
                "rejections": [rejection("no_access_token"), rejection("expired_lifetime")],
            }
        case "finish":
            return finish(value)
