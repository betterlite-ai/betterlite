import asyncio
from collections.abc import Mapping, Sequence
from typing import Final, Literal, TypedDict

from fastapi import HTTPException
from litellm.proxy._experimental.mcp_server.oauth_identity_binding import (
    RefreshOwnership,
    RefreshOwnershipProven,
    RefreshTokenPresented,
    VerifiedRefreshToken,
    _binding_proof,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/oauth_identity_binding.py#L233
    _principals_match,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/oauth_identity_binding.py#L255
    credential_binding_matches,
    enforce_oauth_identity_binding,
)
from litellm.types.mcp_server.mcp_server_manager import MCPOAuthIdentityBinding, MCPServer
from pydantic import BaseModel, JsonValue, TypeAdapter

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
BINDING: Final[TypeAdapter[MCPOAuthIdentityBinding]] = TypeAdapter(MCPOAuthIdentityBinding)


class Binding(TypedDict):
    mode: Literal["disabled", "audit", "enforce"]
    issuer: str
    jwks_url: str | None
    audiences: list[str]
    principal_claim: str
    caller_field: Literal["user_email", "user_id"]
    require_email_verified: bool


class Proven(TypedDict):
    kind: Literal["proven"]


class Presented(TypedDict):
    kind: Literal["presented"]
    token: str


Ownership = Proven | Presented


class Credential(TypedDict):
    refresh_token: str | None
    identity_binding_proof: str | None


class Input(TypedDict):
    function: Literal["binding_proof", "principals_match", "credential_binding_matches", "enforce"]
    binding: Binding | None
    server_id: str
    user_id: str | None
    principal: str | None
    upstream: str | None
    caller: str | None
    stored_proof: str | None
    caller_email: str | None
    jwks: list[dict[str, JsonValue]] | None
    jwks_error: str | None
    token_response: dict[str, JsonValue] | None
    grant_type: str | None
    ownership: Ownership | None
    expected_nonce: str | None
    stored_credential: Credential | None


class Detail(BaseModel):
    error: str
    error_description: str
    server_id: str
    credential_owner: str
    credential_stored: bool


# the 403 detail read through HTTPException.detail, which carries Any
class Rejection(BaseModel):
    status_code: int
    detail: Detail


REJECTION: Final[TypeAdapter[Rejection]] = TypeAdapter(Rejection)


class JwksAnswer:
    def __init__(self, keys: list[dict[str, JsonValue]] | None, error: str | None) -> None:
        self.keys: list[dict[str, JsonValue]] = [] if keys is None else keys
        self.error: str | None = error

    async def __call__(
        self, _binding: MCPOAuthIdentityBinding, /
    ) -> Sequence[Mapping[str, JsonValue]]:
        if self.error is not None:
            raise RuntimeError(self.error)
        return self.keys


class CallerAnswer:
    def __init__(self, email: str | None) -> None:
        self.email: str | None = email

    async def __call__(self, user_id: str, binding: MCPOAuthIdentityBinding, /) -> str | None:
        if binding.caller_field == "user_id":
            return user_id
        return self.email


class StoredAnswer:
    def __init__(self, credential: Credential | None) -> None:
        self.credential: Credential | None = credential

    async def __call__(
        self, _user_id: str, _server_id: str, _binding: MCPOAuthIdentityBinding, /
    ) -> VerifiedRefreshToken | None:
        credential = self.credential
        if credential is None:
            return None
        refresh_token = credential["refresh_token"]
        proof = credential["identity_binding_proof"]
        if not refresh_token or not proof:
            return None
        return VerifiedRefreshToken(refresh_token, proof)


def required(value: str | None, name: str) -> str:
    if value is None:
        raise ValueError(f"the case lists no {name}")
    return value


def binding_required(input_value: Input) -> MCPOAuthIdentityBinding:
    binding = input_value["binding"]
    if binding is None:
        raise ValueError("the case lists no binding")
    return BINDING.validate_python(binding)


