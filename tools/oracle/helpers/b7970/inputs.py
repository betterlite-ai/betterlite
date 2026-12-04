from typing import Literal, NotRequired

from litellm.proxy._experimental.mcp_server.faults.list_outcomes import ListFaultCategory
from litellm.proxy._experimental.mcp_server.faults.types import CredentialSource
from typing_extensions import TypedDict


class Token(TypedDict):
    operation: Literal["token"]
    status: int
    body: str
    source: CredentialSource


class Dcr(TypedDict):
    operation: Literal["dcr"]
    status: int
    body: str


class Fault(TypedDict):
    tag: ListFaultCategory
    status_code: int | None


class BareKind(TypedDict):
    type: Literal["timeout", "connection", "http_timeout", "http_transport", "other"]


class AuthKind(TypedDict):
    type: Literal["upstream_auth"]
    status: int


class ServerKind(TypedDict):
    type: Literal["server_list"]
    tag: ListFaultCategory
    status_code: int | None


Kind = BareKind | AuthKind | ServerKind


class Response(TypedDict):
    status: int
    www_authenticate: str | None


class Failure(TypedDict):
    kind: Kind
    responses: list[Response]


class Listing(TypedDict):
    operation: Literal["list"]
    failure: Failure
    suppress_challenge: bool


class Outcome(TypedDict):
    operation: Literal["outcome"]
    fault: Fault | None
    tool_count: int


Input = Token | Dcr | Listing | Outcome


class TokenBody(TypedDict):
    error: str
    error_description: NotRequired[str]
    error_uri: NotRequired[str]
