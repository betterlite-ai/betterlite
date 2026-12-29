import inspect
from collections import defaultdict
from collections.abc import Mapping, Sequence
from copy import deepcopy
from typing import Final, Literal, TypeVar

from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

import betterlite
from betterlite import _router_types as models
from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._native import NativeRouterEndpoints
from betterlite._router import settings
from betterlite._router.calls import Messages, RouterCalls, RouterStream, native_errors
from betterlite._router.catalog import RouterCatalog
from betterlite._router.chat import router_chat
from betterlite._router.endpoint_table import call_defaults, chat_arguments
from betterlite._router.endpoints import RouterEndpoints
from betterlite._router_types import RetryPolicy, RouterGeneralSettings, RouterModelGroupAliasItem
from betterlite._settings.env import env_number
from betterlite._tool_calls import TOOL_CALLS
from betterlite.types.router import CatalogRow, DeploymentCatalog
from betterlite.types.utils import ModelResponse

__all__ = ["Router"]

_DEFAULT_RETRIES: Final = 2
_Deployment = TypeVar("_Deployment", models.DeploymentTypedDict, CatalogRow)
_KEY: Final[TypeAdapter[str]] = TypeAdapter(str)

class Router(RouterCalls, RouterEndpoints, RouterCatalog):
    _normalize_strategy = staticmethod(settings.normalize_strategy)
    timeout: float | None

    def __init__(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L772
        self,
        model_list: Sequence[Mapping[str, CallValue]] | None = None,
        assistants_config: models.AssistantsTypedDict | None = None,
        search_tools: list[models.SearchToolTypedDict] | None = None,
        guardrail_list: list[models.GuardrailTypedDict] | None = None,
        redis_url: str | None = None, redis_host: str | None = None,
        redis_port: int | None = None,
        redis_password: str | None = None, redis_db: int | None = None,
        cache_responses: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L787
        cache_kwargs: dict[str, JsonValue] = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L788
        caching_groups: list[tuple[str, ...]] | None = None,
        client_ttl: int = 3600, polling_interval: float | None = None,
        default_priority: int | None = None,
        num_retries: int | None = None, max_fallbacks: int | None = None,
        timeout: float | None = None, stream_timeout: float | None = None,
        default_litellm_params: Mapping[str, CallValue] | None = None,
        default_max_parallel_requests: int | None = None,
        set_verbose: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L801
        debug_level: Literal["DEBUG", "INFO"] = "INFO",
        default_fallbacks: list[str] | None = None,
        fallbacks: list[JsonValue] = settings.FALLBACKS,
        context_window_fallbacks: list[JsonValue] = settings.CONTEXT_FALLBACKS,
        content_policy_fallbacks: list[JsonValue] = settings.CONTENT_FALLBACKS,
        model_group_alias: dict[str, str | RouterModelGroupAliasItem] | None = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L807
        enable_pre_call_checks: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L808
        enable_tag_filtering: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L809
        tag_filtering_match_any: bool = True,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L810
        tag_routing_prefix: str = "",
        plugins: list[models.RoutingPlugin] | None = None,
        retry_after: int = 0,
        retry_policy: RetryPolicy | dict[str, JsonValue] | None = None,
        model_group_retry_policy: dict[str, RetryPolicy] = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L815
        allowed_fails: int | None = None,
        allowed_fails_policy: models.AllowedFailsPolicy | None = None,
        cooldown_time: float | None = None,
        disable_cooldowns: bool | None = None,  # noqa: FBT001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L819
        routing_strategy: models.RoutingStrategy | str = "simple-shuffle",
        optional_pre_call_checks: models.OptionalPreCallChecks | None = None,
        routing_strategy_args: dict[str, JsonValue] = {},  # noqa: B006  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L822
        routing_groups: list[models.RoutingGroup | dict[str, JsonValue]] | None = None,
        provider_budget_config: dict[str, JsonValue] | None = None,
        alerting_config: models.AlertingConfig | None = None,
        router_general_settings: RouterGeneralSettings | None = settings.DEFAULT_GENERAL,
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
        fallback_access_check: models.FallbackAccessCheck | None = None,
        fallback_budget_check: models.FallbackBudgetCheck | None = None,
        auto_router_capability_limit: models.AutoRouterCapabilityLimit | None = None,
    ) -> None:
        betterlite.suppress_debug_info = True
        retries = betterlite.num_retries if num_retries is None else num_retries
        self.routing_strategy = self._normalize_strategy(routing_strategy)
        self.fallbacks = settings.fallback_list(settings.FALLBACKS, fallbacks, betterlite.fallbacks)
        if betterlite.default_fallbacks is not None and default_fallbacks is None:
            self.fallbacks.append({"*": deepcopy(betterlite.default_fallbacks)})
        self.context_window_fallbacks = settings.fallback_list(
            settings.CONTEXT_FALLBACKS, context_window_fallbacks,
            betterlite.context_window_fallbacks,
        )
        self.content_policy_fallbacks = settings.fallback_list(
            settings.CONTENT_FALLBACKS, content_policy_fallbacks,
            betterlite.content_policy_fallbacks,
        )
        self.timeout, self.request_timeout, native_timeout, attempt = settings.timeouts(timeout)
        self.deployment_latency_map: dict[str, int] = {}
        text = settings.settings_text(
            _SIGNATURE, model_list=model_list, latencies=self.deployment_latency_map,
            set_verbose=set_verbose, debug_level=debug_level,
            ignore_invalid_deployments=ignore_invalid_deployments,
            auto_router_capability_limit=auto_router_capability_limit,
            fallback_access_check=fallback_access_check,
            fallback_budget_check=fallback_budget_check,
            enable_pre_call_checks=enable_pre_call_checks,
            enable_tag_filtering=enable_tag_filtering,
            tag_filtering_match_any=tag_filtering_match_any, tag_routing_prefix=tag_routing_prefix,
            assistants_config=assistants_config, search_tools=search_tools,
            guardrail_list=guardrail_list, plugins=plugins,
            default_max_parallel_requests=default_max_parallel_requests,
            # ast-grep-ignore: no-long-names
            deployment_affinity_ttl_seconds=deployment_affinity_ttl_seconds,
            model_group_affinity_config=model_group_affinity_config,
            enable_health_check_routing=enable_health_check_routing,
            # ast-grep-ignore: no-long-names
            health_check_ignore_transient_errors=health_check_ignore_transient_errors,
            # ast-grep-ignore: no-long-names
            background_health_check_model_groups=background_health_check_model_groups,
            provider_budget_config=provider_budget_config, alerting_config=alerting_config,
            redis_url=redis_url, redis_host=redis_host, redis_port=redis_port,
            redis_password=redis_password, redis_db=redis_db,
            cache_responses=cache_responses, cache_kwargs=cache_kwargs,
            caching_groups=caching_groups, client_ttl=client_ttl, polling_interval=polling_interval,
            default_priority=default_priority, num_retries=retries,
            max_fallbacks=betterlite.max_fallbacks if max_fallbacks is None else max_fallbacks,
            timeout=native_timeout, stream_timeout=stream_timeout, attempt_timeout=attempt,
            default_litellm_params=default_litellm_params,
            default_fallbacks=default_fallbacks, fallbacks=self.fallbacks,
            context_window_fallbacks=self.context_window_fallbacks,
            content_policy_fallbacks=self.content_policy_fallbacks,
            model_group_alias=model_group_alias, retry_after=retry_after, retry_policy=retry_policy,
            model_group_retry_policy=model_group_retry_policy, allowed_fails=allowed_fails,
            allowed_fails_policy=allowed_fails_policy, cooldown_time=cooldown_time,
            disable_cooldowns=disable_cooldowns, routing_strategy=self.routing_strategy,
            optional_pre_call_checks=optional_pre_call_checks,
            routing_strategy_args=routing_strategy_args, routing_groups=routing_groups,
            router_general_settings=router_general_settings,
            # ast-grep-ignore: no-long-names
            health_check_staleness_threshold=health_check_staleness_threshold,
            enable_weighted_failover=enable_weighted_failover,
        )
        with native_errors():
            native = settings.native_router(text, TOOL_CALLS)
            RouterCalls.__init__(self, native)
            RouterEndpoints.__init__(self, NativeRouterEndpoints(native))

        self.default_litellm_params = call_defaults(default_litellm_params, timeout, caching_groups)
        self.num_retries = _DEFAULT_RETRIES if retries is None else retries
        self._retry_policy = (
            None if retry_policy is None else RetryPolicy.model_validate(retry_policy)
        )
        self.allowed_fails = betterlite.allowed_fails if allowed_fails is None else allowed_fails
        self.allowed_fails_policy = allowed_fails_policy
        self.default_priority, self.client_ttl = default_priority, client_ttl
        self.retry_after, self.stream_timeout = retry_after, stream_timeout
        self.enable_weighted_failover = enable_weighted_failover
        self.max_fallbacks = env_number("ROUTER_MAX_FALLBACKS", 5, int)
        self.cooldown_time = (
            env_number("DEFAULT_COOLDOWN_TIME_SECONDS", 5.0, float)
            if cooldown_time is None else cooldown_time
        )
        self.disable_cooldowns = disable_cooldowns
        self.cache_responses = False if cache_responses is None else cache_responses
        self.cache_kwargs = deepcopy(cache_kwargs)
        self.model_group_alias = {} if model_group_alias is None else deepcopy(model_group_alias)
        self.model_group_retry_policy = deepcopy(model_group_retry_policy)
        self.routing_strategy_args = deepcopy(routing_strategy_args)
        self.router_general_settings = (RouterGeneralSettings() if router_general_settings is None
                                        else router_general_settings.model_copy(deep=True))
        self.set_verbose, self.debug_level, self.ignore_invalid_deployments = (
            set_verbose, debug_level, ignore_invalid_deployments)
        self.auto_router_capability_limit = auto_router_capability_limit
        self.fallback_access_check, self.fallback_budget_check = (
            fallback_access_check, fallback_budget_check)
        (self.enable_pre_call_checks, self.enable_tag_filtering, self.tag_filtering_match_any,
         self._prefix) = (enable_pre_call_checks, enable_tag_filtering,
                          tag_filtering_match_any, tag_routing_prefix)
        self.default_max_parallel_requests = default_max_parallel_requests
        self.assistants_config, self.alerting_config, self.provider_budget_config = (
            assistants_config, alerting_config, deepcopy(provider_budget_config))
        tools, guards = deepcopy(search_tools), deepcopy(guardrail_list)
        self.search_tools: list[models.SearchToolTypedDict] = [] if tools is None else tools
        self.guardrail_list: list[models.GuardrailTypedDict] = [] if guards is None else guards
        self.routing_plugins: list[models.RoutingPlugin] = [] if plugins is None else list(plugins)
        # ast-grep-ignore: no-long-names
        self.deployment_affinity_ttl_seconds = deployment_affinity_ttl_seconds
        self.model_group_affinity_config = deepcopy(model_group_affinity_config)
        self.enable_health_check_routing = enable_health_check_routing
        # ast-grep-ignore: no-long-names
        self.health_check_ignore_transient_errors = health_check_ignore_transient_errors
        groups = background_health_check_model_groups  # ast-grep-ignore: no-long-names
        self.background_health_check_model_groups = None if groups is None else frozenset(groups)
        self._init_state(DeploymentCatalog(text))
        self.apply_default_settings()

    def _init_state(self, catalog: DeploymentCatalog) -> None:
        self.model_list = catalog.rows
        self.model_names = catalog.names
        self.deployment_names = catalog.models
        self.healthy_deployments = self.model_list
        self.provider_default_deployment_ids = catalog.pattern_ids
        self.pattern_router = catalog.patterns
        self.team_pattern_routers = catalog.team_patterns
        self.model_id_to_deployment_index_map = catalog.by_id
        self.model_name_to_deployment_indices = catalog.by_name
        self.team_model_to_deployment_indices = catalog.by_team
        self.team_public_model_names = frozenset(name for _, name in catalog.by_team)
        self.cache = betterlite.DualCache()
        if self.cache_responses and betterlite.cache is None:
            betterlite.cache = betterlite.Cache(type="local")
        self.auto_routers: settings.Strategies = {}
        self.complexity_routers: settings.Strategies = {}
        self.adaptive_routers: settings.Strategies = {}
        self.quality_routers: settings.Strategies = {}
        self.router_budget_logger = self.leastbusy_logger = self.lowestcost_logger = None
        self.lowesttpm_logger = self.lowesttpm_logger_v2 = self.lowestlatency_logger = None
        self.default_deployment: CatalogRow | None = None
        self.access_groups: dict[str, list[str]] | None = None
        self.total_calls: defaultdict[str, int] = defaultdict(int)
        self.fail_calls: defaultdict[str, int] = defaultdict(int)
        self.success_calls: defaultdict[str, int] = defaultdict(int)
        self.deployment_stats: dict[str, dict[str, JsonValue]] = {}
        self.chat = router_chat(self.default_litellm_params, self)
        self._init_catalog(self._native_router)

    @override
    def completion(
        self, model: str | None, messages: Messages, **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        group = chat_arguments(model, kwargs.get("stream"), kwargs, self.default_litellm_params)
        return super().completion(group, messages, **kwargs)

    @override
    async def acompletion(
        self, model: str | None, messages: Messages, stream: CallValue = None, **kwargs: CallValue,
    ) -> ModelResponse | RouterStream:
        group = chat_arguments(model, stream, kwargs, self.default_litellm_params)
        return await super().acompletion(group, messages, stream=stream is True, **kwargs)

    @staticmethod
    def get_valid_args() -> list[str]:
        return [name for name in _SIGNATURE.parameters if name != "self"]

    def apply_default_settings(self) -> None:
        pass

    def discard(self) -> None:
        pass

    def get_model_names(self, team_id: str | None = None) -> list[str]:
        names: list[str] = []
        for row in self.get_model_list():
            if not (info := JSON_OBJECT.validate_python(row["model_info"])).get("team_id"):
                names.append(str(row["model_name"]))
            elif info["team_id"] == team_id and (public := info.get("team_public_model_name")):
                names.append(str(public))
        return names

    @property
    def retry_policy(self) -> RetryPolicy | None:
        return self._retry_policy

    @retry_policy.setter
    def retry_policy(self, value: RetryPolicy | None) -> None:
        with native_errors():
            self._write("retry_policy", value)

    def flush_cache(self) -> None:
        betterlite.cache = None
        self.cache.flush_cache()

    def reset(self) -> None:
        betterlite.success_callback, betterlite.failure_callback = [], []
        callbacks = settings.CallbackLists.model_validate(betterlite, from_attributes=True)
        callbacks.success.clear()
        callbacks.failure.clear()
        self.retry_policy = None
        self.flush_cache()

    def print_deployment(self, deployment: _Deployment) -> _Deployment:
        result = deepcopy(deployment)
        params = result["litellm_params"]
        key = params.get("api_key")
        if key is not None:
            params["api_key"] = f"{_KEY.validate_python(key)[:2]}**********"
        return result

_SIGNATURE: Final = inspect.signature(Router.__init__)
