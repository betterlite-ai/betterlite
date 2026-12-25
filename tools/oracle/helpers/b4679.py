from typing import Literal, Required, TypeAlias, TypedDict

from fastapi import HTTPException
from litellm.proxy._experimental.mcp_server.auth.user_api_key_auth_mcp import (
    MCPRequestHandler,
)
from litellm.proxy._experimental.mcp_server.auth.user_api_key_auth_mcp import (
    _explicit_credential_matches_envelope as matches_envelope,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/auth/user_api_key_auth_mcp.py#L187
)
from litellm.proxy._experimental.mcp_server.auth.user_api_key_auth_mcp import (
    _is_litellm_auth_admission_error as admission_error,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/auth/user_api_key_auth_mcp.py#L176
)
from litellm.proxy._experimental.mcp_server.outbound_credentials.envelope import (
    EnvelopeIdentity,
)
from litellm.proxy._types import ProxyException, UserAPIKeyAuth


class KeyFields(TypedDict, total=False):
    token: str | None
    user_id: str | None
    blocked: bool | None
    expires: str | None


class Headers(TypedDict):
    oauth2_headers: dict[str, str]
    raw_headers: list[tuple[str, str]]
    mcp_auth_header: str | None
    mcp_server_auth_headers: dict[str, dict[str, str]]


class Identity(TypedDict):
    server_id: str
    subject_type: Literal["key_hash", "user_id"]
    subject: str


class Shape(TypedDict):
    operation: Literal["shape"]
    value: str | None


class Scrub(TypedDict):
    operation: Literal["scrub"]
    admitted: bool
    headers: Headers


class Active(TypedDict):
    operation: Literal["active"]
    key: KeyFields


class Envelope(TypedDict):
    operation: Literal["envelope"]
    key: KeyFields
    presented: str
    identity: Identity


class ErrorCode(TypedDict, total=False):
    operation: Required[Literal["error"]]
    status: int | None
    code: str | None


Input: TypeAlias = Shape | Scrub | Active | Envelope | ErrorCode


def auth_of(fields: KeyFields) -> UserAPIKeyAuth:
    return UserAPIKeyAuth(
        token=fields.get("token"),
        user_id=fields.get("user_id"),
        blocked=fields.get("blocked"),
        expires=fields.get("expires"),
    )


def scrub(input_value: Scrub) -> Headers:
    headers = input_value["headers"]
    oauth2, raw, mcp, servers = MCPRequestHandler._scrub_gateway_admission_credentials(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/auth/user_api_key_auth_mcp.py#L640
        admitted=input_value["admitted"],
        oauth2_headers=headers["oauth2_headers"],
        raw_headers=dict(headers["raw_headers"]),
        mcp_auth_header=headers["mcp_auth_header"],
        mcp_server_auth_headers=headers["mcp_server_auth_headers"],
    )
    return {
        "oauth2_headers": {} if oauth2 is None else oauth2,
        "raw_headers": list(raw.items()),
        "mcp_auth_header": mcp,
        "mcp_server_auth_headers": {} if servers is None else servers,
    }


def run(input_value: Input) -> bool | Headers:
    match input_value["operation"]:
        case "shape":
            return MCPRequestHandler._is_gateway_admission_credential(input_value["value"])  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/auth/user_api_key_auth_mcp.py#L633
        case "scrub":
            return scrub(input_value)
        case "active":
            return MCPRequestHandler._admitted_key_is_active(auth_of(input_value["key"]))  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/auth/user_api_key_auth_mcp.py#L1334
        case "envelope":
            identity = EnvelopeIdentity(**input_value["identity"])
            return matches_envelope(auth_of(input_value["key"]), input_value["presented"], identity)
        case "error":
            status = input_value.get("status")
            if status is not None:
                return admission_error(HTTPException(status_code=status))
            return admission_error(
                ProxyException("test", "auth_error", None, input_value.get("code"))
            )
