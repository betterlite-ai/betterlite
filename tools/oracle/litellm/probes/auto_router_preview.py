from typing import Final

from litellm.types.management_endpoints import auto_router_endpoints as wire
from pydantic import JsonValue, TypeAdapter, ValidationError
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

MESSAGES: Final = TypeAdapter(list[dict[str, JsonValue]])


class Output(Strict):
    status: int = 200
    messages: list[dict[str, JsonValue]] | None = None


class AutoRouterPreview(Operation):
    body: str
    pad: bool = False

    @override
    def run(self) -> Strict:
        body = self.body.ljust(1_048_577) if self.pad else self.body
        try:
            request = wire.AutoRouterRoutingTestRequest.model_validate_json(body)
        except ValidationError:
            return Output(status=422)
        return Output(messages=MESSAGES.validate_python(request.messages))
