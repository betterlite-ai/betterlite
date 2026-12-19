import asyncio
import os
from typing import Literal, TypedDict

import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.auth import user_api_key_auth
from pydantic import JsonValue
from starlette.requests import Request
from starlette.types import Message, Scope


class Input(TypedDict):
    scenario: Literal["get_api_key", "custom_header", "select", "public_route"]
    route: str
    headers: dict[str, str]
    query_key: str | None
    custom_key_header_name: str | None
    pass_through_endpoints: list[dict[str, JsonValue]] | None
    server_root_path: str
    metrics_required: bool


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


def api_key(input_value: Input, request: Request) -> tuple[str, str | None]:
    return user_api_key_auth.get_api_key(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L801-L858
        custom_litellm_key_header=input_value["headers"].get("x-litellm-api-key"),
        api_key=input_value["headers"].get("authorization"),  # type: ignore[arg-type]  # pyright: ignore[reportArgumentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L801-L858
        azure_api_key_header=input_value["headers"].get("api-key"),
        anthropic_api_key_header=input_value["headers"].get("x-api-key"),
        google_ai_studio_api_key_header=input_value["headers"].get("x-goog-api-key"),
        azure_apim_header=input_value["headers"].get("ocp-apim-subscription-key"),
        pass_through_endpoints=input_value["pass_through_endpoints"],
        route=input_value["route"],
        request=request,
    )


def selection(request: Request, input_value: Input) -> dict[str, JsonValue]:
    selected, _passed_in_key = api_key(input_value, request)
    custom_name = input_value["custom_key_header_name"]
    if custom_name is not None:
        selected = user_api_key_auth.get_api_key_from_custom_header(
            request=request,
            custom_litellm_key_header_name=custom_name,
        )
    checked = asyncio.run(
        user_api_key_auth.check_api_key_for_custom_headers_or_pass_through_endpoints(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L861-L905
            request=request,
            route=input_value["route"],
            pass_through_endpoints=input_value["pass_through_endpoints"],
            api_key=selected,
        )
    )
    match checked:
        case str():
            return {"kind": "credential", "api_key": checked}
        case UserAPIKeyAuth():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
            return {"kind": "disabled", "api_key": None}
    raise ValueError("the pass-through check returned neither a credential nor a disabled marker")


def public_route(input_value: Input) -> dict[str, JsonValue]:
    litellm.require_auth_for_metrics_endpoint = input_value["metrics_required"]
    normalized = user_api_key_auth._normalize_public_auth_route(input_value["route"])  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L160-L163
    requires_auth = user_api_key_auth._route_requires_auth_despite_public(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage,reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L166-L171
        input_value["route"],
        None,
    )
    return {"normalized": normalized, "requires_auth": requires_auth}


def run(input_value: Input) -> dict[str, JsonValue]:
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
        name = input_value["custom_key_header_name"]
        if name is None:
            raise ValueError("the custom_header scenario needs a header name")
        return {
            "api_key": user_api_key_auth.get_api_key_from_custom_header(
                request=request,
                custom_litellm_key_header_name=name,
            )
        }
    if input_value["scenario"] == "select":
        return selection(request, input_value)
    return public_route(input_value)
