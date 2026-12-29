import inspect
import json
from collections.abc import Callable, Generator, Mapping, Sequence
from contextlib import contextmanager
from typing import Final, TypeAlias

from pydantic import BaseModel, JsonValue, TypeAdapter
from pydantic_core import to_json

from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._native import NativeRouterCatalog
from betterlite._router import settings
from betterlite._router.calls import native_errors
from betterlite.types.router import CatalogRow, Deployment, RouterModelGroupAliasItem

_Rows: TypeAlias = list[dict[str, JsonValue]]
_Catalog: TypeAlias = tuple[list[CatalogRow], set[str], dict[str, JsonValue]]
_Aliases: TypeAlias = dict[str, str | RouterModelGroupAliasItem]
_ROWS: Final[TypeAdapter[_Rows]] = TypeAdapter(_Rows)
_CATALOG: Final[TypeAdapter[_Catalog]] = TypeAdapter(_Catalog)
DEPLOYMENT: Final[TypeAdapter[Deployment | None]] = TypeAdapter(Deployment | None)


class AliasSettings(BaseModel):
    model_group_alias: _Aliases | None = None


class RouterDeployments:
    model_list: list[CatalogRow]
    _catalog: NativeRouterCatalog
    _publish: Callable[[str], str]
    _snapshot: Callable[[], str]
    _groups: _Rows | None = None

    @contextmanager
    def _change(self, *, replace: bool = False) -> Generator[NativeRouterCatalog, None, None]:
        with native_errors():
            before = self._catalog.attributes()
            yield self._catalog
            after = self._catalog.attributes()
            self.model_list, self.model_names, _ = _CATALOG.validate_json(after)
            if after != before or replace:
                self._groups = None

    def set_model_list(self, model_list: Sequence[Mapping[str, CallValue]]) -> None:
        text = settings.settings_text(inspect.Signature(), model_list=model_list)
        with self._change(replace=True) as catalog:
            catalog.set_model_list(json.dumps(JSON_OBJECT.validate_json(text)["model_list"]))
        self.get_model_list()

    def add_deployment(self, deployment: Deployment) -> Deployment | None:
        with self._change() as catalog:
            answer = catalog.add_deployment(deployment.model_dump_json(exclude_none=True))
            return DEPLOYMENT.validate_json(answer)

    def upsert_deployment(self, deployment: Deployment) -> Deployment | None:
        with self._change() as catalog:
            answer = catalog.upsert_deployment(deployment.model_dump_json(exclude_none=True))
            return DEPLOYMENT.validate_json(answer)

    def _sync_aliases(self) -> _Aliases:
        aliases = AliasSettings.model_validate(self, from_attributes=True).model_group_alias
        if JSON_OBJECT.validate_json(self._snapshot())["model_group_alias"] != aliases:
            self._publish(to_json((("model_group_alias", aliases),)).decode())
        return _Aliases() if aliases is None else aliases

    def get_model_list(
        self, model_name: str | None = None, team_id: str | None = None,
    ) -> _Rows:
        with native_errors():
            aliases = self._sync_aliases()
            data = self._catalog.model_list(json.dumps(model_name), json.dumps(team_id))
            rows = _ROWS.validate_json(data)
        if model_name is not None:
            return rows
        order = {name: _Rows() for name in aliases}
        groups: _Rows = []
        end = len(rows) - len(self.model_list)
        for row in rows[:end]:
            (order[key] if (key := str(row["model_name"])) in order else groups).append(row)
        if self._groups is None:
            self._groups = groups
        return [row for group in order.values() for row in group] + self._groups + rows[end:]

    def get_model_names(self, team_id: str | None = None) -> list[str]:
        names: list[str] = []
        for row in self.get_model_list():
            if not (info := JSON_OBJECT.validate_python(row["model_info"])).get("team_id"):
                names.append(str(row["model_name"]))
            elif info["team_id"] == team_id and (public := info.get("team_public_model_name")):
                names.append(str(public))
        return names
