from typing import Final, Literal, NotRequired, TypedDict

import litellm
from litellm.types.utils import LIST_BATCHES_SUPPORTED_PROVIDERS, LlmProviders
from litellm.utils import ProviderConfigManager
from pydantic import JsonValue, TypeAdapter

import bedrock_services_batch_call as jobs
import bedrock_services_batch_create as create
import bedrock_services_batch_records as records
import bedrock_services_batch_status as retrieval
import bedrock_services_file_content as content
import bedrock_services_responses as responses
import bedrock_services_s3_listing as listing
import bedrock_services_s3_signing as signing
from bedrock_services_s3_listing.calls import Call, ListingCall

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
    files: list[JsonValue]
    file: JsonValue
    url: str
    query: JsonValue


class Rows(TypedDict):
    results: list[Row]


class Binary(TypedDict):
    body: list[int]


class Download(TypedDict):
    response: Binary


class Job(TypedDict):
    id: str
    status: str
    input_file_id: str
    output_file_id: NotRequired[str | None]


class Current(TypedDict):
    batch: Job


class Decoded(TypedDict):
    values: list[Current]


class Created(TypedDict, total=False):
    request: JsonValue
    reply: Job


class Calls(TypedDict):
    calls: list[Created]


class Fetch(TypedDict, total=False):
    body: JsonValue
    error: str


class Outcomes(TypedDict):
    results: list[dict[str, Fetch]]


ROWS: Final = TypeAdapter(Rows)
CALLS: Final = TypeAdapter(Calls)
TEXT: Final = TypeAdapter(str)


def upload(text: str) -> JsonValue:
    handoff = TypeAdapter(Upload).validate_python(records.run({
        "function": "create_file_request", "model": MODEL, "purpose": "batch",
        "file": {"filename": "input.jsonl", "content_type": "application/jsonl", "content": text},
        "optional_params": {}, "environment": {}, "model_cost": {}, "model_alias_map": {},
        "litellm_params": {"s3_bucket_name": BUCKET, "aws_region_name": "us-east-1"},
        "uuid": IDENTIFIER, "now": STAMP,
    }))
    result = signing.run({
        "operation": "file_response", "errors": [],
        "responses": [{"litellm_params": handoff["litellm_params"], "headers": [], "now": STAMP}],
    })
    file = ROWS.validate_python(result)["results"][0].get("file")
    return {"file": file, "data": handoff["data"], "url": handoff["url"]}


def lookup(kind: str, file_id: str, replies: list[Reply]) -> JsonValue:
    call: Call = {
        "trusted": [("s3_bucket_name", BUCKET)], "file_id": file_id,
        "litellm_params": {"aws_region_name": "us-east-1"},
    }
    if kind == "content":
        result = listing.run({"operation": "content_request", "contents": [call]})
    else:
        result = listing.run({"operation": "delete_request", "deletes": [call]})
    row = ROWS.validate_python(result)["results"][0]
    if row.get("failed"):
        return {"error": row.get("status")}
    raw = replies[0]
    if kind == "delete":
        deleted = listing.run({
            "operation": "delete_response",
            "delete_responses": [{
                "additional_args": {"file_id": file_id}, "status": raw["status"],
                "body": raw["body"],
            }],
        })
        return ROWS.validate_python(deleted)["results"][0].get("file")
    download = content.run({"response": {
        "status_code": raw["status"], "body": [*raw["body"].encode()], "headers": [],
        "request": {"method": "GET", "url": row.get("url")},
    }})
    body = TypeAdapter(Download).validate_python(download)["response"]["body"]
    return {"url": row.get("url"), "body": [*body]}


def pages(replies: list[Reply]) -> JsonValue:
    call: Call = {
        "purpose": "batch", "trusted": [("s3_bucket_name", BUCKET)],
        "litellm_params": {"aws_region_name": "us-east-1"},
    }
    initial = listing.run({"operation": "list_request", "requests": [call]})
    row = ROWS.validate_python(initial)["results"][0]
    listings: list[ListingCall] = [{
        "body": reply["body"], "status": reply["status"], "trusted": [("s3_bucket_name", BUCKET)],
        "litellm_params": {"_s3_list_files_purpose": "batch"},
    } for reply in replies]
    listed = listing.run({"operation": "list_response", "listings": listings})
    files: list[JsonValue] = []
    for page in ROWS.validate_python(listed)["results"]:
        if "files" in page:
            files.extend(page["files"])
    return {"files": files, "query": row.get("query")}


