import inspect
import json
import os
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from typing import Annotated, Final, Literal, Protocol, TypeAlias

import pydantic
from pydantic import BaseModel, BeforeValidator, ConfigDict, InstanceOf, JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict

import betterlite
from betterlite import _router_types as models
from betterlite._completion import arguments
from betterlite._completion.arguments import JSON, CallValue, response_format_value
from betterlite._completion.errors import UnsupportedCallArgumentError
from betterlite._native import NativeRouter, NativeToolCalls
from betterlite._router.endpoint_table import logit_bias_value
from betterlite._router_types import RouterGeneralSettings, RoutingStrategy
from betterlite._settings.env import env_bool, env_str
from betterlite.types.utils import ModelResponse, ModelResponseStream
from betterlite.types.utils.base import InitValue
from betterlite.types.utils.pricing import CustomPricingLiteLLMParams

__all__ = [
    "CONTENT_FALLBACKS", "CONTEXT_FALLBACKS", "DEFAULT_GENERAL", "DEFAULT_TIMEOUT", "FALLBACKS",
    "RouterOptions", "Strategies", "call_defaults", "call_values", "fallback_list", "native_router",
    "normalize_strategy", "ptu_pricing", "settings_text", "timeouts", "zero_pricing",
]

DEFAULT_GENERAL: Final[RouterGeneralSettings] = RouterGeneralSettings()
DEFAULT_TIMEOUT: Final = 6000.0
FALLBACKS: Final[list[JsonValue]] = []
CONTEXT_FALLBACKS: Final[list[JsonValue]] = []
CONTENT_FALLBACKS: Final[list[JsonValue]] = []
Strategies: TypeAlias = dict[str, list[models.TaggedPreRoutingStrategy[models.PreRoutingStrategy]]]
native_router: Callable[[str, NativeToolCalls], NativeRouter] = NativeRouter
_DEFAULT_ALLOWED_FAILS: Final = 3
_CALLBACKS: Final = frozenset({
    "auto_router_capability_limit", "fallback_access_check", "fallback_budget_check", "plugins",
})


def _metadata(value: Mapping[str, CallValue] | models.ModelInfo) -> dict[str, JsonValue]:
    info = models.ModelInfo.model_validate(value)
    return info.model_dump(
        mode="json", exclude_none=True, exclude_unset=True,
        exclude={"id"} if value.get("id") is None else None,  # The router generates stable IDs.
    )


_ResponseValue: TypeAlias = JsonValue | InstanceOf[ModelResponse]
_Params: TypeAlias = dict[str, _ResponseValue | type[BaseModel] | InstanceOf[Exception]]


def _normalize_bias(params: Mapping[str, CallValue]) -> Mapping[str, CallValue]:
    bias = params.get("logit_bias")
    return params if bias is None else {**params, "logit_bias": logit_bias_value(bias)}


@pydantic.with_config(ConfigDict(extra="allow", hide_input_in_errors=True))
class _InputRow(TypedDict):
    model_name: str
    litellm_params: Annotated[_Params, BeforeValidator(_normalize_bias)]
    model_info: NotRequired[Annotated[dict[str, JsonValue], BeforeValidator(_metadata)] | None]


