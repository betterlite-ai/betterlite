import json

from pydantic import JsonValue, TypeAdapter

import bedrock_services_batch_records as records
import bedrock_services_file_content as content
import bedrock_services_s3_listing as listing
import bedrock_services_s3_signing as signing
from bedrock_services_s3_listing.calls import Call, ListingCall
from bedrock_services_s3_listing.responses import FileReply

from .models import (
    BUCKET,
    CONTENT,
    DELETES,
    IDENTIFIER,
    JSON,
    LISTINGS,
    MAX_FILE_LIST_LIMIT,
    MODEL,
    NEXT,
    REQUESTS,
    SIGNED_FILES,
    STAMP,
    ListingRow,
    NextRow,
    Reply,
    RequestRow,
    Upload,
    failure,
    required,
)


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
    row = SIGNED_FILES.validate_python(result)["results"][0]
    file = required(row.get("file"), "uploaded file")
    return JSON.validate_json(json.dumps({
        "file": file, "data": handoff["data"], "url": handoff["url"],
    }))


def delete_file(file_id: str, replies: list[Reply]) -> JsonValue:
    call: Call = {
        "trusted": [("s3_bucket_name", BUCKET)], "file_id": file_id,
        "litellm_params": {"aws_region_name": "us-east-1"},
    }
    result = listing.run({"operation": "delete_request", "deletes": [call]})
    row = REQUESTS.validate_python(result)["results"][0]
    if row.get("failed"):
        return failure(row.get("status"))
    raw = replies[0]
    deleted_result = listing.run({
        "operation": "delete_response",
        "delete_responses": [{
            "additional_args": {"file_id": file_id}, "status": raw["status"], "body": raw["body"],
        }],
    })
    deleted_entry = DELETES.validate_python(deleted_result)["results"][0]
    if deleted_entry.get("failed"):
        return failure(deleted_entry.get("status"))
    deleted = required(deleted_entry.get("file"), "deleted file")
    return JSON.validate_json(json.dumps(deleted))


def read_file(file_id: str, replies: list[Reply]) -> JsonValue:
    call: Call = {
        "trusted": [("s3_bucket_name", BUCKET)], "file_id": file_id,
        "litellm_params": {"aws_region_name": "us-east-1"},
    }
    result = listing.run({"operation": "content_request", "contents": [call]})
    row = REQUESTS.validate_python(result)["results"][0]
    if row.get("failed"):
        return failure(row.get("status"))
    url = required(row.get("url"), "file content URL")
    raw = replies[0]
    download = content.run({"response": {
        "status_code": raw["status"], "body": [*raw["body"].encode()], "headers": [],
        "request": {"method": "GET", "url": url},
    }})
    outcome = CONTENT.validate_python(download)
    if not outcome["ok"]:
        error = required(outcome.get("error"), "file content error")
        return failure(error["status_code"])
    response = required(outcome.get("response"), "file content reply")
    return JSON.validate_json(json.dumps({"url": url, "body": [*response["body"]]}))


def list_request_row() -> RequestRow:
    call: Call = {
        "purpose": "batch", "trusted": [("s3_bucket_name", BUCKET)],
        "litellm_params": {"aws_region_name": "us-east-1"},
    }
    result = listing.run({"operation": "list_request", "requests": [call]})
    return REQUESTS.validate_python(result)["results"][0]


def list_page(raw: Reply, params: dict[str, JsonValue]) -> ListingRow:
    listing_call: ListingCall = {
        "body": raw["body"], "status": raw["status"],
        "trusted": [("s3_bucket_name", BUCKET)], "litellm_params": params,
    }
    result = listing.run({"operation": "list_response", "listings": [listing_call]})
    return LISTINGS.validate_python(result)["results"][0]


def next_listing(raw: Reply, params: dict[str, JsonValue]) -> NextRow:
    call: Call = {
        "status": raw["status"], "body": raw["body"],
        "trusted": [("s3_bucket_name", BUCKET)], "litellm_params": params,
    }
    result = listing.run({"operation": "next_request", "next": [call]})
    return NEXT.validate_python(result)["results"][0]


def pages(replies: list[Reply]) -> JsonValue:
    row = list_request_row()
    if row.get("failed"):
        return failure(row.get("status"))
    query = required(row.get("query"), "listing query")
    params = required(row.get("litellm_params"), "listing parameters")
    queries: list[dict[str, str]] = [query]
    files: list[FileReply] = []
    listed = 0
    for raw in replies[:2]:
        page = list_page(raw, params)
        if page.get("failed"):
            return failure(page.get("status"))
        page_files = required(page.get("files"), "listing files")
        files.extend(page_files[:max(MAX_FILE_LIST_LIMIT - listed, 0)])
        listed += len(page_files)
        if listed >= MAX_FILE_LIST_LIMIT:
            return JSON.validate_json(json.dumps({"files": files, "queries": queries}))
        next_row = next_listing(raw, params)
        if next_row.get("failed"):
            return failure(next_row.get("status"))
        follow = next_row.get("next")
        if follow is None:
            return JSON.validate_json(json.dumps({"files": files, "queries": queries}))
        queries.append(follow["query"])
        params = follow["litellm_params"]
    return failure(None)
