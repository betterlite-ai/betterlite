import inspect
import json
from collections import defaultdict, deque
from collections.abc import Callable, Mapping, Sequence
from copy import deepcopy
from typing import Annotated, Final, TypeAlias

from pydantic import AliasPath, BaseModel, Field, InstanceOf, JsonValue, TypeAdapter
from pydantic.types import OnErrorOmit, StrictStr
from pydantic_core import to_json

from betterlite._completion import arguments
from betterlite._completion.arguments import JSON_OBJECT, CallValue, response_format_value
from betterlite._native import NativeRouterCatalog
from betterlite._provider.lookup import inferred_provider
from betterlite._router import settings
from betterlite._router.calls import native_errors
from betterlite._router_types import Deployment, RouterModelGroupAliasItem, RoutingGroup
from betterlite.types.router import CatalogRow, GenericLiteLLMParams, PatternIndex

_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], dict[str, JsonValue]]
_Aliases: TypeAlias = dict[str, str | RouterModelGroupAliasItem]
_QueueKey: TypeAlias = tuple[str, tuple[str, ...] | None]
_ParamQueues: TypeAlias = defaultdict[_QueueKey, deque[dict[str, JsonValue]]]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
_GROUPS: Final[TypeAdapter[list[RoutingGroup]]] = TypeAdapter(list[RoutingGroup])
_DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)
_TEXT_PARAMS: Final[TypeAdapter[dict[str, str]]] = TypeAdapter(dict[str, OnErrorOmit[StrictStr]])
_PRESERVED: Final[set[str]] = {"aws_session_tags", "response_format"}

class _ListRow(BaseModel, hide_input_in_errors=True):
    model_name: str
    litellm_params: InstanceOf[Mapping[str, CallValue]]
    environments: Annotated[tuple[str, ...] | None,
        Field(validation_alias=AliasPath("model_info", "supported_environments"))] = None
    organization: Annotated[str | list[str | None] | None,
        Field(validation_alias=AliasPath("litellm_params", "organization"))] = None

class AliasSettings(BaseModel):
    model_group_alias: _Aliases | None = None

def _alias_target(item: str | RouterModelGroupAliasItem) -> str:
    match item:
        case str():
            return item
        case Mapping():
            return item["model"]

def _rank(pattern: str) -> tuple[int, int]:
    complexity = sum(character in "*+?\\^$|()" for character in pattern)
    return len(pattern), complexity

def _team(row: CatalogRow) -> tuple[str, str] | None:
    team, public = (info := row["model_info"]).get("team_id"), info.get("team_public_model_name")
    return None if team is None or public is None else (str(team), str(public))

def _matches(row: CatalogRow, name: str, *, team: bool) -> bool:
    pattern = str(row["model_info"]["team_public_model_name"]) if team else row["model_name"]
    prefix, *parts = pattern.split("*")
    if not name.startswith(prefix):
        return False
    start = len(prefix)
    # The earliest literal leaves the most room for later parts. A wildcard cannot cross LF.
    for part in parts:
        if (found := name.find(part, start)) < 0 or name.find("\n", start, found) >= 0:
            return False
        start = found + len(part)
    return True

def _winning_rows(index: PatternIndex, name: str, *, team: bool = False) -> list[CatalogRow]:
    groups = index.patterns.values()
    for rows in groups:
        if _matches(rows[0], name, team=team):
            return rows
    if not groups or (provider := inferred_provider(name)) is None:
        return []
    full = f"{provider}/{name}"
    return next((rows for rows in groups if _matches(rows[0], full, team=team)), list[CatalogRow]())

def _restore(rows: _Rows, sources: list[CatalogRow]) -> None:
    for row, source in zip(rows, sources, strict=True):
        info = deepcopy(source["model_info"])
        if "access_groups" not in JSON_OBJECT.validate_python(row["model_info"]):
            info.pop("access_groups", None)
        row["model_info"] = info
        # Native JSON cannot distinguish tuples from lists or model classes from schemas.
        if fields := (original := source["litellm_params"]).keys() & _PRESERVED:
            params = JSON_OBJECT.validate_python(row["litellm_params"])
            row["litellm_params"] = params | {key: deepcopy(original[key]) for key in fields}

