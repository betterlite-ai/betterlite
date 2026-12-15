from collections.abc import Mapping
from typing import Literal, Protocol, TypedDict, cast

import httpx
import litellm
from litellm import utils
from litellm.constants import HF_CONFIG_FETCH_TIMEOUT_SECONDS
from litellm.exceptions import ModelNotMappedError
from pydantic import JsonValue


class Answer(TypedDict):
    status: int
    body: str | None


class Input(TypedDict):
    catalog: dict[str, JsonValue]
    model: str
    provider: str | None
    lookups: Literal[1, 2]
    answers: list[Answer]


class Output(TypedDict):
    record: Mapping[str, JsonValue] | None
    fetches: int


class CachedLookup(Protocol):
    def cache_clear(self) -> None: ...

    def __call__(
        self, *, model: str, custom_llm_provider: str | None
    ) -> Mapping[str, JsonValue]: ...


class Get(Protocol):
    def __call__(self, url: str, *, timeout: float) -> httpx.Response: ...


class Client(Protocol):
    get: Get


class Script:
    def __init__(self, answers: list[Answer]) -> None:
        self.answers = answers
        self.fetches = 0

    def __call__(self, url: str, *, timeout: float) -> httpx.Response:
        self.fetches += 1
        if timeout != HF_CONFIG_FETCH_TIMEOUT_SECONDS:
            raise ValueError("unexpected config timeout")
        answer = self.answers[min(self.fetches, len(self.answers)) - 1]
        return httpx.Response(
            answer["status"], text=answer["body"], request=httpx.Request("GET", url)
        )


def run(input_value: Input) -> Output:
    lookup = cast("CachedLookup", utils._cached_get_model_info_helper)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/utils.py#L5871
    client = cast("Client", litellm.module_level_client)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/__init__.py#L2274
    script = Script(input_value["answers"])
    original = client.get
    lookup.cache_clear()
    client.get = script
    record = None
    try:
        for _ in range(input_value["lookups"]):
            record = lookup(
                model=input_value["model"], custom_llm_provider=input_value["provider"]
            )
    except ModelNotMappedError:
        record = None
    finally:
        client.get = original
        lookup.cache_clear()
    return Output(record=record, fetches=script.fetches)
