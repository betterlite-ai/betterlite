import sys
from functools import partial
from types import ModuleType
from typing import TypedDict

import httpx
import litellm
from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.proxy.rag_endpoints.endpoints import router
from litellm.types.rag import RAGIngestResponse
from pydantic import JsonValue

from b1657.fixtures.world import AuthAnswer, AuthCheck, Overrides
from b10014.answers import key_auth, prepare
from b10014.case import PROXY_MODULE, StoreAuth
from b10014.fakes import Board, Cache, Registry


class Input(TypedDict):
    settings: dict[str, str]
    team_id: str
    stores: list[dict[str, JsonValue]]
    ingest_options: dict[str, JsonValue]


class Answer(TypedDict):
    status: int
    checked: list[str]
    options: JsonValue


class Proxy(ModuleType):
    def __init__(self) -> None:
        super().__init__(PROXY_MODULE)
        self.general_settings: dict[str, JsonValue] = {}
        self.llm_router = None
        self.prisma_client = None
        self.proxy_config = None
        self.user_api_key_cache = None
        self.proxy_logging_obj = None
        self.version = "1.105.1"

    async def add_litellm_data_to_request(self, **_kwargs: JsonValue) -> dict[str, JsonValue]:
        return {}


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, team: str) -> None:
        super().__init__()
        caller = StoreAuth(team_id=team)
        self.dependency_overrides = Overrides(partial(key_auth, caller))
        self.include_router(router)


class Ingestion:
    def __init__(self) -> None:
        self.options: JsonValue = None

    async def __call__(
        self,
        ingest_options: dict[str, JsonValue],
        *_args: tuple[str, bytes, str] | dict[str, str] | str | float | httpx.Timeout | None,
        **_kwargs: JsonValue | tuple[str, bytes, str] | dict[str, str] | httpx.Timeout,
    ) -> RAGIngestResponse:
        self.options = ingest_options["vector_store"]
        return {"status": "completed"}


def run(input_value: Input) -> Answer:
    registry = Registry(input_value["stores"], failing=False)
    prepare(registry, Cache({}, None), None, Board())
    sys.modules[PROXY_MODULE] = Proxy()
    ingestion = Ingestion()
    litellm.aingest = ingestion
    body = {"file_id": "file-case", "ingest_options": input_value["ingest_options"]}
    client = TestClient(App(input_value["team_id"]))
    response = client.post("/rag/ingest", json=body)
    return {
        "status": response.status_code,
        "checked": registry.looks,
        "options": ingestion.options,
    }
