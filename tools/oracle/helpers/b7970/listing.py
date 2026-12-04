import httpx
from litellm.proxy._experimental.mcp_server.exceptions import (
    MCPServerListError,
    MCPUpstreamAuthError,
)
from litellm.proxy._experimental.mcp_server.faults.list_outcomes import (
    ServerListFault,
    ServerListOk,
    classify_list_exception,
    list_fault_http_status,
    outcome_wire_value,
    raise_classified_list_failure,
    upstream_auth_challenge,
)
from pydantic import TypeAdapter

from .inputs import Fault, Kind, Listing, Outcome
from .outputs import AuthCarrier, Carrier, FaultCarrier, ListingOutput, OutcomeOutput, OutcomeWire


def exception_kind(kind: Kind) -> Exception:
    if kind["type"] == "server_list":
        fault = ServerListFault(tag=kind["tag"], status_code=kind["status_code"])
        return MCPServerListError(fault, "server")
    if kind["type"] == "upstream_auth":
        return MCPUpstreamAuthError(kind["status"], None, "server")
    failure: Exception
    if kind["type"] == "timeout":
        failure = TimeoutError()
    elif kind["type"] == "connection":
        failure = ConnectionError()
    elif kind["type"] == "http_timeout":
        failure = httpx.ReadTimeout("timeout")
    elif kind["type"] == "http_transport":
        failure = httpx.ConnectError("connection")
    else:
        failure = RuntimeError()
    return failure


def listing(input_value: Listing) -> ListingOutput:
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
    return {
        "fault": TypeAdapter(Fault).validate_json(fault.model_dump_json()),
        "challenge": upstream_auth_challenge(error),
        "carrier": carrier_value(error, suppress_challenge=input_value["suppress_challenge"]),
    }


def carrier_value(error: Exception, *, suppress_challenge: bool) -> Carrier:
    try:
        raise_classified_list_failure(error, "server", suppress_challenge)
    except MCPUpstreamAuthError as auth:
        auth_carrier: AuthCarrier = {
            "type": "upstream_auth",
            "status_code": auth.status_code,
            "www_authenticate": auth.www_authenticate,
            "server_name": auth.server_name,
        }
        return auth_carrier
    except MCPServerListError as failed:
        fault = TypeAdapter(ServerListFault).validate_python(failed.fault)
        fault_carrier: FaultCarrier = {
            "type": "server_list",
            "fault": TypeAdapter(Fault).validate_json(fault.model_dump_json()),
            "server_name": failed.server_name,
        }
        return fault_carrier


def outcome(input_value: Outcome) -> OutcomeOutput:
    raw_fault = input_value["fault"]
    if raw_fault is None:
        success = ServerListOk(tool_count=input_value["tool_count"])
        return {
            "wire": TypeAdapter(OutcomeWire).validate_python(outcome_wire_value(success)),
            "http": None,
        }
    fault = ServerListFault(tag=raw_fault["tag"], status_code=raw_fault["status_code"])
    return {
        "wire": TypeAdapter(OutcomeWire).validate_python(outcome_wire_value(fault)),
        "http": list_fault_http_status(fault),
    }
