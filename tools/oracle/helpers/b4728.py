from typing import TypedDict

from litellm.proxy._experimental.mcp_server.exceptions import MCPUpstreamAuthError
from pydantic import BaseModel


class Input(TypedDict):
    status_code: int
    www_authenticate: str | None
    server_name: str
    base_url: str | None
    request_path: str


class Answer(TypedDict):
    status: int
    detail: str
    www_authenticate: str | None


class Rejection(BaseModel):
    status_code: int
    detail: str
    headers: dict[str, str] | None


def run(input_value: Input) -> Answer:
    error = MCPUpstreamAuthError(
        status_code=input_value["status_code"],
        www_authenticate=input_value["www_authenticate"],
        server_name=input_value["server_name"],
    )
    exception = error.to_http_exception(
        base_url=input_value["base_url"],
        request_path=input_value["request_path"],
    )
    rejected = Rejection.model_validate(exception, from_attributes=True)
    headers = rejected.headers
    www_authenticate = headers.get("www-authenticate") if headers is not None else None
    return {
        "status": rejected.status_code,
        "detail": rejected.detail,
        "www_authenticate": www_authenticate,
    }
