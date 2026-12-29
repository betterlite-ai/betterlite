import hashlib
import inspect
import json
import os
from collections import Counter
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from typing import Annotated, Final, TypeAlias

import pydantic
from pydantic import BaseModel, ConfigDict, InstanceOf, JsonValue, TypeAdapter
from pydantic_core import to_json
from typing_extensions import NotRequired, TypedDict

import betterlite
from betterlite import _router_types as models
from betterlite._completion import arguments
from betterlite._completion.arguments import JSON, JSON_OBJECT, CallValue, response_format_value
from betterlite._completion.errors import UnsupportedCallArgumentError
from betterlite._native import NativeError, NativeRouter, NativeRouterCatalog, NativeToolCalls
from betterlite._router import endpoint_table as table
from betterlite._router_types import RouterGeneralSettings, RoutingStrategy
from betterlite._settings.callbacks import Callback
from betterlite._settings.env import env_bool, env_str
from betterlite.types.utils import ModelResponse, ModelResponseStream
from betterlite.types.utils.base import InitValue

STRATEGY: Final[TypeAdapter[str | None]] = TypeAdapter(str | None)
DEFAULT_GENERAL: Final[RouterGeneralSettings] = RouterGeneralSettings()
DEFAULT_TIMEOUT: Final = 6000.0
FALLBACKS: Final[list[JsonValue]] = []
CONTEXT_FALLBACKS: Final[list[JsonValue]] = []
CONTENT_FALLBACKS: Final[list[JsonValue]] = []
Strategies: TypeAlias = dict[str, list[models.TaggedPreRoutingStrategy[models.PreRoutingStrategy]]]
_Param: TypeAlias = JsonValue | InstanceOf[ModelResponse] | InstanceOf[table.Metadata]
native_router: Callable[[str, NativeToolCalls], NativeRouter] = NativeRouter
_DEFAULT_ALLOWED_FAILS: Final = 3
_CALLBACKS: Final = frozenset({
    "auto_router_capability_limit", "fallback_access_check", "fallback_budget_check", "plugins",
})

@pydantic.with_config(ConfigDict(extra="allow", hide_input_in_errors=True))
class _InputRow(TypedDict):
    model_name: str
    litellm_params: dict[str, _Param | type[BaseModel] | InstanceOf[Exception]]
    model_info: NotRequired[InstanceOf[Mapping[str, _Param]] | InstanceOf[models.ModelInfo] | None]

_ROWS: Final[TypeAdapter[list[_InputRow]]] = TypeAdapter(
    list[_InputRow], config=ConfigDict(hide_input_in_errors=True)
)
_Setting: TypeAlias = (
    InitValue | RoutingStrategy | models.AssistantsTypedDict | Sequence[_InputRow]
    | Sequence[models.GuardrailTypedDict] | Sequence[models.SearchToolTypedDict]
    | Sequence[models.RoutingPlugin] | dict[str, str | models.RouterModelGroupAliasItem]
    | models.FallbackAccessCheck | models.FallbackBudgetCheck | models.AutoRouterCapabilityLimit
)

class Omitted(list[JsonValue]):
    @staticmethod
    def resolve(value: list[JsonValue] | None) -> list[JsonValue] | None:
        return None if value.__class__ is Omitted and not value else value

Fallbacks: TypeAlias = Annotated[list[JsonValue] | None, pydantic.BeforeValidator(Omitted.resolve)]

class CallbackLists(BaseModel):
    success: InstanceOf[list[Callback]] = pydantic.Field(alias="_async_success_callback")
    failure: InstanceOf[list[Callback]] = pydantic.Field(alias="_async_failure_callback")

class LatencyArgs(BaseModel):
    ttl: float = 3600
    lowest_latency_buffer: float = 0
    max_latency_list_size: int = 10
    ttft_percentile: float | None = pydantic.Field(default=None, gt=0, le=1)

def selector(kind: RoutingStrategy | None, args: _Setting) -> RoutingStrategy | None:
    match kind:
        case None | RoutingStrategy.PROVIDER_BUDGET_LIMITING:
            return None
        case RoutingStrategy.LEAST_BUSY | RoutingStrategy.COST_BASED:
            return kind
        case (RoutingStrategy.LATENCY_BASED | RoutingStrategy.USAGE_BASED_ROUTING
              | RoutingStrategy.USAGE_BASED_ROUTING_V2):
            if args is None:
                raise TypeError("routing_strategy_args must be a mapping")
            return kind

