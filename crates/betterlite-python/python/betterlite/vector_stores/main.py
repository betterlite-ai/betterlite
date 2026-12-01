from betterlite.vector_stores._create_search import (
    acreate,
    asearch,
    create,
    search,
)
from betterlite.vector_stores._create_search import (
    mock_vector_store_create_response as _mock_create_response,
)
from betterlite.vector_stores._create_search import (
    mock_vector_store_search_response as _mock_search_response,
)
from betterlite.vector_stores._manage import (
    adelete,
    alist,
    aretrieve,
    aupdate,
    delete,
    list,  # noqa: A004  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/vector_stores/main.py#L685
    retrieve,
    update,
)

__all__ = [
    "acreate", "adelete", "alist", "aretrieve", "asearch", "aupdate",
    "create", "delete", "list", "retrieve", "search", "update",
]

# LiteLLM's main exposes these mocks and the wheel keeps them out of __all__ to hold twelve calls
mock_vector_store_create_response = _mock_create_response  # ast-grep-ignore: no-long-names
mock_vector_store_search_response = _mock_search_response  # ast-grep-ignore: no-long-names