_ROWS: Final[TypeAdapter[list[_InputRow]]] = TypeAdapter(
    list[_InputRow], config=ConfigDict(hide_input_in_errors=True)
)
_METADATA: Final[TypeAdapter[dict[int | str, JsonValue]]] = TypeAdapter(
    InstanceOf[dict[int | str, JsonValue]]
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
    alerting_config: models.AlertingConfig | None


def fallback_list(
    default: list[JsonValue], supplied: list[JsonValue], configured: list[JsonValue] | None
) -> list[JsonValue]:
    # Only the omitted argument inherits the global list. A caller can explicitly pass [].
    if configured is not None and supplied is default:
        return deepcopy(configured)
    return deepcopy(supplied)


def call_defaults(
    supplied: Mapping[str, CallValue] | None, timeout: float | None,
    caching_groups: list[tuple[str, ...]] | None,
) -> dict[str, CallValue]:
    memo: dict[int, CallValue] = {}  # SDK exceptions cannot be reconstructed by deepcopy.
    match supplied:
        case {"mock_response": ModelResponseStream() | Exception() as mock}:
            memo[id(mock)] = mock
        case object():
            pass
    copied: dict[str, CallValue] = {} if supplied is None else deepcopy(dict(supplied), memo)
    copied.setdefault("timeout", timeout)
    copied.setdefault("max_retries", 0)
    fields = {} if copied.get("metadata") is None else _METADATA.validate_python(copied["metadata"])
    copied["metadata"] = {**fields, "caching_groups": deepcopy(caching_groups)}
    return copied


def timeouts(timeout: float | None) -> tuple[float, float | None, float | None, float | None]:
    configured: float | None = betterlite.request_timeout
    raw = env_str("REQUEST_TIMEOUT", "")
    if not betterlite.request_timeout_explicitly_set and configured == DEFAULT_TIMEOUT:
        configured = float(raw) if raw else None
    elif raw and float(raw) != configured:
        raise ValueError("betterlite.request_timeout conflicts with native REQUEST_TIMEOUT")
    # Native routing treats the environment as a stream deadline only with a constructor timeout.
    native = timeout if raw or configured is None else configured
    if timeout is None:
        return DEFAULT_TIMEOUT if configured is None else configured, None, native, None
    return timeout, configured, native, configured


def ptu_pricing(info: dict[str, JsonValue]) -> bool:
    # ModelInfo validated the bounds and the native catalog checked config identities.
    terms = ("team_id", "ptu_count", "cost_per_ptu_per_hour", "ptu_effective_from")
    return all(info.get(key) is not None for key in terms) and env_bool(
        "LITELLM_ENABLE_PTU_COST_ATTRIBUTION"
    )


def zero_pricing(params: dict[str, JsonValue]) -> None:
    rates = set(models.SPECIAL_MODEL_INFO_PARAMS)
    rates.update({
        "cache_creation_input_token_cost_above_1hr",
        "cache_creation_input_token_cost_above_200k_tokens",
        "cache_read_input_token_cost_above_200k_tokens", "google_maps_grounding_cost_per_query",
    })
    declared = params.keys() & CustomPricingLiteLLMParams.model_fields.keys()
    rates.update(key for key in declared if "cost" in key)
    params.update(dict.fromkeys(rates, 0.0))
    params["tiered_pricing"] = []
    params["search_context_cost_per_query"] = {
        f"search_context_size_{size}": 0.0 for size in ("low", "medium", "high")
    }


def _deployment_param(
    key: str, value: CallValue, latencies: dict[str, int] | None,
) -> JsonValue:
    if arguments.is_response_format_class(value):
        if key != "response_format":
            raise ValueError(f"Unsupported model_list.litellm_params.{key}")
        return response_format_value(value)
    match value:
        case str():
            if key == "model" and latencies is not None:
                latencies[value] = 0
            if not value.startswith("os.environ/"):
                return value
            name = value.removeprefix("os.environ/")
            raw = os.environ.get(name)
            flag = raw is not None and raw.strip().lower() in ("true", "false")
            return env_bool(name) if flag else raw
        case Exception():
            raise ValueError(
                f"model_list.litellm_params.{key} cannot store a Python exception"
            ) from value
        case ModelResponse():
            return _model_value(value)
        case object():
            return JSON.validate_python(value)


def _deployments(
    model_list: Sequence[Mapping[str, CallValue]], latencies: dict[str, int] | None
) -> list[_InputRow]:
    rows = _ROWS.validate_python(model_list)
    for row in rows:
        params = row["litellm_params"]
        for key, value in params.items():
            params[key] = _deployment_param(key, value, latencies)
    return rows


def call_values(params: Mapping[str, CallValue]) -> dict[str, JsonValue]:
    fields: dict[str, JsonValue] = {}
    key = "default_litellm_params"
    try:
        for key, value in params.items():
            match value:
                case ModelResponseStream() | Exception() if key == "mock_response":
                    continue
                case ModelResponse() if key == "mock_response":
                    fields[key] = value.model_dump(exclude_none=True)
                case object() if value is not None and key in {"request_timeout", "timeout"}:
                    fields[key] = arguments.timeout_value(value)
                case object() if value is not None and key == "response_format":
                    fields[key] = response_format_value(value)
                case object() if value is not None and key == "logit_bias":
                    fields[key] = logit_bias_value(value)
                case object() if key in {"metadata", "litellm_metadata"}:
                    fields[key] = JSON.validate_json(json.dumps(value))
                case object():
                    fields[key] = JSON.validate_python(value)
    except (TypeError, ValueError, UnsupportedCallArgumentError) as error:
        raise ValueError(f"Unsupported default_litellm_params.{key}") from error
    return fields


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
            models.RetryPolicy() | models.AllowedFailsPolicy() | models.AlertingConfig()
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
    attempt_timeout: float | None = None,
    **values: _Setting,
) -> str:
    fields: dict[str, _Setting] = {}
    if model_list is not None:
        fields["model_list"] = _deployments(model_list, latencies)
    defaults = call_values({} if default_litellm_params is None else default_litellm_params)
    if attempt_timeout is not None:
        defaults["stream_timeout"] = attempt_timeout
    if defaults or default_litellm_params is not None:
        fields["default_litellm_params"] = defaults
    for name, value in values.items():
        parameter: _Parameter = signature.parameters[name]
        if value is None or value == parameter.default:
            continue
        # Rust rejects callbacks by name. Python callbacks cannot cross the JSON boundary.
        fields[name] = True if name in _CALLBACKS else value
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
