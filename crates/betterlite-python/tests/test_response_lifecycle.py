import asyncio
import importlib
import inspect
import json
import threading
import time
from collections.abc import Awaitable, Callable, Coroutine
from functools import partial
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, Final, Protocol, Self, TypeAlias, runtime_checkable
from urllib.parse import parse_qs, urlsplit

import pytest
from pydantic import JsonValue, TypeAdapter
from responses_server import (
    BAD_KEY,
    CREATED_AT,
    GOOD_KEY,
    GOOD_MODEL,
    HOST,
    NOT_FOUND,
    OK,
    RESPONSE_ID,
    RESPONSES_PATH,
    UNAUTHORIZED,
    USAGE,
    CallRecord,
    ResponsesServer,
    header_of,
)
from typing_extensions import override

from betterlite._completion.arguments import SessionLike
from betterlite._native import NativeResponseLifecycleError
from betterlite.exceptions import AuthenticationError, NotFoundError
from betterlite.main import UnsupportedCallArgument
from betterlite.responses.main import (
    acancel_responses,
    acompact_responses,
    adelete_responses,
    aget_responses,
    alist_input_items,
    cancel_responses,
    compact_responses,
    delete_responses,
    get_responses,
    list_input_items,
)
from betterlite.types.responses.api_response import ResponsesAPIResponse

INPUT: Final = "hi"
PROVIDER: Final = "openai"
GET_PATH: Final = f"{RESPONSES_PATH}/{RESPONSE_ID}"
DELETE_PATH: Final = GET_PATH
CANCEL_PATH: Final = f"{RESPONSES_PATH}/{RESPONSE_ID}/cancel"
COMPACT_PATH: Final = f"{RESPONSES_PATH}/compact"
LIST_PATH: Final = f"{RESPONSES_PATH}/{RESPONSE_ID}/input_items"
EXPECTED_QUERY: Final[dict[str, list[str]]] = {
    "after": ["a"],
    "before": ["b"],
    "include": ["message"],
    "limit": ["3"],
    "order": ["asc"],
}
CONCURRENT_CALLS: Final = 2
ASYNC_DELAY: Final = 1.0
FLAG_COUNT: Final = 5
GATED_MODEL: Final = "gpt-5"
GATED_TEMPERATURE: Final = 0.5
GATED_TOP_P: Final = 0.9
SHORT_OUTPUT_TOKENS: Final = 5
MIN_OUTPUT_TOKENS: Final = 16
LAX_ID: Final = "resp_raw"
LAX_RESPONSE: Final[dict[str, JsonValue]] = {"id": LAX_ID, "created_at": 100}


@runtime_checkable
class Dumpable(Protocol):
    def model_dump(self, *, exclude_none: bool = False) -> dict[str, JsonValue]: ...


CallArgument: TypeAlias = JsonValue | SessionLike


class SyncCall(Protocol):
    def __call__(self, *args: CallArgument, **kwargs: CallArgument) -> Dumpable: ...


class AsyncCall(Protocol):
    def __call__(
        self, *args: CallArgument, **kwargs: CallArgument
    ) -> Coroutine[None, None, Dumpable]: ...


class LiteLLM(Protocol):
    def __getattr__(self, name: str) -> SyncCall: ...


class LiteLLMAsync(Protocol):
    def __getattr__(self, name: str) -> AsyncCall: ...


class StatusError(Exception):
    status_code: int


class ErrorClasses(Protocol):
    def __getattr__(self, name: str) -> type[StatusError]: ...


class DefaultView(Protocol):
    @property
    def default(self) -> JsonValue: ...


class RecordingServer(Protocol):
    calls: list[CallRecord]

    @property
    def url(self) -> str: ...


LITELLM: LiteLLM = importlib.import_module("litellm")
LITELLM_ASYNC: LiteLLMAsync = importlib.import_module("litellm")
LITELLM_ERRORS: ErrorClasses = importlib.import_module("litellm")
BODY: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
PAGE: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
Answer: TypeAlias = Dumpable | dict[str, JsonValue]
ResultOrCoroutine: TypeAlias = Answer | Awaitable[Answer]
URL_CALL: TypeAlias = Callable[[str], ResultOrCoroutine]


def plain_dump(answer: ResultOrCoroutine) -> dict[str, JsonValue]:
    match answer:
        case Dumpable() as model:
            return model.model_dump(exclude_none=True)
        case dict() as page:
            return PAGE.validate_python(page)
        case object():
            raise AssertionError("the call answered with a coroutine")