def _list_payload(entries: list[Mapping[str, CallValue]]) -> tuple[str, _ParamQueues]:
    queues: _ParamQueues = defaultdict(deque)
    sources: dict[int, tuple[_ListRow, GenericLiteLLMParams]] = {}
    for position, entry in enumerate(entries):
        params = (source := _ListRow.model_validate(entry)).litellm_params
        if values := {key: params[key] for key in _PRESERVED if params.get(key) is not None}:
            selected = GenericLiteLLMParams.model_validate(values)
            sources[position] = source, selected
            wire = selected.model_dump(mode="json", exclude_unset=True, exclude={"response_format"})
            entries[position] = {**entry, "litellm_params": {**params, **wire}}
    text = settings.settings_text(inspect.Signature(), model_list=entries)
    incoming = _ROWS.validate_python(JSON_OBJECT.validate_json(text)["model_list"])
    for position, (source, selected) in sources.items():
        raw = (item := incoming[position]).get("model_info")
        info: dict[str, JsonValue] = {} if raw is None else JSON_OBJECT.validate_python(raw)
        wire_params = JSON_OBJECT.validate_python(item["litellm_params"])
        if "id" not in info:
            resolved = dict(source.litellm_params)
            strings = _TEXT_PARAMS.validate_python(resolved)
            resolved.update({key: wire_params[key] for key, value in strings.items()
                             if value.startswith("os.environ/")})
            item["model_info"] = {**info, "id": settings.deployment_id(source.model_name, resolved)}
        if not arguments.is_response_format_class(source.litellm_params.get("response_format")):
            selected["response_format"] = wire_params.get("response_format")
        if fields := selected.model_dump(include=_PRESERVED, exclude_none=True):
            saved = queues[source.model_name, source.environments]
            match source.organization:
                case list() as names:
                    saved.extend(deepcopy(fields) for _name in names)
                case str() | None:
                    saved.append(fields)
    return json.dumps(incoming), queues

