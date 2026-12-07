import asyncio
import importlib
from collections.abc import Awaitable
from typing import Final, Protocol, TypeAlias, runtime_checkable

import pytest
from pydantic import JsonValue

from betterlite._completion.arguments import SessionLike
from betterlite._endpoints.payload import CallValue
from betterlite._responses.results import ResponsesAnswer
from betterlite._responses.retries import backoff_seconds
from betterlite.responses.main import (
    aresponses_with_retries,
    mock_responses_api_response,
    responses_with_retries,
)

INPUT: Final = "hi"
MODEL: Final = "gpt-4o"
FAILURES: Final = 2
ATTEMPTS: Final = 3
NO_RETRIES: Final = 0
WAIT_FIRST: Final = 1.0
WAIT_SECOND: Final = 2.0
WAIT_FOURTH: Final = 8.0
WAIT_LIMIT: Final = 10.0
ONE_CALL: Final = 1
ERROR_TEXT: Final = "provider failed"
CallArgument: TypeAlias = JsonValue | SessionLike


@runtime_checkable
class Dumpable(Protocol):
    def model_dump(self) -> dict[str, JsonValue]: ...


class SyncCall(Protocol):
    def __call__(self, *args: CallArgument, **kwargs: CallArgument) -> JsonValue: ...


class AsyncCall(Protocol):
    def __call__(
        self, *args: CallArgument, **kwargs: CallArgument
    ) -> Awaitable[JsonValue]: ...


class LiteLLM(Protocol):
    def __getattr__(self, name: str) -> SyncCall: ...


class LiteLLMAsync(Protocol):
    def __getattr__(self, name: str) -> AsyncCall: ...


LITELLM: LiteLLM = importlib.import_module("litellm")
LITELLM_ASYNC: LiteLLMAsync = importlib.import_module("litellm")


class FailingCall:
    def __init__(self, failures: int, error: Exception) -> None:
        self.failures = failures
        self.error = error
        self.calls = 0

    def __call__(self, *_args: CallValue, **_kwargs: CallValue) -> ResponsesAnswer:
        self.calls += 1
        if self.calls <= self.failures:
            raise self.error
        return mock_responses_api_response()


class AsyncFailingCall:
    def __init__(self, failures: int, error: Exception) -> None:
        self.failures = failures
        self.error = error
        self.calls = 0

    async def __call__(self, *_args: CallValue, **_kwargs: CallValue) -> ResponsesAnswer:
        await asyncio.sleep(0)
        self.calls += 1
        if self.calls <= self.failures:
            raise self.error
        return mock_responses_api_response()


def dump_of(
    answer: ResponsesAnswer | Awaitable[ResponsesAnswer] | JsonValue,
) -> dict[str, JsonValue]:
    match answer:
        case Dumpable():
            return answer.model_dump()
        case object():
            raise AssertionError("the retry wrapper did not answer with a response")


def test_retries_match_litellm() -> None:
    error = RuntimeError(ERROR_TEXT)
    ours_fake = FailingCall(FAILURES, error)
    reference_fake = FailingCall(FAILURES, error)
    ours = responses_with_retries(
        original_function=ours_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    reference: JsonValue = LITELLM.responses_with_retries(
        original_function=reference_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    assert ours_fake.calls == reference_fake.calls
    assert dump_of(ours) == dump_of(reference)


def test_zero_retries_calls_once() -> None:
    error = RuntimeError(ERROR_TEXT)
    ours_fake = FailingCall(FAILURES, error)
    reference_fake = FailingCall(FAILURES, error)
    with pytest.raises(RuntimeError):
        responses_with_retries(
            original_function=ours_fake, num_retries=NO_RETRIES, model=MODEL, input=INPUT,
        )
    with pytest.raises(RuntimeError):
        LITELLM.responses_with_retries(
            original_function=reference_fake, num_retries=NO_RETRIES, model=MODEL, input=INPUT,
        )
    assert ours_fake.calls == reference_fake.calls
    assert ours_fake.calls == ONE_CALL


def test_retries_raise_last_error() -> None:
    ours_error = RuntimeError(ERROR_TEXT)
    reference_error = RuntimeError(ERROR_TEXT)
    ours_fake = FailingCall(ATTEMPTS * FAILURES, ours_error)
    reference_fake = FailingCall(ATTEMPTS * FAILURES, reference_error)
    with pytest.raises(RuntimeError) as ours_caught:
        responses_with_retries(
            original_function=ours_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
        )
    with pytest.raises(RuntimeError) as reference_caught:
        LITELLM.responses_with_retries(
            original_function=reference_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
        )
    assert ours_caught.value is ours_error
    assert reference_caught.value is reference_error
    assert ours_fake.calls == reference_fake.calls == ATTEMPTS


async def async_retry_counts(ours_fake: AsyncFailingCall, reference_fake: AsyncFailingCall) -> int:
    ours = await aresponses_with_retries(
        original_function=ours_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    reference: JsonValue = await LITELLM_ASYNC.aresponses_with_retries(
        original_function=reference_fake, num_retries=ATTEMPTS, model=MODEL, input=INPUT,
    )
    assert dump_of(ours) == dump_of(reference)
    return ours_fake.calls


def test_async_retry_matches_ref() -> None:
    error = RuntimeError(ERROR_TEXT)
    ours_fake = AsyncFailingCall(FAILURES, error)
    reference_fake = AsyncFailingCall(FAILURES, error)
    ours_calls = asyncio.run(async_retry_counts(ours_fake, reference_fake))
    assert ours_calls == reference_fake.calls
    assert ours_calls == FAILURES + 1


def test_backoff_schedule() -> None:
    assert backoff_seconds(1) == WAIT_FIRST
    assert backoff_seconds(2) == WAIT_SECOND
    assert backoff_seconds(4) == WAIT_FOURTH
    assert backoff_seconds(5) == WAIT_LIMIT
