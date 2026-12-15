import json
from typing import Literal

from pydantic import JsonValue, TypeAdapter

import bedrock_services_batch_call as jobs
import bedrock_services_batch_create as create
import bedrock_services_batch_status as retrieval

from .models import (
    CALLS,
    DECODED,
    IDENTIFIER,
    JOB_OUTCOMES,
    JSON,
    MODEL,
    STAMP,
    Job,
    Reply,
    failure,
    required,
)


def batch_status(job: Job) -> JsonValue:
    return JSON.validate_json(json.dumps({
        "id": job["id"], "status": job["status"], "output": job.get("output_file_id"),
        "errors": job.get("errors"),
    }))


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
    created = CALLS.validate_python(result)["calls"][0]
    job = TypeAdapter(Job).validate_python(created.get("reply"))
    sent = CALLS.validate_python(wire)["calls"][0]
    return JSON.validate_json(json.dumps({
        "request": sent.get("request"), "id": job["id"], "status": job["status"],
        "input": job["input_file_id"],
    }))


def status(kind: str, identifier: str, replies: list[Reply]) -> JsonValue:
    if kind == "retrieve":
        raw = replies[0]
        response = retrieval.run({
            "operation": "decode", "now": STAMP, "status_code": raw["status"],
            "bodies": [raw["body"]],
        })
        value = DECODED.validate_python(response)["values"][0]
        if not value["ok"]:
            return failure(None)
        return batch_status(required(value.get("batch"), "retrieved batch"))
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
    outcome = JOB_OUTCOMES.validate_python(result)
    error = outcome.get("error")
    if error is not None:
        return failure(error["status"], error["code"])
    return batch_status(required(outcome.get("batch"), "batch job"))
