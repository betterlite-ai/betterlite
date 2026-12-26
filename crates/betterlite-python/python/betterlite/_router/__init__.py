import inspect
from collections.abc import Sequence
from copy import deepcopy
from typing import Final, Literal

from pydantic import JsonValue, TypeAdapter

import betterlite
from betterlite._completion.classes import Chat
from betterlite._completion.stream import CompletionOutcome
from betterlite._native import NativeRouter, NativeRouterEndpoints
from betterlite._router.calls import RouterCalls, native_errors
from betterlite._router.endpoints import RouterEndpoints
from betterlite._router.settings import DEFAULT_GENERAL, normalize_strategy, settings_text, timeouts
from betterlite._router_types import (
    AlertingConfig,
    AllowedFailsPolicy,
    AssistantsTypedDict,
    AutoRouterCapabilityLimit,
    DeploymentTypedDict,
    FallbackAccessCheck,
    FallbackBudgetCheck,
    GuardrailTypedDict,
    OptionalPreCallChecks,
    RetryPolicy,
    RouterGeneralSettings,
    RouterModelGroupAliasItem,
    RoutingGroup,
    RoutingPlugin,
    RoutingStrategy,
    SearchToolTypedDict,
)
from betterlite._settings.env import env_number
from betterlite._tool_calls import TOOL_CALLS
from betterlite.types.utils import Message

__all__ = ["Router"]

_DEFAULT_RETRIES: Final = 2
_MODEL_NAME: Final[TypeAdapter[str]] = TypeAdapter(str)


class _ChatCalls:
    def __init__(self, router: RouterCalls) -> None:
        self.router = router

    def completion(
        self, model: str | None, messages: list[dict[str, JsonValue] | Message], **params: JsonValue
    ) -> CompletionOutcome:
        if model is None:
            raise ValueError("A model is required for router chat")
        return self.router.completion(model, messages, **params)

    async def acompletion(
        self, model: str | None, messages: list[dict[str, JsonValue] | Message], **params: JsonValue
    ) -> CompletionOutcome:
        if model is None:
            raise ValueError("A model is required for router chat")
        stream = params.pop("stream", False)
        if stream is not True and stream is not False:
            raise ValueError("stream must be a boolean")
        return await self.router.acompletion(model, messages, stream=stream, **params)


def _fallbacks(
    name: str, supplied: list[JsonValue], configured: list[JsonValue] | None
) -> list[JsonValue]:
    # Only the omitted argument inherits the global list. A caller can explicitly pass [].
    if configured is not None and supplied is _SIGNATURE.parameters[name].default:
        return deepcopy(configured)
    return deepcopy(supplied)