def ownership_of(value: Ownership | None) -> RefreshOwnership:
    if value is None:
        return None
    if value["kind"] == "proven":
        return RefreshOwnershipProven()
    return RefreshTokenPresented(value["token"])


def server_of(server_id: str, binding: Binding | None) -> MCPServer:
    raw: dict[str, JsonValue] = {
        "server_id": server_id,
        "name": "Server",
        "transport": "http",
        "auth_type": "oauth2",
        "oauth2_flow": "authorization_code",
        "oauth_identity_binding": None if binding is None else JSON.validate_python(binding),
    }
    return MCPServer.model_validate(raw)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/mcp_server/mcp_server_manager.py#L120


def denial_of(raised: HTTPException) -> dict[str, JsonValue]:
    rejected = REJECTION.validate_python(raised, from_attributes=True)
    detail = rejected.detail
    denial: dict[str, JsonValue] = {
        "status": rejected.status_code,
        "error": detail.error,
        "error_description": detail.error_description,
        "server_id": detail.server_id,
        "credential_owner": detail.credential_owner,
        "credential_stored": detail.credential_stored,
    }
    return denial


def proof_of(input_value: Input) -> JsonValue:
    binding = binding_required(input_value)
    user_id = required(input_value["user_id"], "user_id")
    principal = required(input_value["principal"], "principal")
    proof = _binding_proof(binding, user_id, input_value["server_id"], principal)
    answer: dict[str, JsonValue] = {"proof": proof}
    return JSON.validate_python(answer)


def match_of(input_value: Input) -> JsonValue:
    binding = binding_required(input_value)
    upstream = required(input_value["upstream"], "upstream")
    caller = required(input_value["caller"], "caller")
    matched = _principals_match(upstream, caller, binding)
    answer: dict[str, JsonValue] = {"matched": matched}
    return JSON.validate_python(answer)


def stored_match(input_value: Input) -> JsonValue:
    binding = binding_required(input_value)
    user_id = required(input_value["user_id"], "user_id")
    credential: dict[str, JsonValue] = {"identity_binding_proof": input_value["stored_proof"]}
    matched = asyncio.run(
        credential_binding_matches(
            binding,
            user_id,
            input_value["server_id"],
            credential,
            CallerAnswer(input_value["caller_email"]),
        )
    )
    answer: dict[str, JsonValue] = {"matched": matched}
    return JSON.validate_python(answer)


def enforce(input_value: Input) -> JsonValue:
    token_response: dict[str, JsonValue] = (
        {} if input_value["token_response"] is None else input_value["token_response"]
    )
    try:
        proof = asyncio.run(
            enforce_oauth_identity_binding(
                server_of(input_value["server_id"], input_value["binding"]),
                token_response,
                input_value["user_id"],
                required(input_value["grant_type"], "grant_type"),
                ownership_of(input_value["ownership"]),
                jwks_fetcher=JwksAnswer(input_value["jwks"], input_value["jwks_error"]),
                caller_principal_loader=CallerAnswer(input_value["caller_email"]),
                stored_refresh_token_loader=StoredAnswer(input_value["stored_credential"]),
                expected_nonce=input_value["expected_nonce"],
            )
        )
    except HTTPException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_experimental/mcp_server/oauth_identity_binding.py#L414
        denial: dict[str, JsonValue] = {"proof": None, "denial": denial_of(raised)}
        return JSON.validate_python(denial)
    answer: dict[str, JsonValue] = {"proof": proof, "denial": None}
    return JSON.validate_python(answer)


def run(input_value: Input) -> JsonValue:
    function = str(input_value["function"])
    match function:
        case "binding_proof":
            return proof_of(input_value)
        case "principals_match":
            return match_of(input_value)
        case "credential_binding_matches":
            return stored_match(input_value)
        case "enforce":
            return enforce(input_value)
        case _:
            raise ValueError(f"unsupported function {function}")
