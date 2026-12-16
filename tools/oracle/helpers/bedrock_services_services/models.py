from collections.abc import Awaitable, Callable, Iterator
from typing import Final, Literal, NotRequired, Protocol, TypedDict, TypeVar

import httpx
import litellm
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.llms.base_llm.batches.transformation import BaseBatchesConfig
from litellm.llms.base_llm.files.transformation import BaseFilesConfig
from litellm.llms.custom_httpx.http_handler import AsyncHTTPHandler, HTTPHandler
from litellm.llms.custom_httpx.llm_http_handler import BaseLLMHTTPHandler
from litellm.types.llms.bedrock import BedrockCreateBatchRequest
from litellm.types.llms.openai import CreateBatchRequest, OpenAIFileObject
from litellm.types.utils import LiteLLMBatch
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from bedrock_services_s3_listing.responses import FileDeletedReply, FileReply

litellm.suppress_debug_info = True

MODEL: Final = "amazon.titan-embed-text-v2:0"
BUCKET: Final = "store/base"
STAMP: Final = 1_704_067_200
IDENTIFIER: Final = "11111111-2222-4333-8444-555555555555"


class Image(TypedDict):
    url: str
    data: str | None
    batch: bool


class Action(TypedDict):
    kind: Literal[
        "upload", "metadata", "content", "delete", "list", "create", "retrieve",
        "status", "cancel", "list_batches", "images",
    ]
    value: NotRequired[str | Image]


class Reply(TypedDict):
    status: int
    body: str


class Input(TypedDict):
    action: Action
    replies: list[Reply]


class Upload(TypedDict):
    data: str
    url: str
    litellm_params: dict[str, JsonValue]


class Row(TypedDict, total=False):
    failed: bool
    status: int | None
    url: str
    file: FileReply | FileDeletedReply


class Results(TypedDict):
    results: list[Row]


class ContentReply(TypedDict):
    body: list[int]


class ContentError(TypedDict):
    status_code: int


class ContentOutcome(TypedDict):
    ok: bool
    response: NotRequired[ContentReply]
    error: NotRequired[ContentError]


class JobFailure(TypedDict, total=False):
    code: str | None
    line: int | None
    message: str | None
    param: str | None


class JobErrors(TypedDict, total=False):
    object: str | None
    data: list[JobFailure] | None


class Job(TypedDict):
    id: str
    status: str
    input_file_id: str
    output_file_id: NotRequired[str | None]
    errors: NotRequired[JobErrors | None]


class JobError(TypedDict):
    status: int | None
    code: str | None


class JobOutcome(TypedDict, total=False):
    batch: Job | None
    error: JobError | None


class DecodedValue(TypedDict):
    ok: bool
    batch: NotRequired[Job]


class Fetch(TypedDict, total=False):
    body: JsonValue
    error: str


ROWS: Final = TypeAdapter(Results)
CONTENT: Final = TypeAdapter(ContentOutcome)
JOB_OUTCOMES: Final = TypeAdapter(JobOutcome)
DECODED: Final = TypeAdapter(dict[Literal["values"], list[DecodedValue]])
OUTCOMES: Final = TypeAdapter(dict[Literal["results"], list[dict[str, Fetch]]])
TEXT: Final = TypeAdapter(str)
JSON: Final = TypeAdapter(JsonValue)
BATCH_REQUEST: Final = TypeAdapter(BedrockCreateBatchRequest)
Present = TypeVar("Present")


class ServicesHandler(Protocol):
    @property
    def list_files(self) -> Callable[
        [str | None, BaseFilesConfig, dict[str, JsonValue], dict[str, str], Logging,
         bool, HTTPHandler | AsyncHTTPHandler, float],
        list[OpenAIFileObject] | Awaitable[list[OpenAIFileObject]]]: ...

    @property
    def create_batch(self) -> Callable[
        [CreateBatchRequest, dict[str, JsonValue], BaseBatchesConfig, dict[str, str], str | None,
         str | None, Logging, bool, HTTPHandler | AsyncHTTPHandler, float, str],
        LiteLLMBatch | Awaitable[LiteLLMBatch]]: ...


class ProbeLogging(Logging):
    @override
    def __init__(self) -> None: ...

    @override
    def pre_call(self, *args: JsonValue, **params: JsonValue) -> None:
        del args, params


class Recorder:
    def __init__(self, replies: list[Reply]) -> None:
        self.replies: Iterator[Reply] = iter(replies)
        self.queries: list[dict[str, str]] = []
        self.body: bytes | None = None

    def __call__(self, request: httpx.Request) -> httpx.Response:
        self.queries.append(dict(request.url.params.multi_items()))
        self.body = request.read()
        reply = next(self.replies)
        return httpx.Response(reply["status"], content=reply["body"].encode(), request=request)


HANDLER: ServicesHandler = BaseLLMHTTPHandler()


def required(value: Present | None, name: str) -> Present:
    if value is None:
        raise ValueError(f"{name} is required")
    return value


def failure(status: int | None, code: str | None = None) -> JsonValue:
    return {
        "error": {"status": status, "type": None, "param": None, "code": code},
    }
