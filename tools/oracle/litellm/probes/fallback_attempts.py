import asyncio
from collections.abc import Callable, Coroutine, Mapping
from typing import Final, Literal, NotRequired, TypedDict
from unittest.mock import patch

import litellm
from litellm.exceptions import InternalServerError
from litellm.router import Router
from litellm.router_utils.add_retry_fallback_headers import get_fallback_error_info
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

MODEL = "openai/gpt-4o"
API_KEY = "sk-probe"
JSON_OBJECT = TypeAdapter(dict[str, JsonValue])
JSON_ITEMS = TypeAdapter(list[dict[str, JsonValue]])
# the pinned Router leaves async_function_with_fallbacks unannotated, so the probe binds the class entry
FALLBACK_ENTRY: Final[Callable[..., Coroutine[object, object, object]]] = TypeAdapter(
    Callable[..., Coroutine[object, object, object]]
).validate_python(Router.__dict__["async_function_with_fallbacks"])


class RouterMetadata(TypedDict):
    model_group: NotRequired[str | None]
    original_model_group: NotRequired[str | None]
    attempted_fallbacks: NotRequired[int | None]


BUCKET = TypeAdapter(RouterMetadata)


class ErrorInfo(Strict):
    type: str
    code: str | None


class Call(Strict):
    group: str
    depth: int | None
    max_fallbacks: int | None
    original: str | None
    attempted: int | None
    body: dict[str, JsonValue]


class Output(Strict):
    calls: list[Call]
    access: list[str]
    budget: list[str]
    attempted: int | None
    errors: list[ErrorInfo]
    error: ErrorInfo | None


def acompletion() -> None:
    pass


def afile_content() -> None:
    pass


def text_of(value: object) -> str | None:
    return value if isinstance(value, str) else None


def number_of(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def error_info(fields: Mapping[str, object]) -> ErrorInfo:
    return ErrorInfo(
        type=text_of(fields.get("type")) or "",
        code=text_of(fields.get("code")),
    )


class FallbackAttempts(Operation):
    model: str
    chains: list[dict[str, list[str | dict[str, JsonValue]]]] = Field(default_factory=list)
    steps: list[Literal["ok", "fail"]]
    denied: list[str] = Field(default_factory=list)
    over_budget: list[str] = Field(default_factory=list)
    body: dict[str, JsonValue] = Field(default_factory=dict)
    record: list[str] = Field(default_factory=list)
    original_function: Literal["acompletion", "afile_content"] = "acompletion"
    max_fallbacks: int = 5
    include_fallback_errors: bool = False

    @override
    def run(self) -> Output:
        return Scenario(self).execute()


class Scenario:
    def __init__(self, operation: FallbackAttempts) -> None:
        self.operation = operation
        self.bucket = "litellm_metadata" if "file" in operation.original_function else "metadata"
        self.steps = list(operation.steps)
        self.calls: list[Call] = []
        self.access: list[str] = []
        self.budget: list[str] = []

    def execute(self) -> Output:
        return asyncio.run(self.dispatch())

    def function(self) -> Callable[[], None]:
        match self.operation.original_function:
            case "afile_content":
                return afile_content
            case "acompletion":
                return acompletion

    def router(self) -> Router:
        model_list: list[dict[str, JsonValue]] = [
            {
                "model_name": self.operation.model,
                "litellm_params": {"model": MODEL, "api_key": API_KEY},
                "model_info": {"id": "probe"},
            }
        ]
        return Router(
            model_list=model_list,
            fallbacks=self.operation.chains,
            fallback_access_check=self.access_check,
            fallback_budget_check=self.budget_check,
            max_fallbacks=self.operation.max_fallbacks,
        )

    async def access_check(
        self, *, model: str, request_kwargs: Mapping[str, object], llm_router: Router
    ) -> bool:
        del request_kwargs, llm_router
        self.access.append(model)
        return model not in self.operation.denied

    async def budget_check(
        self, *, model: str, request_kwargs: Mapping[str, object], llm_router: Router
    ) -> bool:
        del request_kwargs, llm_router
        self.budget.append(model)
        return model not in self.operation.over_budget

    async def retries(self, *_args: object, **kwargs: object) -> object:
        self.calls.append(self.record(kwargs))
        if self.steps.pop(0) == "ok":
            return {}
        model = text_of(kwargs.get("model")) or ""
        raise InternalServerError(message="probe", model=model, llm_provider="openai")

    def record(self, kwargs: Mapping[str, object]) -> Call:
        bucket = BUCKET.validate_python(kwargs.get(self.bucket, {}))
        body = JSON_OBJECT.validate_python(
            {key: kwargs.get(key) for key in self.operation.record}
        )
        return Call(
            group=text_of(bucket.get("model_group")) or "",
            depth=number_of(kwargs.get("fallback_depth")),
            max_fallbacks=number_of(kwargs.get("max_fallbacks")),
            original=text_of(bucket.get("original_model_group")),
            attempted=number_of(bucket.get("attempted_fallbacks")),
            body=body,
        )

    async def dispatch(self) -> Output:
        router = self.router()
        kwargs: dict[str, object] = {
            "model": self.operation.model,
            self.bucket: {"model_group": self.operation.model, "model_group_alias": None},
            **self.operation.body,
            "original_function": self.function(),
        }
        if self.operation.include_fallback_errors:
            kwargs["include_fallback_errors"] = True
        with patch.object(router, "async_function_with_retries", self.retries):
            try:
                response: object = await FALLBACK_ENTRY(router, **kwargs)
            except InternalServerError as raised:
                return self.result(None, error_info(get_fallback_error_info(raised)))
        return self.result(response, None)

    def result(self, response: object, error: ErrorInfo | None) -> Output:
        attempted: int | None = None
        errors: list[ErrorInfo] = []
        if response is not None:
            envelope = JSON_OBJECT.validate_python(response)
            hidden = JSON_OBJECT.validate_python(envelope.get("_hidden_params", {}))
            headers = JSON_OBJECT.validate_python(hidden.get("additional_headers", {}))
            attempted = number_of(headers.get("x-litellm-attempted-fallbacks"))
            stored = headers.get("x-litellm-fallback-errors")
            entries: list[dict[str, JsonValue]] = []
            if isinstance(stored, str):
                entries = JSON_ITEMS.validate_json(stored)
            errors = [error_info(entry) for entry in entries]
        return Output(
            calls=self.calls,
            access=self.access,
            budget=self.budget,
            attempted=attempted,
            errors=errors,
            error=error,
        )
