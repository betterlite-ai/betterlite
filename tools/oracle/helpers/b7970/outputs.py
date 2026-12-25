from typing import Literal, NotRequired

from litellm.proxy._experimental.mcp_server.faults.list_outcomes import ListFaultCategory
from typing_extensions import TypedDict

from .inputs import Fault, TokenBody


class OAuthOutput(TypedDict):
    status: int
    body: TokenBody
    headers: list[list[str]]
    dcr: tuple[int, str]


class AuthCarrier(TypedDict):
    type: Literal["upstream_auth"]
    status_code: int
    www_authenticate: str | None
    server_name: str


class FaultCarrier(TypedDict):
    type: Literal["server_list"]
    fault: Fault
    server_name: str


Carrier = AuthCarrier | FaultCarrier


class ListingOutput(TypedDict):
    fault: Fault
    challenge: tuple[int, str | None] | None
    carrier: Carrier


class OkWire(TypedDict):
    status: Literal["ok"]
    tool_count: int


class FaultWire(TypedDict):
    status: ListFaultCategory
    http_status: NotRequired[int]


OutcomeWire = OkWire | FaultWire


class OutcomeOutput(TypedDict):
    wire: OutcomeWire
    http: int | None
