import asyncio
import os
from typing import Literal, TypeAlias, TypedDict

import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.auth import user_api_key_auth
from starlette.requests import Request
from starlette.types import Message, Scope

Json: TypeAlias = None | bool | int | float | str | list["Json"] | dict[str, "Json"]


class Input(TypedDict):
    scenario: Literal["get_api_key", "custom_header", "select", "public_route"]
    route: str
    headers: dict[str, str]
    query_key: str | None
    custom_key_header_name: str | None
    pass_through_endpoints: list[dict[str, object]] | None
    server_root_path: str
    require_auth_for_metrics_endpoint: bool


class EmptyBody:
    async def __call__(self) -> Message:
        return {"type": "http.request", "body": b"", "more_body": False}


def build_request(
    route: str,
    headers: dict[str, str],
    query_key: str | None,
) -> Request:
    raw_headers: list[tuple[bytes, bytes]] = [
        (name.lower().encode("latin-1"), value.encode("latin-1"))
        for name, value in headers.items()
    ]
    query_string = b"" if query_key is None else b"key=" + query_key.encode()
    scope: Scope = {
        "type": "http",
        "path": route,
        "headers": raw_headers,
        "query_string": query_string,
    }
    return Request(scope=scope, receive=EmptyBody())


def header(headers: dict[str, str], name: str) -> str | None:
    return headers.get(name)


def api_key(input_value: Input, request: Request) -> tuple[str, str | None]:
    return user_api_key_auth.get_api_key(
        custom_litellm_key_header=header(input_value["headers"], "x-litellm-api-key"),
        api_key=header(input_value["headers"], "authorization"),  # type: ignore[arg-type]  # pyright: ignore[reportArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L801-L858
        azure_api_key_header=header(input_value["headers"], "api-key"),
        anthropic_api_key_header=header(input_value["headers"], "x-api-key"),
        google_ai_studio_api_key_header=header(input_value["headers"], "x-goog-api-key"),
        azure_apim_header=header(input_value["headers"], "ocp-apim-subscription-key"),
        pass_through_endpoints=input_value["pass_through_endpoints"],
        route=input_value["route"],
        request=request,
    )


def selection(request: Request, input_value: Input) -> dict[str, Json]:
    selected, _passed_in_key = api_key(input_value, request)
    custom_name = input_value["custom_key_header_name"]
    if custom_name is not None:
        selected = user_api_key_auth.get_api_key_from_custom_header(
            request=request,
            custom_litellm_key_header_name=custom_name,
        )
    checked = asyncio.run(
        user_api_key_auth.check_api_key_for_custom_headers_or_pass_through_endpoints(
            request=request,
            route=input_value["route"],
            pass_through_endpoints=input_value["pass_through_endpoints"],
            api_key=selected,
        )
    )
    if isinstance(checked, UserAPIKeyAuth):
        return {"kind": "disabled", "api_key": None}
    return {"kind": "credential", "api_key": checked}


def public_route(input_value: Input) -> dict[str, Json]:
    litellm.require_auth_for_metrics_endpoint = input_value["require_auth_for_metrics_endpoint"]
    normalized = user_api_key_auth._normalize_public_auth_route(input_value["route"])  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L160-L163
    requires_auth = user_api_key_auth._route_requires_auth_despite_public(input_value["route"], None)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L166-L171
    return {"normalized": normalized, "requires_auth": requires_auth}


def run(input_value: Input) -> dict[str, Json]:
    request = build_request(
        route=input_value["route"],
        headers=input_value["headers"],
        query_key=input_value["query_key"],
    )
    os.environ["SERVER_ROOT_PATH"] = input_value["server_root_path"]
    if input_value["scenario"] == "get_api_key":
        selected, passed_in_key = api_key(input_value, request)
        return {"api_key": selected, "passed_in_key": passed_in_key}
    if input_value["scenario"] == "custom_header":
        name = input_value["custom_key_header_name"] or ""
        return {
            "api_key": user_api_key_auth.get_api_key_from_custom_header(
                request=request,
                custom_litellm_key_header_name=name,
            )
        }
    if input_value["scenario"] == "select":
        return selection(request, input_value)
    return public_route(input_value)
