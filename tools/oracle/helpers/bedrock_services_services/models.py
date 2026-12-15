from typing import Final, Literal, NotRequired, TypeAlias, TypedDict, TypeVar

import litellm
from pydantic import JsonValue, TypeAdapter

from bedrock_services_s3_listing.responses import FileDeletedReply, FileReply

litellm.suppress_debug_info = True

MODEL: Final = "amazon.titan-embed-text-v2:0"
BUCKET: Final = "store/base"
STAMP: Final = 1_704_067_200
IDENTIFIER: Final = "11111111-2222-4333-8444-555555555555"
MAX_FILE_LIST_LIMIT: Final = 10_000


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


class FailureRow(TypedDict, total=False):
    failed: bool
    status: int | None


class SignedFileRow(FailureRow, total=False):
    file: FileReply


class RequestRow(FailureRow, total=False):
    url: str
    query: dict[str, str]
    litellm_params: dict[str, JsonValue]


class ListingRow(FailureRow, total=False):
    files: list[FileReply]


class DeleteRow(FailureRow, total=False):
    file: FileDeletedReply


class SignedListing(TypedDict):
    url: str
    query: dict[str, str]
    litellm_params: dict[str, JsonValue]


class NextRow(FailureRow, total=False):
    next: SignedListing | None


class ContentReply(TypedDict):
    body: list[int]


class ContentError(TypedDict):
    status_code: int


class ContentOutcome(TypedDict):
    ok: bool
    response: NotRequired[ContentReply]
    error: NotRequired[ContentError]


class JobFailure(TypedDict):
    code: str | None
    line: int | None
    message: str | None
    param: str | None


class JobErrors(TypedDict):
    data: list[JobFailure] | None
    object: str | None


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


class Created(TypedDict, total=False):
    request: JsonValue
    reply: Job


class Fetch(TypedDict, total=False):
    body: JsonValue
    error: str


class SignedFileResult(TypedDict):
    results: list[SignedFileRow]
    errors: list[JsonValue]


RequestRows: TypeAlias = dict[Literal["results"], list[RequestRow]]
ListingRows: TypeAlias = dict[Literal["results"], list[ListingRow]]
DeleteRows: TypeAlias = dict[Literal["results"], list[DeleteRow]]
RetrieveRows: TypeAlias = dict[Literal["results"], list[FailureRow]]
NextRows: TypeAlias = dict[Literal["results"], list[NextRow]]
Decoded: TypeAlias = dict[Literal["values"], list[DecodedValue]]
Calls: TypeAlias = dict[Literal["calls"], list[Created]]
Outcomes: TypeAlias = dict[Literal["results"], list[dict[str, Fetch]]]

SIGNED_FILES: Final = TypeAdapter(SignedFileResult)
REQUESTS: Final = TypeAdapter(RequestRows)
LISTINGS: Final = TypeAdapter(ListingRows)
DELETES: Final = TypeAdapter(DeleteRows)
RETRIEVES: Final = TypeAdapter(RetrieveRows)
NEXT: Final = TypeAdapter(NextRows)
CONTENT: Final = TypeAdapter(ContentOutcome)
JOB_OUTCOMES: Final = TypeAdapter(JobOutcome)
DECODED: Final = TypeAdapter(Decoded)
CALLS: Final = TypeAdapter(Calls)
TEXT: Final = TypeAdapter(str)
JSON: Final = TypeAdapter(JsonValue)
Present = TypeVar("Present")


def required(value: Present | None, name: str) -> Present:
    if value is None:
        raise ValueError(f"{name} is required")
    return value


def failure(status: int | None, code: str | None = None) -> JsonValue:
    return {
        "error": {"status": status, "type": None, "param": None, "code": code},
    }
