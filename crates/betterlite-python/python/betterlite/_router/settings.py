import inspect
import json
import os
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from typing import Final, Literal, Protocol, TypeAlias

from pydantic import ConfigDict, InstanceOf, JsonValue, TypeAdapter, with_config
from typing_extensions import NotRequired, TypedDict

import betterlite
from betterlite import _router_types as models
from betterlite._completion.arguments import JSON, CallValue, response_format_value, timeout_value
from betterlite._completion.completion import MODEL
from betterlite._completion.errors import UnsupportedCallArgumentError
from betterlite._completion.stream import CompletionOutcome
from betterlite._native import NativeRouter, NativeToolCalls
from betterlite._router.calls import Messages, RouterCalls
from betterlite._router_types import (
    AlertingConfig,
    AllowedFailsPolicy,
    RetryPolicy,
    RouterGeneralSettings,
    RoutingStrategy,
)
from betterlite._settings.env import env_bool, env_str
from betterlite.types.utils import ModelResponse
from betterlite.types.utils.base import InitValue

__all__ = [
    "DEFAULT_GENERAL", "DEFAULT_TIMEOUT", "ArgumentNames", "RouterChat", "RouterOptions",
    "Strategies", "fallback_list", "native_router", "normalize_strategy",
    "settings_text", "timeouts",
]

DEFAULT_GENERAL: Final[RouterGeneralSettings] = RouterGeneralSettings()
DEFAULT_TIMEOUT: Final = 6000.0
Strategies: TypeAlias = dict[str, list[models.TaggedPreRoutingStrategy[models.PreRoutingStrategy]]]
native_router: Callable[[str, NativeToolCalls], NativeRouter] = NativeRouter
_DEFAULT_ALLOWED_FAILS: Final = 3
_CALLBACKS: Final = frozenset({
    "auto_router_capability_limit", "fallback_access_check", "fallback_budget_check", "plugins",
})


@with_config(ConfigDict(extra="allow", hide_input_in_errors=True))
class _InputRow(TypedDict):
    model_name: str
    litellm_params: dict[str, JsonValue | InstanceOf[ModelResponse] | InstanceOf[Exception]]
    model_info: NotRequired[dict[str, JsonValue] | None]


_ROWS: Final[TypeAdapter[list[_InputRow]]] = TypeAdapter(
    list[_InputRow], config=ConfigDict(hide_input_in_errors=True)
)
_Setting: TypeAlias = (
    InitValue | RoutingStrategy | models.AssistantsTypedDict | Sequence[_InputRow]
    | Sequence[models.GuardrailTypedDict] | Sequence[models.SearchToolTypedDict]
    | Sequence[models.RoutingPlugin] | dict[str, str | models.RouterModelGroupAliasItem]
    | models.FallbackAccessCheck | models.FallbackBudgetCheck | models.AutoRouterCapabilityLimit
)


class _Parameter(Protocol):
    @property
    def default(self) -> JsonValue | RouterGeneralSettings: ...


class RouterOptions(TypedDict):
    set_verbose: bool
    debug_level: Literal["DEBUG", "INFO"]
    ignore_invalid_deployments: bool
    auto_router_capability_limit: models.AutoRouterCapabilityLimit | None
    fallback_access_check: models.FallbackAccessCheck | None
    fallback_budget_check: models.FallbackBudgetCheck | None
    enable_pre_call_checks: bool
    enable_tag_filtering: bool
    tag_filtering_match_any: bool
    tag_routing_prefix: str
    assistants_config: models.AssistantsTypedDict | None
    search_tools: list[models.SearchToolTypedDict] | None
    guardrail_list: list[models.GuardrailTypedDict] | None
    default_max_parallel_requests: int | None
    plugins: list[models.RoutingPlugin] | None
    deployment_affinity_ttl_seconds: int  # ast-grep-ignore: no-long-names
    model_group_affinity_config: dict[str, list[str]] | None
    enable_health_check_routing: bool
    # ast-grep-ignore: no-long-names
    health_check_ignore_transient_errors: bool
    background_health_check_model_groups: Sequence[str] | None  # ast-grep-ignore: no-long-names
    provider_budget_config: dict[str, JsonValue] | None
    alerting_config: AlertingConfig | None


def fallback_list(
    parameter: _Parameter, supplied: list[JsonValue], configured: list[JsonValue] | None
) -> list[JsonValue]:
    # Only the omitted argument inherits the global list. A caller can explicitly pass [].
    if configured is not None and supplied is parameter.default:
        return deepcopy(configured)
    return deepcopy(supplied)


def timeouts(timeout: float | None) -> tuple[float | None, float | None]:
    configured: float | None = betterlite.request_timeout
    raw = env_str("REQUEST_TIMEOUT", "")
    if not betterlite.request_timeout_explicitly_set and configured == DEFAULT_TIMEOUT:
        configured = float(raw) if raw else None
    elif raw and float(raw) != configured:
        raise ValueError("betterlite.request_timeout conflicts with native REQUEST_TIMEOUT")
    if timeout is None:
        return configured, None
    return timeout, configured


