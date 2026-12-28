import asyncio
import time as time_module
from collections.abc import Callable, Coroutine, Mapping
from typing import Final, Literal

from litellm.exceptions import BadRequestError, ContextWindowExceededError
from litellm.router_strategy.complexity_router import context_compaction
from litellm.router_strategy.complexity_router.config import ContextCompactionConfig
from litellm.router_strategy.complexity_router.context_compaction import (
    CompactionState,
    native_compaction_call,
    reject_recursive_compactor,
)
from pydantic import BaseModel, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

REAL_TIME: Final = (time_module.time, time_module.monotonic)
_WINDOW_PREFIX: Final = "litellm.ContextWindowExceededError: litellm.BadRequestError: Context compaction: "
_REQUEST_PREFIX: Final = "litellm.BadRequestError: Context compaction: "
_COMPACT_TO_FIT: Callable[..., Coroutine[object, object, Mapping[str, JsonValue]]] = TypeAdapter(
    Callable[..., Coroutine[object, object, Mapping[str, JsonValue]]]
).validate_python(context_compaction.compact_to_fit)


class ChatReply(BaseModel):
    choices: list[dict[str, JsonValue]]


class ProbeRouter:
    enable_pre_call_checks: bool = False

    def __init__(self, compactor: dict[str, JsonValue], summary: str | None) -> None:
        self.compactor: dict[str, JsonValue] = compactor
        self.summary: str | None = summary
        self.metadata: JsonValue = None

    def get_model_list(self, model_name: str) -> list[dict[str, JsonValue]] | None:
        return [self.compactor] if model_name == "compactor" else None

    def get_router_model_info(self, deployment: dict[str, JsonValue], **_kwargs: object) -> JsonValue:
        return deployment["model_info"]

    def _count_pre_call_check_tokens(self, messages: list[dict[str, JsonValue]] | None, **_kwargs: object) -> int:
        contents = [message.get("content") for message in messages or []]
        return sum(len(content) for content in contents if isinstance(content, str))

    async def acompletion(self, **kwargs: JsonValue) -> ChatReply:
        self.metadata = kwargs.get("metadata")
        if self.summary is None:
            _ = await asyncio.Event().wait()
        block: dict[str, JsonValue] = {"type": "compaction", "signature": "sig", "content": self.summary}
        fields: dict[str, JsonValue] = {"compaction_blocks": [block]}
        message: dict[str, JsonValue] = {"role": "assistant", "content": None, "provider_specific_fields": fields}
        return ChatReply(choices=[{"message": message}])


class RouterCompactionOutput(Strict):
    outcome: Literal["ok", "bad_request", "context_window_exceeded", "timeout"]
    messages: JsonValue = None
    reason: str | None = None
    summary_metadata: JsonValue = None


class RouterCompaction(Operation):
    recursive: bool
    model: str
    messages: list[dict[str, JsonValue]]
    extra: dict[str, JsonValue]
    target_window: int
    target_output: int
    compactor_model: str
    compactor_window: int
    compactor_output: int
    native: list[str]
    summary: str | None
    trigger_ratio: float
    max_tokens: int
    timeout_seconds: float

    @override
    def run(self) -> RouterCompactionOutput:
        compactor: dict[str, JsonValue] = {
            "litellm_params": {"model": self.compactor_model},
            "model_info": {"max_input_tokens": self.compactor_window, "max_output_tokens": self.compactor_output},
        }
        router = ProbeRouter(compactor, self.summary)
        # the probe protocol freezes time.monotonic, and asyncio.wait_for's summary deadline is a timer on it
        frozen = (time_module.time, time_module.monotonic)
        time_module.time, time_module.monotonic = REAL_TIME
        try:
            messages = asyncio.run(self._compact(router))
        except ContextWindowExceededError as error:
            reason = str(error.message).removeprefix(_WINDOW_PREFIX)
            return RouterCompactionOutput(
                outcome="context_window_exceeded", reason=reason, summary_metadata=router.metadata
            )
        except BadRequestError as error:
            reason = str(error.message).removeprefix(_REQUEST_PREFIX)
            return RouterCompactionOutput(outcome="bad_request", reason=reason, summary_metadata=router.metadata)
        except TimeoutError:
            return RouterCompactionOutput(outcome="timeout", summary_metadata=router.metadata)
        finally:
            time_module.time, time_module.monotonic = frozen
        return RouterCompactionOutput(outcome="ok", messages=messages, summary_metadata=router.metadata)

    async def _compact(self, router: ProbeRouter) -> JsonValue:
        if self.recursive:
            with native_compaction_call():
                reject_recursive_compactor(self.model)
            return None
        config = ContextCompactionConfig(
            model=None,
            trigger_ratio=self.trigger_ratio,
            max_tokens=self.max_tokens,
            timeout_seconds=self.timeout_seconds,
        )
        state = CompactionState(config=config, candidates=("compactor",), parent_model="auto-router", surface="chat")
        payload: dict[str, object] = {
            "model": self.model,
            "messages": self.messages,
            **self.extra,
            "_context_compaction_state": state,
        }
        deployment: dict[str, JsonValue] = {
            "litellm_params": {"model": "target"},
            "model_info": {"max_input_tokens": self.target_window, "max_output_tokens": self.target_output},
        }
        compacted = await _COMPACT_TO_FIT(router, deployment, payload, "chat")
        return compacted.get("messages")
