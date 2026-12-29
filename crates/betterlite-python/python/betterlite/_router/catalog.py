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

class _Attributes(BaseModel):
    num_retries: int
    max_retries: int | None = None
    timeout: int | float
    retry_policy: RetryPolicy | None
    fallbacks: settings.Fallbacks
    context_window_fallbacks: settings.Fallbacks
    routing_strategy: str | None
    allowed_fails: int
    cooldown_time: int | float
    retry_after: int
    model_group_alias: dict[str, str | models.RouterModelGroupAliasItem] | None
    model_group_retry_policy: dict[str, RetryPolicy] | None
    routing_strategy_args: dict[str, JsonValue] | None
    enable_tag_filtering: bool | None
    enable_weighted_failover: bool
    tag_routing_prefix: str | None

class _Span(Protocol):
    def is_recording(self) -> bool: ...

_ARGS, _GROUPS, _ALIAS = "routing_strategy_args", "routing_groups", "model_group_alias"
_Value: TypeAlias = InitValue | models.RoutingStrategy
_Field: TypeAlias = BaseModel | JsonValue | _Span
_Bucket: TypeAlias = Mapping[str, _Field | Mapping[str, _Field]]
_Request: TypeAlias = Mapping[str, JsonValue | _Bucket | models.RoutingStrategy | set[str] | _Span]
_PARENT: Final = "litellm_parent_otel_span"
_Limit: TypeAlias = tuple[str, float, bool, list[str], list[str]]
_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], _Attributes]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_ACCESS: Final[TypeAdapter[dict[str, list[str]]]] = TypeAdapter(dict[str, list[str]])
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
_ROW: Final[TypeAdapter[CatalogRow]] = TypeAdapter(CatalogRow)
_INFO: Final[TypeAdapter[dict[str, JsonValue] | None]] = TypeAdapter(dict[str, JsonValue] | None)
_TEXT: Final[TypeAdapter[str | None]] = TypeAdapter(str | None)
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
    _native_router: NativeRouter
    _prefix: str | None = None
    routing_strategy_args: dict[str, JsonValue] | None

    @property
    def tag_routing_prefix(self) -> str | None:
        return self._prefix

    @tag_routing_prefix.setter
    def tag_routing_prefix(self, value: str | None) -> None:
        if self._prefix != value:
            self.update_settings(tag_routing_prefix=value)

    @property
    def retry_policy(self) -> RetryPolicy | None:
        return self._retry_policy

    @retry_policy.setter
    def retry_policy(self, value: RetryPolicy | None) -> None:
        with native_errors():
            self._publish(to_json([("retry_policy", value)]).decode())
        self._retry_policy = value

    def _init_catalog(self) -> None:
        cfg = _Attributes.model_validate(self, from_attributes=True)
        data = cfg.model_dump_json(include=cfg.model_fields_set)
        self._catalog = NativeRouterCatalog(self._native_router, data)
        self._publish = self._catalog.update_settings

    @contextmanager
    def _change(self) -> Generator[NativeRouterCatalog, None, None]:
        with native_errors():
            yield (live := self._catalog)
            self.model_list, self.model_names, _ = _CATALOG.validate_json(live.attributes())

    def update_settings(self, **kwargs: _Value) -> None:
        values: dict[str, _Value] = {**self.get_settings()}
        with native_errors():
            try:
                self._apply(values, kwargs)
            finally:
                cfg = _Attributes.model_validate(values)
                self.num_retries, self.allowed_fails = cfg.num_retries, cfg.allowed_fails
                self.timeout, self.cooldown_time = cfg.timeout, cfg.cooldown_time
                if "max_retries" in cfg.model_fields_set:
                    self.max_retries = cfg.max_retries
                self.model_group_alias = cfg.model_group_alias
                self.model_group_retry_policy = cfg.model_group_retry_policy
                self.enable_tag_filtering = cfg.enable_tag_filtering
                self.enable_weighted_failover = cfg.enable_weighted_failover
                self._prefix, self.retry_after = cfg.tag_routing_prefix, cfg.retry_after
                self._retry_policy = cfg.retry_policy
                regular, context = cfg.fallbacks, cfg.context_window_fallbacks
                self.fallbacks = settings.Omitted() if regular is None else regular
                self.context_window_fallbacks = settings.Omitted() if context is None else context

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with self._change() as catalog:
            catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))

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

    def get_model_names(self, team_id: str | None = None) -> list[str]:
        with native_errors():
            rows = _NAMES.validate_json(self._catalog.model_names(json.dumps(team_id)))
            return sorted(rows, key=settings.AliasOrder(self.model_group_alias).__getitem__)

    def get_model_list(self, model_name: str | None = None, team_id: str | None = None) -> _Rows:
        with native_errors():
            rows = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            order = settings.AliasOrder(self.model_group_alias)
            return sorted(_ROWS.validate_json(rows), key=order.rank)

    def get_model_access_groups(
        self, model_name: str | None = None, model_access_group: str | None = None,
        team_id: str | None = None) -> dict[str, list[str]]:
        with native_errors():
            filters = (json.dumps(model_name), json.dumps(model_access_group), json.dumps(team_id))
            return _ACCESS.validate_json(self._catalog.model_access_groups(*filters))

    def get_settings(self) -> dict[str, JsonValue | RetryPolicy]:
        with native_errors():
            raw = JSON_OBJECT.validate_json(self._catalog.get_settings())
        cfg = _Attributes.model_validate(self, from_attributes=True)
        answer: dict[str, JsonValue | RetryPolicy] = cfg.model_dump(include=cfg.model_fields_set)
        answer.update(retry_policy=self.retry_policy, routing_groups=raw[_GROUPS])
        match raw["routing_strategy_args"]:
            case str() as encoded if self.routing_strategy == "latency-based-routing":
                answer["routing_strategy_args"] = JSON_OBJECT.validate_json(encoded)
            case object():
                pass
        return answer

    def _strategy(self, strategy: str | None, args: _Value) -> None:
        # Init reads the first args pair. Repeating the saved value defers reactivation.
        saved = (_ARGS, self.routing_strategy_args)
        pairs = [("routing_strategy", strategy), (_ARGS, args), saved, saved]
        try:
            self._publish(to_json(pairs).decode())
        except NativeError:
            # The native pass also checks the old groups. Validate against final aliases below.
            current = JSON_OBJECT.validate_json(self._catalog.get_settings())
            if current["routing_strategy"] != strategy:
                raise
        self.routing_strategy = strategy

    def _apply(self, values: dict[str, _Value], kwargs: dict[str, _Value]) -> None:
        previous = self.routing_strategy_args
        for name, value in kwargs.items():
            if name == _ARGS:
                args = _INFO.validate_python(value)
                self._publish(to_json([(name, args)] * 2).decode())
                self.routing_strategy_args = args
            elif name == "routing_strategy":
                strategy = _TEXT.validate_json(to_json(value))
                if self.routing_strategy != strategy:
                    if JSON_OBJECT.validate_json(self._catalog.get_settings())[name] == strategy:
                        self._strategy(self.routing_strategy, previous)
                    self._strategy(strategy, kwargs.get(_ARGS))
            elif name in _Attributes.model_fields or name == "optional_pre_call_checks":
                if name in {_ALIAS, "tag_routing_prefix"}:
                    _Attributes.model_validate({**values, name: value})
                self._publish(to_json([(name, value)]).decode())
                raw = JSON_OBJECT.validate_json(self._catalog.get_settings())
                values[name] = value if name == _ALIAS else raw.get(name)
        if self.routing_strategy_args != previous:
            current = (_ARGS, self.routing_strategy_args)
            self._publish(to_json([current, (_ARGS, previous), current]).decode())
        if values["routing_strategy"] != self.routing_strategy or _GROUPS in kwargs:
            groups = kwargs[_GROUPS] if _GROUPS in kwargs else values[_GROUPS]
            self._publish(to_json([(_ALIAS, values[_ALIAS]), (_GROUPS, groups)]).decode())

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
