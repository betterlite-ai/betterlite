from typing_extensions import override

from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true


class AutomaticRouterPipeline(Operation):
    @override
    def run(self) -> Strict:
        # routing_component_oracle's stub test pins this answer, so the b021 helper runs the pre-routing hook instead
        raise ProbeError("unknown_operation", "automatic_router_pipeline is not built")