class Attributes(BaseModel):
    num_retries: int | None = None
    max_retries: int | None = None
    timeout: int | float | None = None
    retry_policy: models.RetryPolicy | None = None
    fallbacks: Fallbacks = None
    context_window_fallbacks: Fallbacks = None
    routing_strategy: InstanceOf[RoutingStrategy] | str | None = None
    allowed_fails: int | None = None
    cooldown_time: int | float | None = None
    retry_after: int | None = None
    model_group_alias: dict[str, str | models.RouterModelGroupAliasItem] | None = None
    model_group_retry_policy: dict[str, models.RetryPolicy] | None = None
    routing_strategy_args: dict[str, JsonValue] | None = None
    enable_tag_filtering: bool | None = None
    enable_weighted_failover: bool = False
    tag_routing_prefix: str | None = None

    @classmethod
    def publish(cls, catalog: NativeRouterCatalog, send: Callable[[str], str],
                name: str, value: InitValue | RoutingStrategy) -> "Attributes":
        candidate: dict[str, InitValue | RoutingStrategy] = {name: value}
        timeout = cls.model_validate(candidate).timeout if name == "timeout" else None
        if timeout is not None and (seconds := int(timeout)) < 0:
            raise ValueError(f"timeout failed: timeout is a negative number of seconds: {seconds}")
        before = JSON_OBJECT.validate_json(catalog.get_settings())
        try:
            send(to_json(((name, value),)).decode())
            if name != "model_group_alias":
                candidate[name] = JSON_OBJECT.validate_json(catalog.get_settings()).get(name)
            return cls.model_validate(candidate)
        except (NativeError, ValueError):
            # Native validation can reject a setting after storing it in the shared map.
            if name in before and JSON_OBJECT.validate_json(catalog.get_settings()) != before:
                send(to_json(((name, before[name]),)).decode())
            raise

def fallback_list(
    default: list[JsonValue], supplied: list[JsonValue], configured: list[JsonValue] | None
) -> list[JsonValue]:
    # Only the omitted argument inherits the global list. A caller can explicitly pass [].
    rows = configured if supplied is default else supplied
    return Omitted() if rows is None else deepcopy(rows)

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

