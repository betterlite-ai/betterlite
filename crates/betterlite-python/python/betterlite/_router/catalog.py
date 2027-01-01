import json
from collections.abc import Callable, Generator, Mapping
from contextlib import contextmanager
from typing import Final, Protocol, TypeAlias

from pydantic import BaseModel, InstanceOf, JsonValue, TypeAdapter
from pydantic_core import to_json

import betterlite
from betterlite._completion.arguments import JSON_OBJECT, messages_value, response_format_value
from betterlite._native import NativeError, NativeRouter, NativeRouterCatalog
from betterlite._router import settings
from betterlite._router.calls import FAILURE, Messages, native_errors, router_error
from betterlite._router.deployments import AliasSettings, RouterDeployments
from betterlite.types import router as models
from betterlite.types.router import CatalogRow, Deployment, RetryPolicy
from betterlite.types.utils.base import Dumpable, InitValue


class _Attributes(AliasSettings):
    num_retries: int | None = None
    max_retries: int | None = None
    timeout: int | float | None = None
    retry_policy: RetryPolicy | None = None
    fallbacks: settings.Fallbacks = None
    context_window_fallbacks: settings.Fallbacks = None
    routing_strategy: InstanceOf[models.RoutingStrategy] | str | None = None
    allowed_fails: int | None = None
    cooldown_time: int | float | None = None
    retry_after: int | None = None
    model_group_retry_policy: dict[str, RetryPolicy] | None = None
    routing_strategy_args: dict[str, JsonValue] | None = None
    enable_tag_filtering: bool | None = None
    enable_weighted_failover: bool = False
    tag_routing_prefix: str | None = None

    @classmethod
    def publish(cls, catalog: NativeRouterCatalog, send: Callable[[str], str],
                name: str, value: InitValue | models.RoutingStrategy) -> "_Attributes":
        candidate: dict[str, InitValue | models.RoutingStrategy] = {name: value}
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


class _Span(Protocol):
    def is_recording(self) -> bool: ...

_STRATEGY, _ARGS, _GROUPS = "routing_strategy", "routing_strategy_args", "routing_groups"
_Value: TypeAlias = InitValue | models.RoutingStrategy
_View = dict[str, JsonValue | models.RoutingStrategy | RetryPolicy | dict[str, RetryPolicy]]
_Field: TypeAlias = BaseModel | JsonValue | _Span
_Bucket: TypeAlias = Mapping[str, _Field | Mapping[str, _Field]]
_Request: TypeAlias = Mapping[str, JsonValue | _Bucket | models.RoutingStrategy | set[str] | _Span]
_PARENT: Final = "litellm_parent_otel_span"
_Limit: TypeAlias = tuple[str, float, bool, list[str], list[str]]
_ACCESS: Final[TypeAdapter[dict[str, list[str]]]] = TypeAdapter(dict[str, list[str]])
_ROW: Final[TypeAdapter[CatalogRow]] = TypeAdapter(CatalogRow)
_INFO: Final[TypeAdapter[dict[str, JsonValue] | None]] = TypeAdapter(dict[str, JsonValue] | None)
_NAMES: Final[TypeAdapter[list[str]]] = TypeAdapter(list[str])
_FOUND: Final[TypeAdapter[bool]] = TypeAdapter(bool)
_GROUP: Final[TypeAdapter[models.ModelGroupInfo | None]] = TypeAdapter(models.ModelGroupInfo | None)
_LIMIT: Final[TypeAdapter[_Limit]] = TypeAdapter(_Limit)


@contextmanager
def _selection_errors() -> Generator[None, None, None]:
    try:
        yield
    except NativeError as error:
        failure = FAILURE.validate_json(str(error))
        if failure["type"] != "RouterRateLimitError" or "message" not in failure:
            raise router_error(error) from error
        model, delay, checks, cooling, ids = _LIMIT.validate_json(failure["message"])
        raise models.RouterRateLimitError(
            model, cooldown_time=delay, enable_pre_call_checks=checks,
            cooldown_list=cooling, model_ids=ids,
        ) from error


