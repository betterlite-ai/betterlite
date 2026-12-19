from typing import TypedDict

from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.proxy.management_endpoints.daily_activity_routes import router
from pydantic import JsonValue, TypeAdapter


class Document(TypedDict):
    paths: dict[str, JsonValue]


DOCUMENT: TypeAdapter[Document] = TypeAdapter(Document)

app = FastAPI()
app.include_router(router)


class Input(TypedDict):
    prefixes: list[str]


def run(input_value: Input) -> JsonValue:
    response = TestClient(app).get("/openapi.json")
    document = DOCUMENT.validate_json(response.text)
    prefixes = tuple(input_value["prefixes"])
    listed: list[JsonValue] = [path for path in document["paths"] if path.startswith(prefixes)]
    return listed
