import inspect
import json
from collections.abc import Sequence
from copy import deepcopy
from typing import Final, Protocol, TypeAlias

from pydantic import JsonValue

import betterlite
from betterlite._router_types import (
    AlertingConfig,
    AllowedFailsPolicy,
    AssistantsTypedDict,
    AutoRouterCapabilityLimit,
    DeploymentTypedDict,
    FallbackAccessCheck,
    FallbackBudgetCheck,
    GuardrailTypedDict,
    RetryPolicy,
    RouterGeneralSettings,
    RouterModelGroupAliasItem,
    RoutingGroup,
    RoutingPlugin,
    RoutingStrategy,
    SearchToolTypedDict,
)
from betterlite._settings.env import env_number, env_str
from betterlite.types.utils import ModelResponse
from betterlite.types.utils.base import InitValue

__all__ = ["DEFAULT_GENERAL", "fallback_list", "normalize_strategy", "settings_text", "timeouts"]

DEFAULT_GENERAL: Final = RouterGeneralSettings()
_DEFAULT_ALLOWED_FAILS: Final = 3
_CALLBACKS: Final = frozenset({
    "auto_router_capability_limit", "fallback_access_check", "fallback_budget_check", "plugins",
})
_Setting: TypeAlias = (
    InitValue
    | RoutingStrategy
    | AssistantsTypedDict
    | Sequence[DeploymentTypedDict]
    | Sequence[GuardrailTypedDict]
    | Sequence[SearchToolTypedDict]
    | Sequence[RoutingPlugin]
    | dict[str, str | RouterModelGroupAliasItem]
    | FallbackAccessCheck
    | FallbackBudgetCheck
    | AutoRouterCapabilityLimit
)


class _Parameter(Protocol):
    @property
    def default(self) -> JsonValue | RouterGeneralSettings: ...


def fallback_list(
    parameter: _Parameter, supplied: list[JsonValue], configured: list[JsonValue] | None
) -> list[JsonValue]:
    # Only the omitted argument inherits the global list. A caller can explicitly pass [].
    if configured is not None and supplied is parameter.default:
        return deepcopy(configured)
    return deepcopy(supplied)


def timeouts(timeout: float | None) -> tuple[float, float | None]:
    if timeout is None:
        return env_number("REQUEST_TIMEOUT", 6000.0, float), None
    configured = env_str("REQUEST_TIMEOUT", "")
    return timeout, None if configured == "" else float(configured)


def normalize_strategy(strategy: RoutingStrategy | str | None) -> str | None:
    match strategy:
        case RoutingStrategy():
            return strategy.value
        case str() | None:
            return strategy


def _model_value(
    value: RetryPolicy | AllowedFailsPolicy | AlertingConfig | RouterGeneralSettings
    | RoutingGroup | RoutingStrategy | ModelResponse | Exception,
) -> JsonValue:
    match value:
        case RoutingStrategy():
            return normalize_strategy(value)
        case Exception():
            raise ValueError(
                "model_list.litellm_params.mock_response cannot store a Python exception"
            ) from value
        case (
            RetryPolicy() | AllowedFailsPolicy() | AlertingConfig()
            | RouterGeneralSettings() | RoutingGroup() | ModelResponse()
        ):
            return value.model_dump(exclude_none=True)


def settings_text(signature: inspect.Signature, **values: _Setting) -> str:
    fields: dict[str, _Setting] = {}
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
    return json.dumps(fields, default=_model_value)
