from typing import NotRequired

from litellm.types.management_endpoints import auto_router_endpoints as wire
from pydantic import JsonValue, TypeAdapter, ValidationError
from typing_extensions import TypedDict, override

from probes.protocol import MAX_MESSAGE_BYTES, Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class WireBody(TypedDict):
    messages: list[dict[str, JsonValue]]
    system: NotRequired[str | list[dict[str, JsonValue]]]
    tools: NotRequired[list[dict[str, JsonValue]]]


class Output(Strict):
    status: int
    body: WireBody | None


class AutoRouterPreview(Operation):
    body: str
    pad: bool = False

    @override
    def run(self) -> Strict:
        body = self.body.ljust(MAX_MESSAGE_BYTES + 1) if self.pad else self.body
        try:
            request = wire.AutoRouterRoutingTestRequest.model_validate_json(body)
        except ValidationError:
            return Output(status=422, body=None)
        return Output(status=200, body=TypeAdapter(WireBody).validate_python(request.wire_body()))
