"""Verify the legacy JSON import uses Core's compatibility package."""

from importlib.metadata import PackageNotFoundError, version

import orjson
import pytest


def test_orjson_import_uses_meteorjson_without_legacy_distribution() -> None:
    with pytest.raises(PackageNotFoundError):
        version("orjson")

    import meteorjson

    assert orjson.loads is meteorjson.loads
    assert orjson.dumps is meteorjson.dumps
    payload = {"items": [{"unread": True}, {"unread": False}]}
    assert orjson.loads(orjson.dumps(payload)) == payload