def ptu_pricing(info: dict[str, JsonValue], group: str | None = None) -> bool:
    enabled = env_str("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "").lower() == "true"
    terms = ("ptu_count", "cost_per_ptu_per_hour", "ptu_effective_from", "team_id")
    missing = next((key for key in terms if info.get(key) in (None, "")), None) if enabled else None
    if group is not None and missing and ("ptu_count" in info or "cost_per_ptu_per_hour" in info):
        raise ValueError(f"PTU model {group!r} requires {missing}")
    return enabled and missing is None

def _stable_name(value: CallValue) -> str:
    kind = type(value)
    return f"{kind.__module__}.{kind.__qualname__}"

def deployment_id(group: str, params: Mapping[str, CallValue]) -> str:
    digest = hashlib.sha256(group.encode())
    for key, value in params.items():
        digest.update(key.encode())
        match key, value:
            case str(), dict():
                digest.update(json.dumps(value, default=_stable_name).encode())
            case object():
                digest.update(str(value).encode())
    return digest.hexdigest()

def _deployment_param(key: str, value: CallValue) -> JsonValue:
    if key in ("metadata", "litellm_metadata") and value is not None:
        return table.metadata_value(value)
    if arguments.is_response_format_class(value):
        if key != "response_format":
            raise ValueError(f"Unsupported model_list.litellm_params.{key}")
        return response_format_value(value)
    match value:
        case Exception():
            message = f"model_list.litellm_params.{key} cannot store a Python exception"
            raise ValueError(message) from value
        case ModelResponse():
            return _model_value(value)
        case object():
            bias = key == "logit_bias" and value is not None
            return table.logit_bias_value(value) if bias else JSON.validate_python(value)

def _prepare_deployment(row: _InputRow, latencies: dict[str, int] | None) -> str | None:
    params = row["litellm_params"]
    for key, value in params.items():
        match key, value:
            case str(), str() as value:
                if key == "model" and latencies is not None:
                    latencies[value] = 0
                if value.startswith("os.environ/"):
                    name = value.removeprefix("os.environ/")
                    raw = os.environ.get(name)
                    flag = raw is not None and raw.strip().lower() in ("true", "false")
                    params[key] = env_bool(name) if flag else raw
            case object():
                pass
    info = row.get("model_info")
    # Classes and metadata can have distinct identities but identical JSON.
    hashed = deployment_id(row["model_name"], params) if info is None or "id" not in info else None
    for key, value in params.items():
        params[key] = _deployment_param(key, value)
    return hashed

def _row_ids(row: _InputRow, ids: Counter[str], times: dict[str, int] | None) -> list[str | None]:
    uid, source, group = _prepare_deployment(row, times), row.get("model_info"), row["model_name"]
    if source is None or row["litellm_params"].get("organization") == []:
        return [uid]
    model = models.ModelInfo.model_validate(source)
    info = row["model_info"] = model.model_dump(mode="json", exclude_none=True, exclude_unset=True)
    if not model.db_model and ptu_pricing(info, group):
        if source.get("id") in (None, ""):
            raise ValueError(f"{group}: model_info.id: {'GET /model/info' if uid is None else uid}")
        if ids[str(info["id"])] > 1:
            raise ValueError(f"PTU model {group!r} has a duplicate model_info.id {info['id']!r}")
    if uid is not None:
        del info["id"]
    elif source["id"] is None:
        info["id"], uid = None, model.id
    match source, row["litellm_params"].get("organization"):
        case {"id": None}, list() as names:
            return [models.ModelInfo().id for _name in names]
        case object():
            return [uid]

def call_values(params: Mapping[str, CallValue]) -> dict[str, JsonValue]:
    converters: dict[str, Callable[[CallValue], JsonValue]] = {
        "logit_bias": table.logit_bias_value, "response_format": response_format_value,
        "metadata": table.metadata_value, "litellm_metadata": table.metadata_value,
        "request_timeout": arguments.timeout_value, "timeout": arguments.timeout_value,
    }
    fields: dict[str, JsonValue] = {}
    key = "default_litellm_params"
    try:
        for key, value in params.items():
            match key, value:
                case "mock_response", ModelResponseStream() | Exception():
                    continue
                case "mock_response", ModelResponse() as mock:
                    fields[key] = _model_value(mock)
                case object():
                    convert = None if value is None else converters.get(key)
                    fields[key] = JSON.validate_python(value) if convert is None else convert(value)
    except (TypeError, ValueError, UnsupportedCallArgumentError) as error:
        raise ValueError(f"Unsupported default_litellm_params.{key}") from error
    return fields

def normalize_strategy(strategy: RoutingStrategy | str | None) -> str | None:
    match strategy:
        case RoutingStrategy():
            return strategy.value
        case str() | None:
            return strategy

def _model_value(value: _Setting | ModelResponse) -> JsonValue:
    match value:
        case RoutingStrategy():
            return normalize_strategy(value)
        case (models.RetryPolicy() | models.AllowedFailsPolicy() | models.AlertingConfig()
              | RouterGeneralSettings() | models.RoutingGroup() | ModelResponse()):
            return value.model_dump(exclude_none=True)
        case object():
            raise TypeError("Unsupported router setting")

def settings_text(
    signature: inspect.Signature, *, model_list: Sequence[Mapping[str, CallValue]] | None = None,
    latencies: dict[str, int] | None = None,
    default_litellm_params: Mapping[str, CallValue] | None = None,
    attempt_timeout: float | None = None,
    **values: _Setting,
) -> str:
    fields: dict[str, _Setting] = {}
    if model_list is not None:
        rows = _ROWS.validate_python(model_list)
        ids = Counter(str(uid) for row in rows if (info := row.get("model_info")) is not None
                      and (uid := info.get("id")) is not None)
        fields["generated_ids"] = [uid for row in rows for uid in _row_ids(row, ids, latencies)]
        fields["model_list"] = JSON.validate_json(_ROWS.dump_json(rows, serialize_as_any=True))
    defaults = call_values({} if default_litellm_params is None else default_litellm_params)
    if attempt_timeout is not None:
        defaults["stream_timeout"] = attempt_timeout
    if defaults or default_litellm_params is not None:
        fields["default_litellm_params"] = defaults
    for name, value in values.items():
        default: _Setting = signature.parameters[name].default
        if value is not None and value != default:
            fields[name] = True if name in _CALLBACKS else value
    if betterlite.allowed_fails != _DEFAULT_ALLOWED_FAILS:
        fields["litellm_allowed_fails"] = betterlite.allowed_fails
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
