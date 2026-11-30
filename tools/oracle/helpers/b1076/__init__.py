from typing import Final

import litellm
from fastapi.testclient import TestClient
from litellm.vector_stores.vector_store_registry import VectorStoreRegistry
from pydantic import JsonValue

from .adapter import PROCESSED, PROXY, SCRIPT, FakeLogging, FakePrisma, caller_of
from .app import App
from .wire import JSON, Answer, Call, Input

LIST_PATH: Final = "/vector_store/list"
SKIPPED: Final = {"content-length", "date", "server"}


def install(call: Call) -> None:
    registry = call.get("registry")
    litellm.require_managed_files = call.get("require_managed_files") is True
    litellm.vector_store_registry = None if registry is None else VectorStoreRegistry()
    PROXY.general_settings = {}
    PROXY.llm_router = None
    PROXY.proxy_config = None
    PROXY.proxy_logging_obj = FakeLogging()
    PROXY.select_data_generator = None
    PROXY.user_model = "settings-model"
    PROXY.user_temperature = 0.25
    PROXY.user_request_timeout = 30.0
    PROXY.user_max_tokens = 64
    PROXY.user_api_base = "https://settings.test"
    PROXY.version = "1.105.1"
    PROXY.prisma_client = None if registry is None else FakePrisma(registry)
    PROXY.user_api_key_cache = None
    SCRIPT.reply = call.get("reply")
    scripted = call.get("reply_headers")
    SCRIPT.headers = [] if scripted is None else scripted
    PROCESSED.clear()


def url_for(call: Call) -> str:
    prefix = "/v1" if call.get("alias") is True else ""
    store = call["vector_store_id"]
    file_id = call["file_id"]
    route = call["route"]
    if route == "list":
        return with_query(f"{prefix}/vector_stores/{store}/files", call.get("query"))
    if route == "retrieve":
        return with_query(f"{prefix}/vector_stores/{store}/files/{file_id}", call.get("query"))
    return with_query(f"{prefix}/vector_stores/{store}/files/{file_id}/content", call.get("query"))


def with_query(path: str, query: str | None) -> str:
    if not query:
        return path
    return f"{path}?{query}"


def filtered_headers(headers: dict[str, str]) -> dict[str, str]:
    filtered: dict[str, str] = {}
    for name, value in headers.items():
        if name.lower() in SKIPPED:
            continue
        filtered[name] = value
    return filtered


def answer_for(call: Call) -> Answer:
    install(call)
    pairs = call.get("headers")
    headers = {} if pairs is None else dict(pairs)
    client = TestClient(App(caller_of(call)), raise_server_exceptions=False)
    registry = call.get("registry")
    if registry is not None:
        client.request("GET", LIST_PATH)
    response = client.request("GET", url_for(call), headers=headers, json=call.get("body"))
    answer: Answer = {
        "status": response.status_code,
        "body": JSON.validate_json(response.content),
        "headers": filtered_headers(dict(response.headers)),
        "processed": list(PROCESSED),
    }
    return answer


def run(input_value: Input) -> JsonValue:
    answers: list[Answer] = [answer_for(call) for call in input_value["calls"]]
    return JSON.validate_python(answers)
