import xml.etree.ElementTree as ET
from collections.abc import Awaitable
from typing import Final, Literal

import fastuuid
import httpx
import litellm
from litellm.llms.bedrock.common_utils import BedrockError
from litellm.llms.custom_httpx.http_handler import HTTPHandler
from litellm.types.llms.openai import CreateBatchRequest
from litellm.types.utils import LiteLLMBatch, LlmProviders
from litellm.utils import ProviderConfigManager
from pydantic import JsonValue, TypeAdapter

import bedrock_services_batch_call as jobs
import bedrock_services_batch_create as create
import bedrock_services_batch_records as records
import bedrock_services_batch_status as retrieval
import bedrock_services_file_content as content
import bedrock_services_s3_listing as listing
import bedrock_services_s3_signing as signing
from bedrock_services_s3_listing.calls import Call, params_of, reset_environment
from bedrock_services_s3_listing.responses import FileReply

from . import models

litellm.suppress_debug_info = True
SYNC_CALL: Final = False


def upload(text: str) -> JsonValue:
    handoff = TypeAdapter(models.Upload).validate_python(records.run({
        "function": "create_file_request", "model": models.MODEL, "purpose": "batch",
        "file": {"filename": "input.jsonl", "content_type": "application/jsonl", "content": text},
        "optional_params": {}, "environment": {}, "model_cost": {}, "model_alias_map": {},
        "litellm_params": {"s3_bucket_name": models.BUCKET, "aws_region_name": "us-east-1"},
        "uuid": models.IDENTIFIER, "now": models.STAMP,
    }))
    result = signing.run({
        "operation": "file_response", "errors": [],
        "responses": [
            {"litellm_params": handoff["litellm_params"], "headers": [], "now": models.STAMP},
        ],
    })
    row = models.ROWS.validate_python(result)["results"][0]
    file = models.required(row.get("file"), "uploaded file")
    payload = {"file": file, "data": handoff["data"], "url": handoff["url"]}
    return models.JSON.validate_python(payload)


def signed_file_row(
    operation: Literal["delete_request", "content_request"], file_id: str,
) -> models.Row:
    call: Call = {
        "trusted": [("s3_bucket_name", models.BUCKET)], "file_id": file_id,
        "litellm_params": {"aws_region_name": "us-east-1"},
    }
    if operation == "delete_request":
        signed = listing.run({"operation": "delete_request", "deletes": [call]})
        return models.ROWS.validate_python(signed)["results"][0]
    signed = listing.run({"operation": "content_request", "contents": [call]})
    return models.ROWS.validate_python(signed)["results"][0]


def delete_file(file_id: str, replies: list[models.Reply]) -> JsonValue:
    row = signed_file_row("delete_request", file_id)
    if row.get("failed"):
        return models.failure(row.get("status"))
    entry = models.ROWS.validate_python(listing.run({
        "operation": "delete_response",
        "delete_responses": [{
            "additional_args": {"file_id": file_id}, "status": replies[0]["status"],
            "body": replies[0]["body"],
        }],
    }))["results"][0]
    if entry.get("failed"):
        return models.failure(entry.get("status"))
    deleted = models.required(entry.get("file"), "deleted file")
    return models.JSON.validate_python(deleted)


def read_file(file_id: str, replies: list[models.Reply]) -> JsonValue:
    row = signed_file_row("content_request", file_id)
    if row.get("failed"):
        return models.failure(row.get("status"))
    url = models.required(row.get("url"), "file content URL")
    outcome = models.CONTENT.validate_python(content.run({"response": {
        "status_code": replies[0]["status"], "body": [*replies[0]["body"].encode()], "headers": [],
        "request": {"method": "GET", "url": url}}}))
    if not outcome["ok"]:
        error = models.required(outcome.get("error"), "file content error")
        return models.failure(error["status_code"])
    response = models.required(outcome.get("response"), "file content reply")
    return {"url": url, "body": models.JSON.validate_python(response["body"])}


def pages(replies: list[models.Reply]) -> JsonValue:
    reset_environment(None)
    config = ProviderConfigManager.get_provider_files_config("", LlmProviders.BEDROCK)
    if config is None:
        raise ValueError("missing Bedrock files configuration")
    params = params_of({"aws_region_name": "us-east-1"}, [("s3_bucket_name", models.BUCKET)])
    recorder = models.Recorder(replies)
    client = HTTPHandler(client=httpx.Client(transport=httpx.MockTransport(recorder)))
    try:
        result = models.HANDLER.list_files(
            "batch", config, params, {}, models.ProbeLogging(), SYNC_CALL, client, 600.0,
        )
    except BedrockError as error:
        return models.failure(error.status_code)
    except (ValueError, ET.ParseError):
        return models.failure(None)
    match result:
        case list():
            files: list[FileReply] = [
                TypeAdapter(FileReply).validate_json(item.model_dump_json()) for item in result
            ]
            payload = {"files": files, "queries": recorder.queries}
            return models.JSON.validate_python(payload)
        case Awaitable():
            raise TypeError("the file listing handler returned an awaitable")


def batch_status(job: models.Job) -> JsonValue:
    return {
        "id": job["id"], "status": job["status"], "output": job.get("output_file_id"),
        "errors": models.JSON.validate_python(job.get("errors")),
    }


def creation(file_id: str, reply: models.Reply) -> JsonValue:
    reset_environment(None)
    fastuuid.uuid4 = create.FixedUuid(models.IDENTIFIER)
    config = ProviderConfigManager.get_provider_batches_config(models.MODEL, LlmProviders.BEDROCK)
    if config is None:
        raise ValueError("missing Bedrock batches configuration")
    recorder = models.Recorder([reply])
    client = HTTPHandler(client=httpx.Client(transport=httpx.MockTransport(recorder)))
    request: CreateBatchRequest = {
        "input_file_id": file_id,
        "completion_window": "24h",
        "endpoint": "/v1/chat/completions",
    }
    params: dict[str, JsonValue] = {
        "aws_batch_role_arn": "arn:aws:iam::111:role/batch",
        "aws_region_name": "us-east-1",
        "s3_output_bucket_name": "export",
    }
    try:
        created = models.HANDLER.create_batch(
            request, params, config, {}, None, None, models.ProbeLogging(), SYNC_CALL, client,
            600.0, models.MODEL,
        )
    except BedrockError as error:
        return models.failure(error.status_code)
    match created:
        case Awaitable():
            raise TypeError("the batch handler returned an awaitable")
        case LiteLLMBatch() as batch:
            body = recorder.body
            if body is None:
                raise ValueError("the batch handler sent no request")
            job = TypeAdapter(models.Job).validate_json(batch.model_dump_json())
            bedrock_request = models.BATCH_REQUEST.validate_json(body)
            return {
                "request": models.JSON.validate_python(bedrock_request),
                "id": job["id"],
                "status": job["status"],
                "input": job["input_file_id"],
            }


def status(kind: str, identifier: str, replies: list[models.Reply]) -> JsonValue:
    if kind == "retrieve":
        raw = replies[0]
        response = retrieval.run({
            "operation": "decode", "now": models.STAMP, "status_code": raw["status"],
            "bodies": [raw["body"]],
        })
        value = models.DECODED.validate_python(response)["values"][0]
        if not value["ok"]:
            return models.failure(None)
        return batch_status(models.required(value.get("batch"), "retrieved batch"))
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
    outcome = models.JOB_OUTCOMES.validate_python(result)
    error = outcome.get("error")
    if error is not None:
        return models.failure(error["status"], error["code"])
    return batch_status(models.required(outcome.get("batch"), "batch job"))