class Router(RouterCalls, RouterEndpoints):
    _normalize_strategy = staticmethod(normalize_strategy)

    def __init__(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L772
        self,
        model_list: list[DeploymentTypedDict] | list[dict[str, JsonValue]] | None = None,
        assistants_config: AssistantsTypedDict | None = None,
        search_tools: list[SearchToolTypedDict] | None = None,
        guardrail_list: list[GuardrailTypedDict] | None = None,
        redis_url: str | None = None,
        redis_host: str | None = None,
        redis_port: int | None = None,
        redis_password: str | None = None,
        redis_db: int | None = None,
        cache_responses: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L787
        cache_kwargs: dict[str, JsonValue] = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L788
        caching_groups: list[tuple[str, ...]] | None = None,
        client_ttl: int = 3600,
        polling_interval: float | None = None,
        default_priority: int | None = None,
        num_retries: int | None = None,
        max_fallbacks: int | None = None,
        timeout: float | None = None,
        stream_timeout: float | None = None,
        default_litellm_params: dict[str, JsonValue] | None = None,
        default_max_parallel_requests: int | None = None,
        set_verbose: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L801
        debug_level: Literal["DEBUG", "INFO"] = "INFO",
        default_fallbacks: list[str] | None = None,
        fallbacks: list[JsonValue] = [],  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L804
        context_window_fallbacks: list[JsonValue] = [],  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L805
        content_policy_fallbacks: list[JsonValue] = [],  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L806
        model_group_alias: dict[str, str | RouterModelGroupAliasItem] | None = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L807
        enable_pre_call_checks: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L808
        enable_tag_filtering: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L809
        tag_filtering_match_any: bool = True,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L810
        tag_routing_prefix: str = "",
        plugins: list[RoutingPlugin] | None = None,
        retry_after: int = 0,
        retry_policy: RetryPolicy | dict[str, JsonValue] | None = None,
        model_group_retry_policy: dict[str, RetryPolicy] = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L815
        allowed_fails: int | None = None,
        allowed_fails_policy: AllowedFailsPolicy | None = None,
        cooldown_time: float | None = None,
        disable_cooldowns: bool | None = None,  # noqa: FBT001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L819
        routing_strategy: RoutingStrategy | str = "simple-shuffle",
        optional_pre_call_checks: OptionalPreCallChecks | None = None,
        routing_strategy_args: dict[str, JsonValue] = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L822
        routing_groups: list[RoutingGroup | dict[str, JsonValue]] | None = None,
        provider_budget_config: dict[str, JsonValue] | None = None,
        alerting_config: AlertingConfig | None = None,
        router_general_settings: RouterGeneralSettings | None = DEFAULT_GENERAL,
        deployment_affinity_ttl_seconds: int = 3600,  # ast-grep-ignore: no-long-names
        model_group_affinity_config: dict[str, list[str]] | None = None,
        ignore_invalid_deployments: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L829
        enable_health_check_routing: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L830
        health_check_staleness_threshold: int | None = None,  # ast-grep-ignore: no-long-names
        health_check_ignore_transient_errors: bool = False,  # ast-grep-ignore: no-long-names  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L832
        background_health_check_model_groups: (  # ast-grep-ignore: no-long-names
            Sequence[str] | None
        ) = None,
        enable_weighted_failover: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L834
        fallback_access_check: FallbackAccessCheck | None = None,
        fallback_budget_check: FallbackBudgetCheck | None = None,
        auto_router_capability_limit: AutoRouterCapabilityLimit | None = None,
    ) -> None:
        betterlite.suppress_debug_info = True
        retries = betterlite.num_retries if num_retries is None else num_retries
        self.routing_strategy = self._normalize_strategy(routing_strategy)
        self.fallbacks = _fallbacks("fallbacks", fallbacks, betterlite.fallbacks)
        if betterlite.default_fallbacks is not None and default_fallbacks is None:
            self.fallbacks.append({"*": deepcopy(betterlite.default_fallbacks)})
        self.context_window_fallbacks = _fallbacks(
            "context_window_fallbacks",
            context_window_fallbacks,
            betterlite.context_window_fallbacks,
        )
        self.content_policy_fallbacks = _fallbacks(
            "content_policy_fallbacks",
            content_policy_fallbacks,
            betterlite.content_policy_fallbacks,
        )
        text = settings_text(
            _SIGNATURE,
            model_list=model_list,
            assistants_config=assistants_config,
            search_tools=search_tools,
            guardrail_list=guardrail_list,
            redis_url=redis_url,
            redis_host=redis_host,
            redis_port=redis_port,
            redis_password=redis_password,
            redis_db=redis_db,
            cache_responses=cache_responses,
            cache_kwargs=cache_kwargs,
            caching_groups=caching_groups,
            client_ttl=client_ttl,
            polling_interval=polling_interval,
            default_priority=default_priority,
            num_retries=retries,
            max_fallbacks=betterlite.max_fallbacks if max_fallbacks is None else max_fallbacks,
            timeout=timeout,
            stream_timeout=stream_timeout,
            default_litellm_params=default_litellm_params,
            default_max_parallel_requests=default_max_parallel_requests,
            set_verbose=set_verbose,
            debug_level=debug_level,
            default_fallbacks=default_fallbacks,
            fallbacks=self.fallbacks,
            context_window_fallbacks=self.context_window_fallbacks,
            content_policy_fallbacks=self.content_policy_fallbacks,
            model_group_alias=model_group_alias,
            enable_pre_call_checks=enable_pre_call_checks,
            enable_tag_filtering=enable_tag_filtering,
            tag_filtering_match_any=tag_filtering_match_any,
            tag_routing_prefix=tag_routing_prefix,
            plugins=plugins,
            retry_after=retry_after,
            retry_policy=retry_policy,
            model_group_retry_policy=model_group_retry_policy,
            allowed_fails=allowed_fails,
            allowed_fails_policy=allowed_fails_policy,
            cooldown_time=cooldown_time,
            disable_cooldowns=disable_cooldowns,
            routing_strategy=self.routing_strategy,
            optional_pre_call_checks=optional_pre_call_checks,
            routing_strategy_args=routing_strategy_args,
            routing_groups=routing_groups,
            provider_budget_config=provider_budget_config,
            alerting_config=alerting_config,
            router_general_settings=router_general_settings,
            # ast-grep-ignore: no-long-names
            deployment_affinity_ttl_seconds=deployment_affinity_ttl_seconds,
            model_group_affinity_config=model_group_affinity_config,
            ignore_invalid_deployments=ignore_invalid_deployments,
            enable_health_check_routing=enable_health_check_routing,
            # ast-grep-ignore: no-long-names
            health_check_staleness_threshold=health_check_staleness_threshold,
            # ast-grep-ignore: no-long-names
            health_check_ignore_transient_errors=health_check_ignore_transient_errors,
            # ast-grep-ignore: no-long-names
            background_health_check_model_groups=background_health_check_model_groups,
            enable_weighted_failover=enable_weighted_failover,
            fallback_access_check=fallback_access_check,
            fallback_budget_check=fallback_budget_check,
            auto_router_capability_limit=auto_router_capability_limit,
        )
        with native_errors():
            native = NativeRouter(text, TOOL_CALLS)
            RouterCalls.__init__(self, native)
            RouterEndpoints.__init__(self, NativeRouterEndpoints(native))

        self.model_list: list[DeploymentTypedDict] | list[dict[str, JsonValue]] = (
            [] if model_list is None else deepcopy(model_list)
        )
        self.model_names = {
            _MODEL_NAME.validate_python(row["model_name"]) for row in self.model_list
        }
        self.num_retries = _DEFAULT_RETRIES if retries is None else retries
        self.retry_policy = (
            None if retry_policy is None else RetryPolicy.model_validate(retry_policy)
        )
        self.allowed_fails = betterlite.allowed_fails if allowed_fails is None else allowed_fails
        self.allowed_fails_policy = allowed_fails_policy
        self.default_priority = default_priority
        self.client_ttl = client_ttl
        self.retry_after = retry_after
        self.enable_weighted_failover = enable_weighted_failover
        self.max_fallbacks = env_number("ROUTER_MAX_FALLBACKS", 5, int)
        self.timeout, self.request_timeout = timeouts(timeout)
        self.stream_timeout = stream_timeout
        self.cooldown_time = (
            env_number("DEFAULT_COOLDOWN_TIME_SECONDS", 5.0, float)
            if cooldown_time is None else cooldown_time
        )
        self.disable_cooldowns = disable_cooldowns
        self.cache_responses = False if cache_responses is None else cache_responses
        self.cache_kwargs = deepcopy(cache_kwargs)
        self.model_group_alias: dict[str, str | RouterModelGroupAliasItem] = (
            {} if model_group_alias is None else deepcopy(model_group_alias)
        )
        self.model_group_retry_policy = deepcopy(model_group_retry_policy)
        self.routing_strategy_args = deepcopy(routing_strategy_args)
        self.router_general_settings = (
            RouterGeneralSettings() if router_general_settings is None
            else router_general_settings.model_copy(deep=True)
        )
        self.default_litellm_params: dict[str, JsonValue] = (
            {} if default_litellm_params is None else deepcopy(default_litellm_params)
        )
        self.chat = Chat(deepcopy(self.default_litellm_params), _ChatCalls(self))
        self.apply_default_settings()

    @staticmethod
    def get_valid_args() -> list[str]:
        spec = inspect.getfullargspec(Router.__init__)
        return [name for name in spec.args + spec.kwonlyargs if name != "self"]

    def apply_default_settings(self) -> None:
        return None

    def discard(self) -> None:
        return None

    def flush_cache(self) -> None:
        return None

    def reset(self) -> None:
        self.retry_policy = None
        self.flush_cache()

    def print_deployment(self, deployment: DeploymentTypedDict) -> DeploymentTypedDict:
        result = deepcopy(deployment)
        params = result["litellm_params"]
        key = params.get("api_key")
        if key is not None:
            params["api_key"] = f"{key[:2]}**********"
        return result


_SIGNATURE: Final = inspect.signature(Router.__init__)
