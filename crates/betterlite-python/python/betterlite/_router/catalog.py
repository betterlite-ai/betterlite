import inspect
import json
from collections.abc import Generator, Mapping, Sequence
from contextlib import contextmanager
from typing import Final, Protocol, TypeAlias

from pydantic import BaseModel, JsonValue, TypeAdapter
from pydantic_core import to_json

import betterlite
from betterlite._completion.arguments import JSON_OBJECT, CallValue, messages_value
from betterlite._native import NativeError, NativeRouter, NativeRouterCatalog
from betterlite._router import settings
from betterlite._router.calls import FAILURE, Messages, native_errors, router_error
from betterlite.types import router as models
from betterlite.types.router import CatalogRow, Deployment, RetryPolicy
from betterlite.types.utils.base import Dumpable, InitValue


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
_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], settings.Attributes]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_ACCESS: Final[TypeAdapter[dict[str, list[str]]]] = TypeAdapter(dict[str, list[str]])
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
_ROW: Final[TypeAdapter[CatalogRow]] = TypeAdapter(CatalogRow)
_INFO: Final[TypeAdapter[dict[str, JsonValue] | None]] = TypeAdapter(dict[str, JsonValue] | None)
_NAMES: Final[TypeAdapter[list[str]]] = TypeAdapter(list[str])
_FOUND: Final[TypeAdapter[bool]] = TypeAdapter(bool)
_DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)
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

class RouterCatalog:
    _selector: models.RoutingStrategy | None = None
    _latency: settings.LatencyArgs | None = None
    _groups: _Rows | None = None
    routing_strategy: models.RoutingStrategy | str | None
    model_list: list[CatalogRow]
    @property
    def tag_routing_prefix(self) -> str | None:
        return self._prefix
    @tag_routing_prefix.setter
    def tag_routing_prefix(self, value: str | None) -> None:
        with native_errors():
            self._write("tag_routing_prefix", value)

    def _init_catalog(self, live: NativeRouter) -> None:
        cfg = settings.Attributes.model_validate(self, from_attributes=True)
        self._catalog = NativeRouterCatalog(live, cfg.model_dump_json(include=cfg.model_fields_set))
        self._publish, self._snapshot = self._catalog.update_settings, self._catalog.get_settings

    @contextmanager
    def _change(self, *, replace: bool = False) -> Generator[NativeRouterCatalog, None, None]:
        with native_errors():
            before = (live := self._catalog).attributes()
            yield live
            if (after := live.attributes()) != before or replace:
                rows, self.model_names, _ = _CATALOG.validate_json(after)
                if not replace and (old := self.model_list):
                    models.restore_env(rows if len(rows) < len(old) else rows[:-1], old)
                self.model_list, self._groups = rows, None

    def _write(self, name: str, value: _Value) -> None:
        cfg = settings.Attributes.publish(self._catalog, self._publish, name, value)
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

    def _routing_option(self, name: str, cfg: settings.Attributes) -> None:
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

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with self._change(replace=True) as catalog:
            catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))
        self.get_model_list()

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with self._change() as catalog:
            answer = catalog.add_deployment(deployment.model_dump_json(exclude_none=True))
            return _DEPLOYMENT.validate_json(answer)

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        with self._change() as catalog:
            answer = catalog.upsert_deployment(deployment.model_dump_json(exclude_none=True))
            return _DEPLOYMENT.validate_json(answer)

    def delete_deployment(self, id: str) -> Deployment | None:  # noqa: A002  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L10183
        with self._change() as catalog:
            return _DEPLOYMENT.validate_json(catalog.delete_deployment(json.dumps(id)))

    def get_deployment(self, model_id: str) -> Deployment | None:
        with native_errors():
            return _DEPLOYMENT.validate_json(self._catalog.deployment(json.dumps(model_id)))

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

    def get_model_list(self, model_name: str | None = None, team_id: str | None = None) -> _Rows:
        with native_errors():
            order = self._sync_aliases()
            data = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
        models.restore_env(rows := _ROWS.validate_json(data), self.model_list)
        if model_name is not None:
            return rows
        groups: _Rows = []
        for row in rows[:(end := len(rows) - len(self.model_list))]:
            (order[key] if (key := str(row["model_name"])) in order else groups).append(row)
        self._groups = groups if self._groups is None else self._groups
        return [row for group in order.values() for row in group] + self._groups + rows[end:]

    def get_model_access_groups(
        self, model_name: str | None = None, model_access_group: str | None = None,
        team_id: str | None = None) -> dict[str, list[str]]:
        with native_errors():
            filters = (json.dumps(model_name), json.dumps(model_access_group), json.dumps(team_id))
            return _ACCESS.validate_json(self._catalog.model_access_groups(*filters))

    def get_settings(self) -> _View:
        values: _View = dict(cfg := settings.Attributes.model_validate(self, from_attributes=True))
        answer = {name: values[name] for name in cfg.model_fields_set}
        if self._latency is not None and cfg.routing_strategy == "latency-based-routing":
            answer[_ARGS] = JSON_OBJECT.validate_json(self._latency.model_dump_json())
        with native_errors():
            return {**answer, _GROUPS: JSON_OBJECT.validate_json(self._snapshot())[_GROUPS]}

    def _sync_aliases(self) -> dict[str, _Rows]:
        aliases = settings.Attributes.model_validate(self, from_attributes=True).model_group_alias
        if JSON_OBJECT.validate_json(self._snapshot())["model_group_alias"] != aliases:
            self._publish(to_json((("model_group_alias", aliases),)).decode())
        return dict[str, _Rows]() if aliases is None else {name: _Rows() for name in aliases}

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
        cfg = settings.Attributes.model_validate(self, from_attributes=True)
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
                elif name in settings.Attributes.model_fields or name == "optional_pre_call_checks":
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
            return _ROW.validate_json(await self._catalog.aavailable_deployment(text))

    def set_custom_routing_strategy(
        self, CustomRoutingStrategy: models.CustomRoutingStrategyBase,  # noqa: N803  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L14719
    ) -> None:
        del CustomRoutingStrategy
        raise NotImplementedError(
            "set_custom_routing_strategy is not supported by betterlite: "
            "custom routing strategies written in Python cannot run inside the native router"
        )