async def settled(answer: ResultOrCoroutine) -> dict[str, JsonValue]:
    match answer:
        case Awaitable():
            return plain_dump(await answer)
        case object():
            return plain_dump(answer)


def parameter_rows(signature: inspect.Signature) -> list[tuple[str, str, str]]:
    rows: list[tuple[str, str, str]] = []
    for parameter in signature.parameters.values():
        default: DefaultView = parameter
        rows.append((parameter.name, parameter.kind.name, repr(default.default)))
    return rows


def test_signature_matches_litellm() -> None:
    pairs = (
        (get_responses, LITELLM.get_responses),
        (aget_responses, LITELLM.aget_responses),
        (delete_responses, LITELLM.delete_responses),
        (adelete_responses, LITELLM.adelete_responses),
        (cancel_responses, LITELLM.cancel_responses),
        (acancel_responses, LITELLM.acancel_responses),
        (list_input_items, LITELLM.list_input_items),
        (alist_input_items, LITELLM.alist_input_items),
        (compact_responses, LITELLM.compact_responses),
        (acompact_responses, LITELLM.acompact_responses),
    )
    for ours, theirs in pairs:
        assert parameter_rows(inspect.signature(ours)) == parameter_rows(
            inspect.signature(theirs)
        )
    for asynchronous in (
        aget_responses,
        adelete_responses,
        acancel_responses,
        alist_input_items,
        acompact_responses,
    ):
        assert inspect.iscoroutinefunction(asynchronous)
    for synchronous in (
        get_responses,
        delete_responses,
        cancel_responses,
        list_input_items,
        compact_responses,
    ):
        assert not inspect.iscoroutinefunction(synchronous)


def call_get(url: str) -> ResultOrCoroutine:
    return get_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_litellm_get(url: str) -> ResultOrCoroutine:
    return LITELLM.get_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_delete(url: str) -> ResultOrCoroutine:
    return delete_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_litellm_delete(url: str) -> ResultOrCoroutine:
    return LITELLM.delete_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_list(url: str) -> ResultOrCoroutine:
    return list_input_items(
        RESPONSE_ID, after="a", before="b", include=["message"], limit=3, order="asc",
        api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
    )


def call_litellm_list(url: str) -> ResultOrCoroutine:
    return LITELLM.list_input_items(
        RESPONSE_ID, after="a", before="b", include=["message"], limit=3, order="asc",
        api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
    )


