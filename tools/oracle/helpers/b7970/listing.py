import httpx
from litellm.proxy._experimental.mcp_server.exceptions import MCPServerListError, MCPUpstreamAuthError
from litellm.proxy._experimental.mcp_server.faults.list_outcomes import (
    ServerListFault,
    ServerListOk,
    classify_list_exception,
    list_fault_http_status,
    outcome_wire_value,
    raise_classified_list_failure,
    upstream_auth_challenge,
)
from pydantic import JsonValue, TypeAdapter

from .inputs import Fault, Kind, Listing, Outcome


def exception_kind(kind: Kind) -> Exception:
    if kind["type"] == "server_list":
        fault = ServerListFault(tag=kind["tag"], status_code=kind["status_code"])
        return MCPServerListError(fault, "server")
    if kind["type"] == "upstream_auth":
        return MCPUpstreamAuthError(kind["status"], None, "server")
    if kind["type"] == "timeout":
        return TimeoutError()
    if kind["type"] == "connection":
        return ConnectionError()
    if kind["type"] == "http_timeout":
        return httpx.ReadTimeout("timeout")
    if kind["type"] == "http_transport":
        return httpx.ConnectError("connection")
    return RuntimeError()


def listing(input_value: Listing) -> JsonValue:
    error = exception_kind(input_value["failure"]["kind"])
    tail = error
    for view in input_value["failure"]["responses"]:
        challenge = view["www_authenticate"]
        headers = {} if challenge is None else {"www-authenticate": challenge}
        response = httpx.Response(view["status"], headers=headers)
        cause = httpx.HTTPStatusError(
            "response", request=httpx.Request("GET", "https://mcp.test"), response=response
        )
        tail.__cause__ = cause
        tail = cause
    fault = classify_list_exception(error)
    return TypeAdapter(JsonValue).validate_python(
        {
            "fault": TypeAdapter(Fault).validate_json(fault.model_dump_json()),
            "challenge": upstream_auth_challenge(error),
            "carrier": carrier_value(error, input_value["suppress_challenge"]),
        }
    )


def carrier_value(error: Exception, suppress_challenge: bool) -> JsonValue:
    try:
        raise_classified_list_failure(error, "server", suppress_challenge)
    except MCPUpstreamAuthError as auth:
        return TypeAdapter(JsonValue).validate_python(
            {
                "type": "upstream_auth",
                "status_code": auth.status_code,
                "www_authenticate": auth.www_authenticate,
                "server_name": auth.server_name,
            }
        )
    except MCPServerListError as failed:
        fault = TypeAdapter(ServerListFault).validate_python(failed.fault)
        return TypeAdapter(JsonValue).validate_python(
            {
                "type": "server_list",
                "fault": TypeAdapter(Fault).validate_json(fault.model_dump_json()),
                "server_name": failed.server_name,
            }
        )


def outcome(input_value: Outcome) -> JsonValue:
    raw_fault = input_value["fault"]
    if raw_fault is None:
        value = ServerListOk(tool_count=input_value["tool_count"])
        return TypeAdapter(JsonValue).validate_python(
            {"wire": outcome_wire_value(value), "http": None}
        )
    fault = ServerListFault(tag=raw_fault["tag"], status_code=raw_fault["status_code"])
    return TypeAdapter(JsonValue).validate_python(
        {"wire": outcome_wire_value(fault), "http": list_fault_http_status(fault)}
    )
