from typing import Literal

from litellm.caching.dual_cache import DualCache
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.router_utils.pre_call_checks.io_token_rate_limit_check import (
    io_token_reconcile_success,
    io_token_refund_failure,
    refund_stale_reservation_before_retry,
)
from pydantic import JsonValue
from typing_extensions import override

from probes.io_token_reservations import counter_value, seed
from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class Event(Strict):
    kind: Literal["success", "failure", "retry", "client_request"]
    usage: dict[str, JsonValue] | None = None


class Output(Strict):
    request: dict[str, JsonValue]
    counters: dict[str, int]


class IoTokenLimits(Operation):
    request: dict[str, JsonValue]
    counters: dict[str, int]
    events: list[Event]

    @override
    def run(self) -> Strict:
        cache = DualCache(in_memory_cache=InMemoryCache())
        for key, value in self.counters.items():
            seed(cache, key, value)
        for event in self.events:
            match event.kind:
                case "success":
                    io_token_reconcile_success(cache, self.request, {"usage": event.usage})
                case "failure":
                    io_token_refund_failure(cache, self.request)
                case "retry" | "client_request":
                    refund_stale_reservation_before_retry(cache, self.request)
        return Output(request=self.request, counters={key: counter_value(cache, key) for key in self.counters})