def _deployments(
    model_list: Sequence[Mapping[str, CallValue]], latencies: dict[str, int] | None
) -> list[_InputRow]:
    rows = _ROWS.validate_python(model_list)
    for row in rows:
        params = row["litellm_params"]
        for key, value in params.items():
            match value:
                case str():
                    if key == "model" and latencies is not None:
                        latencies[value] = 0
                    if value.startswith("os.environ/"):
                        name = value.removeprefix("os.environ/")
                        raw = os.environ.get(name)
                        flag = raw is not None and raw.strip().lower() in ("true", "false")
                        params[key] = env_bool(name) if flag else raw
                case Exception():
                    raise ValueError(
                        f"model_list.litellm_params.{key} cannot store a Python exception"
                    ) from value
                case ModelResponse():
                    params[key] = value.model_dump(exclude_none=True)
                case object():
                    pass
    return rows


def _call_value(key: str, value: CallValue) -> JsonValue:
    try:
        if key == "response_format" and value is not None:
            return response_format_value(value)
        if key in ("timeout", "request_timeout") and value is not None:
            return timeout_value(value)
        match value:
            case ModelResponse() if key == "mock_response":
                return value.model_dump(exclude_none=True)
            case object():
                return JSON.validate_python(value)
    except (TypeError, ValueError, UnsupportedCallArgumentError) as error:
        raise ValueError(f"Unsupported default_litellm_params.{key}") from error


def normalize_strategy(strategy: RoutingStrategy | str | None) -> str | None:
    match strategy:
        case RoutingStrategy():
            return strategy.value
        case str() | None:
            return strategy


def _model_value(value: CallValue) -> JsonValue:
    match value:
        case RoutingStrategy():
            return normalize_strategy(value)
        case (
            RetryPolicy() | AllowedFailsPolicy() | AlertingConfig()
            | RouterGeneralSettings() | models.RoutingGroup() | ModelResponse()
        ):
            return value.model_dump(exclude_none=True)
        case object():
            raise TypeError("Unsupported router setting")


def settings_text(
    signature: inspect.Signature, *,
    model_list: Sequence[Mapping[str, CallValue]] | None = None,
    latencies: dict[str, int] | None = None,
    default_litellm_params: Mapping[str, CallValue] | None = None,
    **values: _Setting,
) -> str:
    fields: dict[str, _Setting] = {}
    if model_list is not None:
        fields["model_list"] = _deployments(model_list, latencies)
    if default_litellm_params is not None:
        fields["default_litellm_params"] = {
            key: _call_value(key, value) for key, value in default_litellm_params.items()
        }
    for name, value in values.items():
        parameter: _Parameter = signature.parameters[name]
        if value is None or value == parameter.default:
            continue
        if name in _CALLBACKS:
            # Rust rejects these keys by name. Python callbacks cannot cross the JSON boundary.
            fields[name] = True
        else:
            fields[name] = value
    if betterlite.allowed_fails != _DEFAULT_ALLOWED_FAILS:
        fields["litellm_allowed_fails"] = betterlite.allowed_fails
    return _encode(fields)


def _encode(fields: dict[str, _Setting]) -> str:
    try:
        return json.dumps(fields, default=_model_value)
    except TypeError as error:
        key = "settings"
        try:
            for name, item in fields.items():
                key = name
                json.dumps(item, default=_model_value)
        except TypeError as cause:
            raise ValueError(f"Unsupported router setting {key}") from cause
        raise ValueError("Invalid router settings") from error


class _ChatCalls:
    def __init__(self, router: RouterCalls, params: dict[str, CallValue]) -> None:
        self.router_obj = router
        self.params = params

    def _arguments(
        self, model: str | None, overrides: dict[str, CallValue],
    ) -> tuple[str, dict[str, CallValue]]:
        self.params.update(overrides)
        params = self.params.copy()
        configured = params.pop("model", None)
        selected = model or MODEL.validate_python(configured)
        if selected is None:
            raise ValueError("A model is required for router chat")
        request_timeout = params.get("request_timeout")
        if request_timeout is not None:
            params["request_timeout"] = timeout_value(request_timeout)
        return selected, params


class _Completions(_ChatCalls):
    def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> CompletionOutcome:
        selected, params = self._arguments(model, kwargs)
        return self.router_obj.completion(selected, messages, **params)


class _AsyncCompletions(_ChatCalls):
    async def create(
        self, messages: Messages, model: str | None = None, **kwargs: CallValue,
    ) -> CompletionOutcome:
        selected, params = self._arguments(model, kwargs)
        stream = params.pop("stream", False)
        if stream is not True and stream is not False:
            raise ValueError("stream must be a boolean")
        return await self.router_obj.acompletion(selected, messages, stream=stream, **params)


class RouterChat:
    def __init__(self, router: RouterCalls, params: dict[str, CallValue]) -> None:
        # Chat and completions share Python values. Only the native request needs JSON.
        self.params = params
        self.completions: _Completions | _AsyncCompletions
        if params.get("acompletion") is True:
            del params["acompletion"]
            self.completions = _AsyncCompletions(router, params)
        else:
            self.completions = _Completions(router, params)


class ArgumentNames(Protocol):
    @property
    def args(self) -> list[str]: ...

    @property
    def kwonlyargs(self) -> list[str]: ...
