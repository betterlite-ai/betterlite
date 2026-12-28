import asyncio
import importlib
from collections.abc import Coroutine
from typing import Final, Protocol

import pytest
from pydantic import JsonValue, TypeAdapter
from responses_server import CHAT_PATH, GOOD_KEY, GOOD_MODEL, CallRecord, ResponsesServer
from typing_extensions import TypedDict

from betterlite.exceptions import BadRequestError
from betterlite.responses.main import aresponses

INPUT: Final = "hi"
# no session store exists in an SDK process, so this id never finds a row
MISSING_ID: Final = "resp_missing"
BAD_REQUEST: Final = 400


class SentMessage(TypedDict, total=False):
    role: str


MESSAGES: Final[TypeAdapter[list[SentMessage]]] = TypeAdapter(list[SentMessage])


class StatusError(Exception):
    status_code: int


class ErrorClasses(Protocol):
    def __getattr__(self, name: str) -> type[StatusError]: ...


class ReferenceCall(Protocol):
    def __call__(self, **kwargs: JsonValue) -> Coroutine[None, None, JsonValue]: ...


class ReferencePackage(Protocol):
    def __getattr__(self, name: str) -> ReferenceCall: ...


LITELLM: ReferencePackage = importlib.import_module("litellm")
LITELLM_ERRORS: ErrorClasses = importlib.import_module("litellm")


async def refused(server_url: str) -> tuple[BadRequestError, StatusError]:
    with pytest.raises(BadRequestError) as ours:
        await aresponses(
            input=[], model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY,
            previous_response_id=MISSING_ID, use_chat_completions_api=True,
        )
    with pytest.raises(LITELLM_ERRORS.BadRequestError) as reference:
        await LITELLM.aresponses(
            input=[], model=GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY,
            previous_response_id=MISSING_ID, use_chat_completions_api=True,
        )
    return ours.value, reference.value


async def sent_calls(server: ResponsesServer) -> tuple[CallRecord, CallRecord]:
    await aresponses(
        input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
        previous_response_id=MISSING_ID, use_chat_completions_api=True,
    )
    ours = server.calls[-1]
    await LITELLM.aresponses(
        input=INPUT, model=GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
        previous_response_id=MISSING_ID, use_chat_completions_api=True,
    )
    return ours, server.calls[-1]


def test_no_messages_bad_request() -> None:
    with ResponsesServer() as server:
        ours, reference = asyncio.run(refused(server.url))
        seen = list(server.calls)
    assert ours.status_code == BAD_REQUEST
    assert reference.status_code == BAD_REQUEST
    assert seen == []


def test_previous_id_one_message() -> None:
    with ResponsesServer() as server:
        ours, reference = asyncio.run(sent_calls(server))
    assert ours["path"] == CHAT_PATH
    assert reference["path"] == CHAT_PATH
    sent = MESSAGES.validate_python(ours["body"]["messages"])
    assert [message.get("role") for message in sent] == ["user"]
    assert ours["body"]["messages"] == reference["body"]["messages"]