def creation(file_id: str, reply: Reply) -> JsonValue:
    scenario: dict[str, JsonValue] = {
        "model": MODEL, "input_file_id": file_id, "completion_window": "24h",
        "litellm_params": {
            "aws_batch_role_arn": "arn:aws:iam::111:role/batch", "aws_region_name": "us-east-1",
            "s3_output_bucket_name": "export",
        },
        "original_batch_request": {"input_file_id": file_id}, "response_body": reply["body"],
        "clock": [STAMP, STAMP], "uuid": IDENTIFIER, "now": STAMP,
    }
    wire = create.run({"operation": "input_24h_window", "scenarios": [scenario]})
    result = create.run({"operation": "create_status_mapping", "scenarios": [scenario]})
    job = TypeAdapter(Job).validate_python(CALLS.validate_python(result)["calls"][0].get("reply"))
    return {
        "request": CALLS.validate_python(wire)["calls"][0].get("request"),
        "id": job["id"], "status": job["status"], "input": job["input_file_id"],
    }


def status(kind: str, identifier: str, replies: list[Reply]) -> JsonValue:
    operation: Literal["cancel", "model_job_status"] = (
        "cancel" if kind == "cancel" else "model_job_status"
    )
    result = jobs.run({
        "operation": operation, "batch_id": identifier,
        "credentials": {"access_key_id": "AKIDEXAMPLE", "secret_access_key": create.TEST_KEY},
        "replies": [
            {"body": item["body"], "status": item["status"], "headers": {}} for item in replies
        ],
    })
    job = TypeAdapter(Current).validate_python(result)["batch"]
    return {"id": job["id"], "status": job["status"], "output": job.get("output_file_id")}


def image_call(image: Image) -> JsonValue:
    url = image["url"]
    data = image["data"]
    result = responses.run({"remote_url_inlined": [{
        "input": [{"type": "message", "role": "user", "content": [
            {"type": "input_image", "image_url": url, "detail": "auto"},
        ]}],
        "data_urls": {} if data is None else {url: data},
    }]})
    mode = "async" if image["batch"] else "sync"
    item = TypeAdapter(Outcomes).validate_python(result)["results"][0][mode]
    if "error" in item:
        return {"error": item["error"]}
    return item.get("body")


def batch_call(action: Action, replies: list[Reply], provider: LlmProviders) -> JsonValue:
    kind = action["kind"]
    if ProviderConfigManager.get_provider_batches_config(MODEL, provider) is None:
        raise ValueError("missing batch configuration")
    if kind == "list_batches":
        return {"supported": provider.value in LIST_BATCHES_SUPPORTED_PROVIDERS}
    identifier = TEXT.validate_python(action.get("value"))
    if kind == "create":
        return creation(identifier, replies[0])
    if kind == "retrieve":
        raw = replies[0]
        response = retrieval.run({
            "operation": "decode", "now": STAMP, "status_code": raw["status"],
            "bodies": [raw["body"]],
        })
        job = TypeAdapter(Decoded).validate_python(response)["values"][0]["batch"]
        return {"id": job["id"], "status": job["status"], "output": job.get("output_file_id")}
    return status(kind, identifier, replies)


def file_call(action: Action, replies: list[Reply], provider: LlmProviders) -> JsonValue:
    kind = action["kind"]
    if ProviderConfigManager.get_provider_files_config(MODEL, provider) is None:
        raise ValueError("missing file configuration")
    if kind == "list":
        return pages(replies)
    if kind == "metadata":
        result = listing.run({"operation": "retrieve", "retrieves": [{"file_id": "input"}]})
        return {"unsupported": ROWS.validate_python(result)["results"][0].get("failed")}
    text = TEXT.validate_python(action.get("value"))
    if kind == "upload":
        return upload(text)
    return lookup(kind, text, replies)


def run(input_value: Input) -> JsonValue:
    action = input_value["action"]
    replies = input_value["replies"]
    kind = action["kind"]
    if kind == "images":
        return image_call(TypeAdapter(Image).validate_python(action.get("value")))
    provider = LlmProviders.BEDROCK
    if kind in {"create", "retrieve", "status", "cancel", "list_batches"}:
        return batch_call(action, replies, provider)
    return file_call(action, replies, provider)