class RouterDeployments:
    pattern_router: PatternIndex
    team_pattern_routers: dict[str, PatternIndex]
    _catalog: NativeRouterCatalog
    _publish: Callable[[str], str]
    _snapshot: Callable[[], str]
    _groups: _Rows | None = None

    def _init_rows(self, rows: list[CatalogRow]) -> None:
        self.model_list = rows
        self.provider_default_deployment_ids: list[str] = []
        # Native startup consumes the environment restriction once it matches.
        self._retained = any("supported_environments" in row["model_info"] for row in rows)

    def _index_rows(self, rows: list[CatalogRow]) -> None:
        self.model_name_to_deployment_indices: dict[str, list[int]] = {}
        self.team_model_to_deployment_indices: dict[tuple[str, str], list[int]] = {}
        for position, row in enumerate(rows):
            if name := row["model_name"]:
                self.model_name_to_deployment_indices.setdefault(name, []).append(position)
            if (key := _team(row)) is not None:
                self.team_model_to_deployment_indices.setdefault(key, []).append(position)
        teams = self.team_model_to_deployment_indices
        self.team_public_model_names = frozenset(name for _, name in teams)
        self.model_list, self._groups = rows, None

    def _register_patterns(self, rows: list[CatalogRow]) -> None:
        for row in rows:
            if "*" in row["model_name"]:
                self.pattern_router.add(row["model_name"], row)
                self.provider_default_deployment_ids.append(str(row["model_info"]["id"]))
            if (key := _team(row)) is not None and "*" in key[1]:
                self.team_pattern_routers.setdefault(key[0], PatternIndex()).add(key[1], row)
        for index in (self.pattern_router, *self.team_pattern_routers.values()):
            ordered = sorted(index.patterns, key=_rank, reverse=True)
            index.patterns = {key: index.patterns[key] for key in ordered}

    def _edited(self, answer: str, submitted: Deployment | None = None) -> Deployment | None:
        if (changed := _DEPLOYMENT.validate_json(answer)) is None:
            return None
        key = str(changed.model_info.id)
        rows, self.model_names, _ = _CATALOG.validate_json(self._catalog.attributes())
        ids, retained = self.model_id_to_deployment_index_map, self.model_list.copy()
        if (removed := ids.pop(key, None)) is not None:
            previous = retained.pop(removed)
            for other, position in ids.items():
                if position > removed:
                    ids[other] = position - 1
            defaults = self.provider_default_deployment_ids
            defaults[:] = [item for item in defaults if item != key]
            for team, index in ((None, self.pattern_router), *self.team_pattern_routers.items()):
                index.patterns = {pattern: kept for pattern, entries in index.patterns.items()
                    if (kept := [row for row in entries if row["model_info"]["id"] != key])}
                if team is not None and not index.patterns:
                    del self.team_pattern_routers[team]
            if submitted is None:
                changed = Deployment.model_validate(previous)
        if submitted is not None:
            # The native spec mirrors prices from parameters, even on a model_info-only edit.
            row = rows[-1]
            info = submitted.model_info.model_dump(mode="json", exclude_none=True)
            self._retained |= info != row["model_info"]
            row["model_info"] = info
            if params := submitted.litellm_params.model_dump(include=_PRESERVED, exclude_none=True):
                row["litellm_params"].update(params)
                self._retained = True
            changed = Deployment.model_validate(row)
            ids[key] = len(retained)
            retained.append(row)
            self._register_patterns([row])
        self._index_rows(retained)
        return changed

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        payload, queues = _list_payload(list(model_list))
        with native_errors():
            self._catalog.set_model_list(payload)
            rows, self.model_names, _ = _CATALOG.validate_json(self._catalog.attributes())
            self._retained = bool(queues)
            self.model_id_to_deployment_index_map: dict[str, int] = {}
            for position, row in enumerate(rows):
                self.model_id_to_deployment_index_map[str(row["model_info"]["id"])] = position
                if (params := row["litellm_params"]).keys() & _PRESERVED:
                    source = _ListRow.model_validate(row)
                    params.update(queues[source.model_name, source.environments].popleft())
            self._index_rows(rows)
            self.pattern_router, self.team_pattern_routers = PatternIndex(), {}
            self.provider_default_deployment_ids.clear()
            self._register_patterns(rows)
        self.get_model_list()

    def get_deployment(self, model_id: str) -> Deployment | None:
        if (index := self.model_id_to_deployment_index_map.get(model_id)) is None:
            return None
        return Deployment.model_validate(deepcopy(self.model_list[index]))

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        key = deployment.model_info.id
        previous = self.get_deployment(key) if key is not None else None
        if previous is not None and (
            previous.model_name, previous.litellm_params, previous.model_info,
        ) == (deployment.model_name, deployment.litellm_params, deployment.model_info):
            return None
        payload = deployment.model_dump_json(exclude_none=True, fallback=response_format_value)
        with native_errors():
            changed = self._edited(self._catalog.upsert_deployment(payload), deployment)
            if changed is None and previous is not None:
                # Changes visible only in Python still move the deployment to the end.
                self._catalog.delete_deployment(json.dumps(key))
                return self._edited(self._catalog.add_deployment(payload), deployment)
            return changed

    def _sync_aliases(self) -> _Aliases:
        aliases = AliasSettings.model_validate(self, from_attributes=True).model_group_alias
        if JSON_OBJECT.validate_json(self._snapshot())["model_group_alias"] != aliases:
            self._publish(to_json((("model_group_alias", aliases),)).decode())
        return _Aliases() if aliases is None else aliases

    def _listing_sources(self, aliases: _Aliases, name: str | None, team: str | None,
                         leading: _Rows) -> list[CatalogRow]:
        named = {key: [self.model_list[index] for index in indices]
                 for key, indices in self.model_name_to_deployment_indices.items()}
        settings_view = JSON_OBJECT.validate_json(self._snapshot())
        groups = _GROUPS.validate_python(settings_view["routing_groups"])
        virtual = {
            group.group_name: [row for key in group.models if key in named for row in named[key]]
            for group in groups if group.group_name not in named and group.group_name not in aliases
        }
        targets = named | virtual
        virtual.update({alias: targets[key] for alias, item in aliases.items()
                        if (key := _alias_target(item)) in targets})
        if name is None:
            sources = {key: iter(items) for key, items in virtual.items()}
            return [next(sources[str(row["model_name"])]) for row in leading] + self.model_list
        teams = self.team_model_to_deployment_indices
        indices = teams.get((team, name)) if team is not None else None
        public: list[CatalogRow] = [self.model_list[index] for index in indices] if indices else []
        if not public and name in named:
            public = [row for row in named[name]
                      if team is None or row["model_info"].get("team_id") in (None, team)]
        if name in virtual:
            public.extend(virtual[name])
        if public:
            return public
        matched = _winning_rows(self.pattern_router, name)
        local = self.team_pattern_routers.get(team) if team is not None else None
        return matched if local is None else matched + _winning_rows(local, name, team=True)

    def get_model_list(self, model_name: str | None = None, team_id: str | None = None) -> _Rows:
        with native_errors():
            aliases = self._sync_aliases()
            data = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            rows = _ROWS.validate_json(data)
            end = len(rows) - len(self.model_list) if model_name is None else 0
            if rows and self._retained:
                _restore(rows, self._listing_sources(aliases, model_name, team_id, rows[:end]))
        return rows if model_name is not None else self._full_list(rows[:end], rows[end:], aliases)

    def _full_list(self, virtual: _Rows, concrete: _Rows, aliases: _Aliases) -> _Rows:
        order = {name: _Rows() for name in aliases}
        groups: _Rows = []
        for row in virtual:
            (order[key] if (key := str(row["model_name"])) in order else groups).append(row)
        if self._groups is None:
            self._groups = groups
        return [row for group in order.values() for row in group] + self._groups + concrete

    def get_model_names(self, team_id: str | None = None) -> list[str]:
        names: list[str] = []
        for row in self.get_model_list():
            if not (info := JSON_OBJECT.validate_python(row["model_info"])).get("team_id"):
                names.append(str(row["model_name"]))
            elif info["team_id"] == team_id and (public := info.get("team_public_model_name")):
                names.append(str(public))
        return names
