import sys
from collections.abc import Awaitable, Callable
from typing import Final, Literal, Required, TypedDict

import litellm
from fastapi import Request
from fastapi.testclient import TestClient
from httpx import Response
from litellm.vector_stores.vector_store_registry import VectorStoreRegistry
from pydantic import JsonValue, TypeAdapter

from b1076 import LIST_PATH, filtered_headers, with_query
from b1076.adapter import PROCESSED, SCRIPT, FakePrisma, ProxyServer, caller_of
from b1076.app import App
from b1076.wire import JSON, PROXY_MODULE, Answer, Call as ReadCall, Caller as ReadCaller

OBJECT: Final = TypeAdapter(dict[str, JsonValue])


class Call(TypedDict, total=False):
    route: Required[Literal["create", "update", "delete"]]
    vector_store_id: Required[str]
    file_id: Required[str]
    query: str
    alias: bool
    headers: list[tuple[str, str]]
    body: JsonValue
    registry: list[dict[str, JsonValue]] | None
    require_managed_files: bool
    caller: ReadCaller
    reply: JsonValue
    reply_headers: list[tuple[str, str]]


class Input(TypedDict):
    calls: list[Call]


# the proxy_server the endpoints import at call time, with the body read they ask for
async def read_body(request: Request | None) -> dict[str, JsonValue]:
    if request is None:
        return {}
    body = await request.body()
    if not body:
        return {}
    return OBJECT.validate_json(body)


class MutationProxy(ProxyServer):
    _read_request_body: Callable[[Request | None], Awaitable[dict[str, JsonValue]]]

    def __init__(self, name: str) -> None:
        super().__init__(name)
        self._read_request_body = read_body


PROXY: Final = MutationProxy(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


# the proxy_server fields every call starts from; the registry rows feed the managed store lookup
def install(call: Call) -> None:
    registry = call.get("registry")
    SCRIPT.reply = call.get("reply")
    SCRIPT.headers = header_pairs(call.get("reply_headers"))
    PROCESSED.clear()
    litellm.require_managed_files = call.get("require_managed_files") is True
    litellm.vector_store_registry = None if registry is None else VectorStoreRegistry()
    PROXY.prisma_client = None if registry is None else FakePrisma(registry)
    PROXY.user_model = "settings-model"
    PROXY.user_temperature = 0.25
    PROXY.user_request_timeout = 30.0
    PROXY.user_max_tokens = 64
    PROXY.user_api_base = "https://settings.test"
    PROXY.version = "1.105.1"


def header_pairs(pairs: list[tuple[str, str]] | None) -> list[tuple[str, str]]:
    if pairs is None:
        return []
    return pairs


def read_call(call: Call) -> ReadCall:
    adapted: ReadCall = {"route": "list", "vector_store_id": call["vector_store_id"], "file_id": ""}
    caller = call.get("caller")
    if caller is not None:
        adapted["caller"] = caller
    return adapted


def method_of(route: Literal["create", "update", "delete"]) -> Literal["POST", "DELETE"]:
    if route == "delete":
        return "DELETE"
    return "POST"


def url_for(call: Call) -> str:
    prefix = "/v1" if call.get("alias") is True else ""
    store = call["vector_store_id"]
    if call["route"] == "create":
        return with_query(f"{prefix}/vector_stores/{store}/files", call.get("query"))
    return with_query(f"{prefix}/vector_stores/{store}/files/{call['file_id']}", call.get("query"))


def prime(client: TestClient, registry: list[dict[str, JsonValue]] | None) -> None:
    if registry is None:
        return
    client.request("GET", LIST_PATH)


def client_for(call: Call) -> TestClient:
    client = TestClient(App(caller_of(read_call(call))), raise_server_exceptions=False)
    prime(client, call.get("registry"))
    return client


def send(client: TestClient, call: Call) -> Response:
    return client.request(
        method_of(call["route"]),
        url_for(call),
        headers=dict(header_pairs(call.get("headers"))),
        json=call.get("body"),
    )


def answered(response: Response) -> Answer:
    entry: Answer = {
        "status": response.status_code,
        "body": JSON.validate_json(response.content),
        "headers": filtered_headers(dict(response.headers)),
        "processed": list(PROCESSED),
    }
    return entry


def answer_for(call: Call) -> Answer:
    install(call)
    return answered(send(client_for(call), call))


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