def call_list_defaults(url: str) -> ResultOrCoroutine:
    return list_input_items(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_litellm_list_defaults(url: str) -> ResultOrCoroutine:
    return LITELLM.list_input_items(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_cancel(url: str) -> ResultOrCoroutine:
    return cancel_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_litellm_cancel(url: str) -> ResultOrCoroutine:
    return LITELLM.cancel_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_compact(url: str) -> ResultOrCoroutine:
    return compact_responses(
        INPUT, GOOD_MODEL, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_litellm_compact(url: str) -> ResultOrCoroutine:
    return LITELLM.compact_responses(
        INPUT, GOOD_MODEL, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )


def call_compact_with_short_tokens(url: str) -> ResultOrCoroutine:
    return compact_responses(
        INPUT, GOOD_MODEL, max_output_tokens=SHORT_OUTPUT_TOKENS, api_base=url,
        api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
    )


def call_litellm_short_tokens(url: str) -> ResultOrCoroutine:
    return LITELLM.compact_responses(
        INPUT, GOOD_MODEL, max_output_tokens=SHORT_OUTPUT_TOKENS, api_base=url,
        api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
    )


def call_plain_reasoning(url: str) -> ResultOrCoroutine:
    return compact_responses(
        INPUT, GOOD_MODEL, reasoning={"effort": "high"}, drop_params=True, api_base=url,
        api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
    )


def call_litellm_plain_reasoning(url: str) -> ResultOrCoroutine:
    return LITELLM.compact_responses(
        INPUT, GOOD_MODEL, reasoning={"effort": "high"}, drop_params=True, api_base=url,
        api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
    )


def call_compact_with_gates(url: str) -> ResultOrCoroutine:
    return compact_responses(
        INPUT, GATED_MODEL, reasoning={"effort": "high"}, temperature=GATED_TEMPERATURE,
        top_p=GATED_TOP_P, drop_params=True, api_base=url, api_key=GOOD_KEY,
        custom_llm_provider=PROVIDER,
    )


def call_litellm_gates(url: str) -> ResultOrCoroutine:
    return LITELLM.compact_responses(
        INPUT, GATED_MODEL, reasoning={"effort": "high"}, temperature=GATED_TEMPERATURE,
        top_p=GATED_TOP_P, drop_params=True, api_base=url, api_key=GOOD_KEY,
        custom_llm_provider=PROVIDER,
    )


def call_get_with_bad_key(url: str) -> ResultOrCoroutine:
    return get_responses(
        RESPONSE_ID, api_base=url, api_key=BAD_KEY, custom_llm_provider=PROVIDER
    )


def call_litellm_get_with_bad_key(url: str) -> ResultOrCoroutine:
    return LITELLM.get_responses(
        RESPONSE_ID, api_base=url, api_key=BAD_KEY, custom_llm_provider=PROVIDER
    )


def call_delete_missing(url: str) -> ResultOrCoroutine:
    return delete_responses(
        RESPONSE_ID, api_base=f"{url}/missing", api_key=GOOD_KEY,
        custom_llm_provider=PROVIDER,
    )


def call_litellm_delete_missing(url: str) -> ResultOrCoroutine:
    return LITELLM.delete_responses(
        RESPONSE_ID, api_base=f"{url}/missing", api_key=GOOD_KEY,
        custom_llm_provider=PROVIDER,
    )


def recorded(server: RecordingServer, call: URL_CALL) -> tuple[dict[str, JsonValue], CallRecord]:
    answer = plain_dump(call(server.url))
    return answer, server.calls[-1]


def split_url(path: str) -> tuple[str, dict[str, list[str]]]:
    parts = urlsplit(path)
    return parts.path, parse_qs(parts.query)


def test_get_matches_litellm() -> None:
    with ResponsesServer() as server:
        ours, ours_call = recorded(server, call_get)
        reference, reference_call = recorded(server, call_litellm_get)
    assert ours == reference
    assert ours_call["path"] == reference_call["path"] == GET_PATH
    assert header_of(ours_call, "Authorization") == f"Bearer {GOOD_KEY}"


def test_results_stamp_provider() -> None:
    with LifecycleServer() as server:
        answers = (
            get_responses(
                RESPONSE_ID, api_base=server.url, api_key=GOOD_KEY,
                custom_llm_provider=PROVIDER,
            ),
            cancel_responses(
                RESPONSE_ID, api_base=server.url, api_key=GOOD_KEY,
                custom_llm_provider=PROVIDER,
            ),
            compact_responses(
                INPUT, GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
                custom_llm_provider=PROVIDER,
            ),
        )
    for response in answers:
        match response:
            case ResponsesAPIResponse():
                provider = response._hidden_params.get("custom_llm_provider")  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/llms/openai.py#L1424
                assert provider == PROVIDER
            case object():
                raise AssertionError("the call answered with a coroutine")


def test_delete_matches_litellm() -> None:
    with ResponsesServer() as server:
        ours, ours_call = recorded(server, call_delete)
        reference, reference_call = recorded(server, call_litellm_delete)
    assert ours == reference
    assert ours == {"id": RESPONSE_ID, "object": "response", "deleted": True}
    assert ours_call["path"] == reference_call["path"] == DELETE_PATH


def test_list_matches_litellm() -> None:
    with ResponsesServer() as server:
        ours, ours_call = recorded(server, call_list)
        reference, reference_call = recorded(server, call_litellm_list)
    assert ours == reference
    assert split_url(ours_call["path"]) == split_url(reference_call["path"])
    assert split_url(ours_call["path"]) == (LIST_PATH, EXPECTED_QUERY)


def test_list_defaults() -> None:
    with ResponsesServer() as server:
        ours, ours_call = recorded(server, call_list_defaults)
        reference, reference_call = recorded(server, call_litellm_list_defaults)
    assert ours == reference
    assert split_url(ours_call["path"]) == split_url(reference_call["path"])
    assert split_url(ours_call["path"]) == (
        LIST_PATH,
        {"limit": ["20"], "order": ["desc"]},
    )


def test_cancel_matches_litellm() -> None:
    with LifecycleServer() as server:
        ours, ours_call = recorded(server, call_cancel)
        reference, reference_call = recorded(server, call_litellm_cancel)
    assert ours == reference
    assert ours_call["path"] == reference_call["path"] == CANCEL_PATH


def test_compact_matches_litellm() -> None:
    with LifecycleServer() as server:
        ours, ours_call = recorded(server, call_compact)
        reference, reference_call = recorded(server, call_litellm_compact)
    assert ours == reference
    assert ours_call["path"] == reference_call["path"] == COMPACT_PATH
    assert ours_call["body"] == reference_call["body"]
    assert ours_call["body"].get("model") == GOOD_MODEL
    assert ours_call["body"].get("input") == INPUT


def test_compact_min_tokens() -> None:
    with LifecycleServer() as server:
        ours, ours_call = recorded(server, call_compact_with_short_tokens)
        reference, reference_call = recorded(server, call_litellm_short_tokens)
    assert ours["model"] == reference["model"] == GOOD_MODEL
    assert ours_call["body"].get("max_output_tokens") == MIN_OUTPUT_TOKENS
    assert reference_call["body"].get("max_output_tokens") == MIN_OUTPUT_TOKENS


def test_compact_keeps_reasoning() -> None:
    with LifecycleServer() as server:
        ours, ours_call = recorded(server, call_plain_reasoning)
        reference, reference_call = recorded(server, call_litellm_plain_reasoning)
    assert ours["model"] == reference["model"] == GOOD_MODEL
    assert reference_call["body"].get("reasoning") is None
    assert ours_call["body"].get("reasoning") == {"effort": "high"}


# The map_openai_params gates are not applied here; see docs/deviations/B7842.yaml
def test_compact_skips_gates() -> None:
    with LifecycleServer() as server:
        ours, ours_call = recorded(server, call_compact_with_gates)
        reference, reference_call = recorded(server, call_litellm_gates)
    assert ours["model"] == reference["model"] == GOOD_MODEL
    assert reference_call["body"].get("temperature") is None
    assert reference_call["body"].get("top_p") is None
    assert ours_call["body"].get("temperature") == GATED_TEMPERATURE
    assert ours_call["body"].get("top_p") == GATED_TOP_P
    assert ours_call["body"].get("reasoning") == {"effort": "high"}


def test_compact_logging_dropped() -> None:
    with LifecycleServer() as server:
        answer = compact_responses(
            INPUT, GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
            custom_llm_provider=PROVIDER, litellm_logging_obj=object(),
        )
    assert plain_dump(answer)["model"] == GOOD_MODEL


def test_compact_lax_body() -> None:
    with LifecycleServer() as server:
        server.answer_body = dict(LAX_RESPONSE)
        answer = compact_responses(
            INPUT, GOOD_MODEL, api_base=server.url, api_key=GOOD_KEY,
            custom_llm_provider=PROVIDER,
        )
    match answer:
        case ResponsesAPIResponse():
            assert answer.id == LAX_ID
            provider = answer._hidden_params.get("custom_llm_provider")  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/llms/openai.py#L1424
            assert provider == PROVIDER
        case object():
            raise AssertionError("the call answered with a coroutine")


async def get_answers(server_url: str) -> list[dict[str, JsonValue]]:
    direct = await aget_responses(
        RESPONSE_ID, api_base=server_url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )
    flagged = get_responses(
        RESPONSE_ID, api_base=server_url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
        aget_responses=True,
    )
    assert inspect.isawaitable(flagged)
    return [plain_dump(direct), await settled(flagged)]


async def litellm_get_dump(server_url: str) -> dict[str, JsonValue]:
    answered = await LITELLM_ASYNC.aget_responses(
        RESPONSE_ID, api_base=server_url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER
    )
    return plain_dump(answered)


def test_async_matches_litellm() -> None:
    with ResponsesServer() as server:
        ours = asyncio.run(get_answers(server.url))
        reference = asyncio.run(litellm_get_dump(server.url))
    assert ours[0] == reference
    assert ours[1] == reference


def call_flagged_get(url: str) -> ResultOrCoroutine:
    return get_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
        aget_responses=True,
    )


def call_litellm_flagged_get(url: str) -> ResultOrCoroutine:
    return LITELLM.get_responses(
        RESPONSE_ID, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
        aget_responses=True,
    )


def call_flagged_compact(url: str) -> ResultOrCoroutine:
    return compact_responses(
        INPUT, GOOD_MODEL, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
        acompact_responses=True,
    )


def call_litellm_flagged_compact(url: str) -> ResultOrCoroutine:
    return LITELLM.compact_responses(
        INPUT, GOOD_MODEL, api_base=url, api_key=GOOD_KEY, custom_llm_provider=PROVIDER,
        acompact_responses=True,
    )


# our flagged call answers the async twin, whose id is rewritten; LiteLLM keeps the provider's id
async def flagged_ids(
    ours: Callable[[str], ResultOrCoroutine],
    theirs: Callable[[str], ResultOrCoroutine],
    server_url: str,
) -> tuple[JsonValue, JsonValue]:
    ours_answer = await settled(ours(server_url))
    theirs_answer = await settled(theirs(server_url))
    return ours_answer["id"], theirs_answer["id"]


def test_flagged_get_id() -> None:
    with ResponsesServer() as server:
        ours, reference = asyncio.run(
            flagged_ids(call_flagged_get, call_litellm_flagged_get, server.url)
        )
    assert reference == RESPONSE_ID
    assert ours != reference


def test_flagged_compact_id() -> None:
    with LifecycleServer() as server:
        ours, reference = asyncio.run(
            flagged_ids(call_flagged_compact, call_litellm_flagged_compact, server.url)
        )
    assert reference == RESPONSE_ID
    assert ours != reference


async def flag_answers(server_url: str) -> list[dict[str, JsonValue]]:
    pending: list[ResultOrCoroutine] = [
        get_responses(
            RESPONSE_ID, api_base=server_url, api_key=GOOD_KEY,
            custom_llm_provider=PROVIDER, aget_responses=True,
        ),
        delete_responses(
            RESPONSE_ID, api_base=server_url, api_key=GOOD_KEY,
            custom_llm_provider=PROVIDER, adelete_responses=True,
        ),
        cancel_responses(
            RESPONSE_ID, api_base=server_url, api_key=GOOD_KEY,
            custom_llm_provider=PROVIDER, acancel_responses=True,
        ),
        list_input_items(
            RESPONSE_ID, api_base=server_url, api_key=GOOD_KEY,
            custom_llm_provider=PROVIDER, alist_input_items=True,
        ),
        compact_responses(
            INPUT, GOOD_MODEL, api_base=server_url, api_key=GOOD_KEY,
            custom_llm_provider=PROVIDER, acompact_responses=True,
        ),
    ]
    assert all(inspect.isawaitable(answer) for answer in pending)
    return [await settled(answer) for answer in pending]


def test_coroutine_flags() -> None:
    with LifecycleServer() as server:
        answers = asyncio.run(flag_answers(server.url))
    assert len(answers) == FLAG_COUNT
    assert answers[0]["model"] == GOOD_MODEL
    assert answers[1]["deleted"] is True


async def concurrent_cancels(server_url: str) -> list[dict[str, JsonValue]]:
    answers = await asyncio.gather(
        *[
            acancel_responses(
                RESPONSE_ID,
                api_base=server_url,
                api_key=GOOD_KEY,
                custom_llm_provider=PROVIDER,
            )
            for _ in range(CONCURRENT_CALLS)
        ]
    )
    return [plain_dump(answer) for answer in answers]


def test_async_calls_overlap() -> None:
    with LifecycleServer() as server:
        server.delay = ASYNC_DELAY
        started = time.monotonic()
        answers = asyncio.run(concurrent_cancels(server.url))
        elapsed = time.monotonic() - started
    assert server.max_active == CONCURRENT_CALLS
    assert elapsed < ASYNC_DELAY * CONCURRENT_CALLS
    assert len(answers) == CONCURRENT_CALLS
    assert answers[0] == answers[1]


def same_error(
    ours: AuthenticationError | NotFoundError,
    reference: BaseException,
    status: int,
) -> None:
    assert ours.status_code == status
    match ours.__cause__:
        case NativeResponseLifecycleError():
            pass
        case object():
            raise AssertionError("the error does not carry the native error as its cause")
    assert type(ours).__name__ == type(reference).__name__


def test_auth_error_matches() -> None:
    with ResponsesServer() as server, pytest.raises(AuthenticationError) as ours_caught:
        call_get_with_bad_key(server.url)
    with ResponsesServer() as server, pytest.raises(
        LITELLM_ERRORS.AuthenticationError
    ) as reference_caught:
        call_litellm_get_with_bad_key(server.url)
    ours = ours_caught.value
    assert ours.status_code == UNAUTHORIZED
    match ours.__cause__:
        case NativeResponseLifecycleError():
            pass
        case object():
            raise AssertionError("the native error is not the cause")
    assert type(ours).__name__ == type(reference_caught.value).__name__


def test_delete_not_found_error() -> None:
    with ResponsesServer() as server, pytest.raises(NotFoundError) as ours_caught:
        call_delete_missing(server.url)
    with ResponsesServer() as server, pytest.raises(
        LITELLM_ERRORS.NotFoundError
    ) as reference_caught:
        call_litellm_delete_missing(server.url)
    same_error(ours_caught.value, reference_caught.value, NOT_FOUND)


RefusingCall: TypeAlias = Callable[[], ResultOrCoroutine]
REFUSALS: Final[tuple[tuple[RefusingCall, str], ...]] = (
    (partial(get_responses, RESPONSE_ID, client=object()), "client"),
    (partial(get_responses, RESPONSE_ID, shared_session=object()), "shared_session"),
    (partial(delete_responses, RESPONSE_ID, client=object()), "client"),
    (partial(delete_responses, RESPONSE_ID, shared_session=object()), "shared_session"),
    (partial(cancel_responses, RESPONSE_ID, client=object()), "client"),
    (partial(cancel_responses, RESPONSE_ID, shared_session=object()), "shared_session"),
    (partial(list_input_items, RESPONSE_ID, client=object()), "client"),
    (partial(list_input_items, RESPONSE_ID, shared_session=object()), "shared_session"),
    (partial(compact_responses, INPUT, GOOD_MODEL, client=object()), "client"),
    (partial(compact_responses, INPUT, GOOD_MODEL, shared_session=object()), "shared_session"),
)


@pytest.mark.parametrize(("call", "argument"), REFUSALS)
def test_client_is_refused(call: RefusingCall, argument: str) -> None:
    with pytest.raises(UnsupportedCallArgument) as caught:
        call()
    assert caught.value.argument == argument


# The lifecycle POST routes LiteLLM parses need created_at and output, which B7841's stub body lacks
class LifecycleHandler(BaseHTTPRequestHandler):
    owner: ClassVar["LifecycleServer"]

    def do_GET(self) -> None:
        self.owner.record(self.path, dict(self.headers.items()), {})
        self.answer()

    def do_DELETE(self) -> None:
        self.owner.record(self.path, dict(self.headers.items()), {})
        self.answer()

    def do_POST(self) -> None:
        declared = self.headers.get("Content-Length")
        raw = b"{}" if declared is None else self.rfile.read(int(declared))
        body = BODY.validate_json(raw)
        self.owner.record(self.path, dict(self.headers.items()), body)
        self.owner.begin()
        try:
            self.answer()
        finally:
            self.owner.end()

    def answer(self) -> None:
        if not self.authorized():
            return
        if self.command == "DELETE":
            deleted: dict[str, JsonValue] = {
                "id": RESPONSE_ID,
                "object": "response",
                "deleted": True,
            }
            self.reply(OK, deleted)
            return
        self.reply(OK, self.response_body())

    def authorized(self) -> bool:
        if self.headers.get("Authorization") == f"Bearer {GOOD_KEY}":
            return True
        denied: dict[str, JsonValue] = {
            "message": "Incorrect API key provided: bad-key",
            "type": "invalid_request_error",
        }
        self.reply(UNAUTHORIZED, {"error": denied})
        return False

    def response_body(self) -> dict[str, JsonValue]:
        if self.owner.answer_body is not None:
            return self.owner.answer_body
        return {
            "id": RESPONSE_ID,
            "object": "response",
            "created_at": CREATED_AT,
            "status": "completed",
            "model": GOOD_MODEL,
            "output": [],
            "usage": dict(USAGE),
        }

    def reply(self, status: int, payload: dict[str, JsonValue]) -> None:
        encoded = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


class LifecycleServer(ThreadingHTTPServer):
    daemon_threads = True
    calls: list[CallRecord]

    def __init__(self) -> None:
        super().__init__((HOST, 0), LifecycleHandler)
        self.calls = []
        self.delay = 0.0
        self.answer_body: dict[str, JsonValue] | None = None
        self.active = 0
        self.max_active = 0
        self.lock = threading.Lock()
        LifecycleHandler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    def begin(self) -> None:
        with self.lock:
            self.active += 1
            self.max_active = max(self.max_active, self.active)
        if self.delay:
            time.sleep(self.delay)

    def end(self) -> None:
        with self.lock:
            self.active -= 1

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}/v1"

    def record(self, path: str, headers: dict[str, str], body: dict[str, JsonValue]) -> None:
        self.calls.append({"path": path, "headers": headers, "body": body})

    @override
    def __enter__(self) -> Self:
        return self

    @override
    def __exit__(
        self,
        _exc_type: type[BaseException] | None,
        _exc_value: BaseException | None,
        _traceback: TracebackType | None,
    ) -> None:
        self.shutdown()
        self.server_close()
        self.thread.join()
