import httpx
from litellm.proxy._experimental.mcp_server.faults import (
    classify_upstream_dcr_rejection,
    classify_upstream_token_rejection,
    dcr_fault_detail,
    render_token_fault,
)
from pydantic import JsonValue, TypeAdapter

from .inputs import Input, TokenBody
from .listing import listing, outcome
from .outputs import ListingOutput, OAuthOutput, OutcomeOutput


def run(input_value: Input) -> JsonValue:
    if input_value["operation"] == "list":
        return TypeAdapter(JsonValue).validate_json(
            TypeAdapter(ListingOutput).dump_json(listing(input_value))
        )
    if input_value["operation"] == "outcome":
        return TypeAdapter(JsonValue).validate_json(
            TypeAdapter(OutcomeOutput).dump_json(outcome(input_value))
        )
    response = httpx.Response(input_value["status"], text=input_value["body"])
    if input_value["operation"] == "token":
        fault = classify_upstream_token_rejection(response, input_value["source"], "oracle")
    else:
        fault = classify_upstream_dcr_rejection(response, "oracle")
    reply = render_token_fault(fault)
    output: OAuthOutput = {
        "status": reply.status_code,
        "body": TypeAdapter(TokenBody).validate_json(bytes(reply.body)),
        "headers": [
            ["Cache-Control", reply.headers["cache-control"]],
            ["Pragma", reply.headers["pragma"]],
        ],
        "dcr": dcr_fault_detail(fault),
    }
    return TypeAdapter(JsonValue).validate_json(TypeAdapter(OAuthOutput).dump_json(output))
