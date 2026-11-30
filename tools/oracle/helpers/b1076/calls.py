from typing import Final

from fastapi.testclient import TestClient

from .adapter import PROCESSED, caller_of, install
from .app import App
from .wire import JSON, Answer, Call

LIST_PATH: Final = "/vector_store/list"
SKIPPED: Final = {"content-length", "date", "server"}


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