def _selection(model: str, messages: Messages | None, inputs: str | list[JsonValue] | None,
               request: _Request, *, specific: bool | None) -> str:
    options = {name: value for name, value in request.items() if name != _PARENT}
    for name in ("metadata", "litellm_metadata"):
        match request.get(name):
            case Mapping() as bucket:
                row: dict[str, _Field | Mapping[str, _Field]] = dict(bucket)
                row.pop(_PARENT, None)
                if (key := row.get("user_api_key_auth")) is not None:
                    keep = {"models", "team_models"}
                    match key:
                        case Dumpable():
                            keep.add("user_role")
                        case object():
                            pass
                    row["user_api_key_auth"] = JSON_OBJECT.validate_json(to_json(key, include=keep))
                options[name] = row
            case object():
                pass
    payload: dict[str, JsonValue | _Request] = {
        "model_alias_map": betterlite.model_alias_map,
        "disable_token_counter": betterlite.disable_token_counter,
        "messages": None if messages is None else messages_value(list(messages)),
        "model": model, "input": inputs, "specific_deployment": specific, "request_kwargs": options,
    }
    exclude = {"request_kwargs": {"litellm_params": {"metadata": {_PARENT}}}}
    return to_json(payload, exclude=exclude).decode()


class RouterCatalog(RouterDeployments):
    _selector: models.RoutingStrategy | None = None
    _latency: settings.LatencyArgs | None = None
    routing_strategy: models.RoutingStrategy | str | None

    @property
    def tag_routing_prefix(self) -> str | None:
        return self._prefix

    @tag_routing_prefix.setter
    def tag_routing_prefix(self, value: str | None) -> None:
        with native_errors():
            self._write("tag_routing_prefix", value)

    @property
    def retry_policy(self) -> RetryPolicy | None:
        return self._retry_policy

    @retry_policy.setter
    def retry_policy(self, value: RetryPolicy | None) -> None:
        with native_errors():
            self._write("retry_policy", value)

    def _init_catalog(self, live: NativeRouter) -> None:
        cfg = _Attributes.model_validate(self, from_attributes=True)
        self._catalog = NativeRouterCatalog(live, cfg.model_dump_json(include=cfg.model_fields_set))
        self._publish, self._snapshot = self._catalog.update_settings, self._catalog.get_settings

    def _write(self, name: str, value: _Value) -> None:
        cfg = _Attributes.publish(self._catalog, self._publish, name, value)
        if name == "timeout":
            self.timeout = cfg.timeout
        elif name == "num_retries":
            self.num_retries = cfg.num_retries
        elif name == "allowed_fails":
            self.allowed_fails = cfg.allowed_fails
        elif name == "cooldown_time":
            self.cooldown_time = cfg.cooldown_time
        elif name == "max_retries":
            self.max_retries = cfg.max_retries
        elif name == "retry_after":
            self.retry_after = cfg.retry_after
        else:
            self._routing_option(name, cfg)

    def _routing_option(self, name: str, cfg: _Attributes) -> None:
        if name == "model_group_alias":
            self.model_group_alias = cfg.model_group_alias
        elif name == "model_group_retry_policy":
            self.model_group_retry_policy = cfg.model_group_retry_policy
        elif name == "enable_tag_filtering":
            self.enable_tag_filtering = cfg.enable_tag_filtering
        elif name == "tag_routing_prefix":
            self._prefix = cfg.tag_routing_prefix
        elif name == "enable_weighted_failover":
            self.enable_weighted_failover = cfg.enable_weighted_failover
        elif name == "retry_policy":
            self._retry_policy = cfg.retry_policy
        elif name == "fallbacks":
            self.fallbacks = settings.Omitted() if cfg.fallbacks is None else cfg.fallbacks
        elif name == "context_window_fallbacks":
            context = cfg.context_window_fallbacks
            self.context_window_fallbacks = settings.Omitted() if context is None else context

    def delete_deployment(self, id: str) -> Deployment | None:  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L10183
        with native_errors():
            return self._edited(self._catalog.delete_deployment(json.dumps(id)))

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with native_errors():
            payload = deployment.model_dump_json(exclude_none=True, fallback=response_format_value)
            return self._edited(self._catalog.add_deployment(payload), deployment)

    def get_model_info(self, id: str) -> dict[str, JsonValue] | None:  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L10802
        with native_errors():
            return _INFO.validate_json(self._catalog.model_info(json.dumps(id)))

    def get_model_group_info(self, model_group: str) -> models.ModelGroupInfo | None:
        with native_errors():
            return _GROUP.validate_json(self._catalog.model_group_info(json.dumps(model_group)))

    def get_model_ids(self, model_name: str | None = None,
        exclude_team_models: bool = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L11444
    ) -> list[str]:
        with native_errors():
            ids = self._catalog.model_ids(json.dumps(model_name), json.dumps(exclude_team_models))
            return _NAMES.validate_json(ids)

    def has_model_id(self, candidate_id: str) -> bool:
        with native_errors():
            return _FOUND.validate_json(self._catalog.has_model_id(json.dumps(candidate_id)))

    def get_model_access_groups(
        self, model_name: str | None = None, model_access_group: str | None = None,
        team_id: str | None = None) -> dict[str, list[str]]:
        with native_errors():
            filters = (json.dumps(model_name), json.dumps(model_access_group), json.dumps(team_id))
            return _ACCESS.validate_json(self._catalog.model_access_groups(*filters))

    def get_settings(self) -> _View:
        values: _View = dict(cfg := _Attributes.model_validate(self, from_attributes=True))
        answer = {name: values[name] for name in cfg.model_fields_set}
        if self._latency is not None and cfg.routing_strategy == "latency-based-routing":
            answer[_ARGS] = JSON_OBJECT.validate_json(self._latency.model_dump_json())
        with native_errors():
            return {**answer, _GROUPS: JSON_OBJECT.validate_json(self._snapshot())[_GROUPS]}

    def _install(self, name: str | None, args: _Value, saved: _Value, *, init: bool = True) -> None:
        reapply, selector = not init and name != "lar1", self._selector
        kind = next((option for option in models.RoutingStrategy if option.value == name), None)
        if init and (kind is not None or name in (None, "simple-shuffle")):
            self._selector = self._latency = None
            selector = settings.selector(kind, args)
        elif reapply and (kind is None or kind != selector or args is None):
            return
        active = JSON_OBJECT.validate_json(self._snapshot())[_STRATEGY]
        try:
            if kind is models.RoutingStrategy.LATENCY_BASED:
                self._latency = (args := settings.LatencyArgs.model_validate(args)).model_copy()
                args.max_latency_list_size = min(0xFFFF_FFFF, max(0, args.max_latency_list_size))
            prior = saved if active != name else (dict[str, JsonValue]() if saved is None else None)
            pairs = ((_STRATEGY, name), (_ARGS, args), (_ARGS, prior), (_ARGS, saved))
            self._publish(to_json(pairs).decode())
        except (NativeError, ValueError):
            installed = JSON_OBJECT.validate_json(self._snapshot())[_STRATEGY]
            if not reapply and (active == name or installed != name):
                raise
        self._selector = selector

    def update_settings(self, **kwargs: _Value) -> None:
        cfg = _Attributes.model_validate(self, from_attributes=True)
        strategy, args = cfg.routing_strategy, cfg.routing_strategy_args
        with native_errors():
            for name, value in kwargs.items():
                if name == _ARGS:
                    self.routing_strategy_args = args = _INFO.validate_python(value)
                    self._publish(to_json(((name, args),) * 2).decode())
                elif name == _STRATEGY:
                    if strategy != (new := settings.STRATEGY.validate_json(to_json(value))):
                        self._install(new, ({_ARGS: dict[str, JsonValue]()} | kwargs)[_ARGS], args)
                    self.routing_strategy = strategy = new
                elif name in _Attributes.model_fields or name == "optional_pre_call_checks":
                    self._write(name, value)
            if args != cfg.routing_strategy_args:
                self._install(settings.normalize_strategy(strategy), args, args, init=False)
            if strategy != cfg.routing_strategy or _GROUPS in kwargs:
                self._sync_aliases()
                source: Mapping[str, _Value] = kwargs if _GROUPS in kwargs else self.get_settings()
                self._publish(to_json(((_GROUPS, source[_GROUPS]),)).decode())
                self._groups = None

    def get_available_deployment(
        self, model: str, messages: Messages | None = None,
        input: str | list[JsonValue] | None = None,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L14157
        specific_deployment: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L14158
        request_kwargs: _Request | None = None,
    ) -> CatalogRow:
        options: _Request = {} if request_kwargs is None else request_kwargs
        text = _selection(model, messages, input, options, specific=specific_deployment)
        with _selection_errors():
            return _ROW.validate_json(self._catalog.available_deployment(text))

    async def async_get_available_deployment(
        self, model: str, request_kwargs: _Request, messages: Messages | None = None,
        input: str | list[JsonValue] | None = None,  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L13287
        specific_deployment: bool | None = False,  # noqa: FBT001, FBT002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L13288
    ) -> CatalogRow:
        with _selection_errors():
            text = _selection(model, messages, input, request_kwargs, specific=specific_deployment)
            result = await self._catalog.aavailable_deployment(text)
        return _ROW.validate_json(result)

    def set_custom_routing_strategy(
        self, CustomRoutingStrategy: models.CustomRoutingStrategyBase,  # noqa: N803  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L14719
    ) -> None:
        del CustomRoutingStrategy
        raise NotImplementedError(
            "set_custom_routing_strategy is not supported by betterlite: "
            "custom routing strategies written in Python cannot run inside the native router"
        )
