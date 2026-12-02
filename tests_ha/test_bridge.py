"""Assertions cross the actual Core HTTP bridge and Rust service."""

import json
from unittest.mock import patch

import pytest
from aiohttp import web
from homeassistant.auth.models import User
from homeassistant.core import HomeAssistant
from homeassistant.helpers import issue_registry as ir
from pytest_homeassistant.common import MockConfigEntry
from pytest_homeassistant.typing import ClientSessionGenerator

from custom_components.ha_mail._app_kit.version import LOADED_VERSION
from custom_components.ha_mail.client import Actor, BackendResponse
from custom_components.ha_mail.const import DOMAIN
from custom_components.ha_mail.http import async_read_scan, async_read_scan_document
from custom_components.ha_mail.repairs import VERSION_REPAIR


async def test_real_backend_version_matches_loaded_companion(
    hass: HomeAssistant, entry: MockConfigEntry
) -> None:
    assert str(await VERSION_REPAIR.probe(hass, entry)) == LOADED_VERSION
    assert (
        ir.async_get(hass).async_get_issue(DOMAIN, f"{entry.entry_id}_version_mismatch")
        is None
    )


async def test_admin_can_read_mail_through_real_bridge(
    hass: HomeAssistant,
    hass_client: ClientSessionGenerator,
    entry: MockConfigEntry,
) -> None:
    client = await hass_client()
    response = await client.get("/api/ha_mail/v1/items/mail-a")
    assert response.status == 200
    item = await response.json()
    assert item["sender"] == "Example Sender"
    assert item["scan_status"] == "completed"
    assert response.headers["Cache-Control"] == "no-store"
    assert (
        await client.get("/api/ha_mail/v1/items?url=https://example.com")
    ).status == 400
    assert (await client.get("/api/ha_mail/v1/locations")).status == 404
    assert (
        await client.post("/api/ha_mail/v1/items/mail-a/shred", json={})
    ).status == 404


async def test_review_links_are_scoped_to_the_bound_mailbox(
    hass_client: ClientSessionGenerator, entry: MockConfigEntry
) -> None:
    client = await hass_client()
    system = await (await client.get("/api/ha_mail/v1/system")).json()
    instance = system["binding"]["instance_id"]
    path = "/api/ha_mail/v1/instances/{}/items/mail-a"
    response = await client.get(path.format(instance))
    assert response.status == 200
    assert (await response.json())["id"] == "mail-a"
    for suffix in ["", "/ocr", "/pdf", "/envelope", "/revisions/1/preview"]:
        wrong = path.format("00000000-0000-4000-8000-000000000000") + suffix
        assert (await client.get(wrong)).status == 404


async def test_nonadmin_cannot_forge_admin_claims_or_read_contents(
    hass_client: ClientSessionGenerator,
    hass_user_token: str,
    entry: MockConfigEntry,
) -> None:
    client = await hass_client(hass_user_token)
    headers = {"X-Mail-User-Is-Admin": "1", "X-Mail-User-Id": "forged"}
    assert (
        await client.get("/api/ha_mail/v1/items/mail-a", headers=headers)
    ).status == 403
    assert (
        await client.get("/api/ha_mail/v1/items/mail-a/pdf", headers=headers)
    ).status == 403
    assert (
        await client.post("/api/ha_mail/v1/sync", json={"idempotency_key": "forged"})
    ).status == 403
    assert (
        await client.get(
            "/api/ha_mail/v1/instances/00000000-0000-4000-8000-000000000000/items/mail-a/pdf",
            headers=headers,
        )
    ).status == 403
    assert (
        await client.get(
            "/api/ha_mail/v1/instances/00000000-0000-4000-8000-000000000000/items/mail-a/revisions/1/preview"
        )
    ).status == 403
    assert (
        await client.get("/api/ha_mail/v1/integration/utility-reviews")
    ).status == 404
    response = await client.get("/api/ha_mail/v1/summary")
    assert response.status == 200
    assert (await response.json())["ready_scans"] == 1


async def test_anonymous_and_unloaded_entry_cannot_reach_backend(
    hass: HomeAssistant,
    hass_client: ClientSessionGenerator,
    entry: MockConfigEntry,
) -> None:
    anonymous = await hass_client(None)
    assert (await anonymous.get("/api/ha_mail/v1/summary")).status == 401
    assert await hass.config_entries.async_unload(entry.entry_id)
    client = await hass_client()
    assert (await client.get("/api/ha_mail/v1/summary")).status == 503


async def test_entities_and_diagnostics_do_not_contain_mail_contents(
    hass: HomeAssistant,
    entry: MockConfigEntry,
) -> None:
    from custom_components.ha_mail.diagnostics import async_get_config_entry_diagnostics

    states = [
        state
        for state in hass.states.async_all()
        if state.entity_id.startswith(("sensor.mail_", "binary_sensor.mail_"))
    ]
    assert len(states) == 6
    for state in states:
        assert "Example Sender" not in str(state.as_dict())
        assert "Example summary" not in str(state.as_dict())
        assert "location-a" not in str(state.as_dict())
    report = await async_get_config_entry_diagnostics(hass, entry)
    assert report == {
        "loaded": True,
        "last_update_success": True,
        "initial_sync_complete": True,
        "sync_problem": False,
    }


@pytest.mark.parametrize("document", [True, False])
@pytest.mark.parametrize("interruption", ["none", "unload", "deactivate", "replace"])
async def test_canonical_scan_requires_live_admin_and_coordinator(
    hass: HomeAssistant,
    hass_client: ClientSessionGenerator,
    hass_admin_user: User,
    hass_user: User,
    entry: MockConfigEntry,
    interruption: str,
    document: bool,
) -> None:
    client = await hass_client()
    system = await (await client.get("/api/ha_mail/v1/system")).json()
    instance = system["binding"]["instance_id"]
    item = await (await client.get("/api/ha_mail/v1/items/mail-a")).json()
    revision = item["revision"]
    with pytest.raises(web.HTTPForbidden):
        await async_read_scan(hass, hass_user, instance, "mail-a", revision)
    with pytest.raises(web.HTTPConflict):
        await async_read_scan(hass, hass_admin_user, instance, "mail-a", revision + 1)
    backend = entry.runtime_data.client
    request = backend.request
    ocr_requested = False

    async def read(method: str, path: str, *, actor: Actor) -> BackendResponse:
        nonlocal ocr_requested
        if path.endswith("/pdf"):
            return BackendResponse(
                200, b"%PDF-1.4\n", {"Content-Type": "application/pdf"}
            )
        if not path.endswith("/ocr"):
            response = await request(method, path, actor=actor)
            if ocr_requested and interruption == "replace":
                replaced = {**item, "revision": revision + 1}
                return BackendResponse(200, json.dumps(replaced).encode(), {})
            return response
        ocr_requested = True
        assert actor.user_id == hass_admin_user.id and actor.admin
        if interruption == "unload":
            assert await hass.config_entries.async_unload(entry.entry_id)
        elif interruption == "deactivate":
            await hass.auth.async_deactivate_user(hass_admin_user)
        return BackendResponse(200, b'{"pages":["first","second"]}', {})

    with patch.object(backend, "request", side_effect=read):
        reader = async_read_scan_document if document else async_read_scan
        scan = reader(hass, hass_admin_user, instance, "mail-a", revision)
        if interruption == "none":
            assert await scan == (
                (("first", "second"), b"%PDF-1.4\n")
                if document
                else ("first", "second")
            )
        elif interruption == "unload":
            with pytest.raises(web.HTTPServiceUnavailable):
                await scan
        elif interruption == "deactivate":
            with pytest.raises(web.HTTPForbidden):
                await scan
        else:
            with pytest.raises(web.HTTPConflict):
                await scan


async def test_unattended_scan_routes_one_revision_without_an_admin_or_open_ui(
    hass: HomeAssistant, entry: MockConfigEntry, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Exercise the real SQLite queue, HA worker and durable acknowledgment."""
    import asyncio
    import sys
    from types import ModuleType

    owner = entry.runtime_data
    client = owner.client
    original = client.request
    deliveries: list[tuple[tuple[str, ...], bytes]] = []
    requested: list[str] = []
    gate = asyncio.Event()

    async def route_scan(
        target: HomeAssistant,
        instance: str,
        item: str,
        revision: int,
        pages: tuple[str, ...],
        pdf: bytes,
    ) -> str:
        assert target is hass and instance and item == "mail-a" and revision == 1
        deliveries.append((pages, pdf))
        return "pending"

    module = ModuleType("custom_components.utilities.mail_review")
    monkeypatch.setattr(
        module,
        "is_automatic_mail_candidate",
        lambda sender, summary: True,
        raising=False,
    )
    monkeypatch.setattr(
        module, "async_route_automatic_mail_scan", route_scan, raising=False
    )
    monkeypatch.setitem(sys.modules, module.__name__, module)

    async def transport(
        method: str, path: str, *, actor: Actor, body: bytes | None = None
    ) -> BackendResponse:
        assert (
            actor.user_id is None
            and not actor.admin
            and actor.system_actor == "ha:integration"
        )
        if path.endswith("/ocr"):
            requested.append("ocr")
            await gate.wait()
            return BackendResponse(
                200, b'{"pages":["Synthetic billing statement"]}', {}
            )
        if path.endswith("/pdf"):
            requested.append("pdf")
            return BackendResponse(200, b"%PDF-1.4\n", {})
        return await original(method, path, body=body, actor=actor)

    with patch.object(client, "request", side_effect=transport):
        worker = owner.utility_reviews
        worker.schedule()
        task = worker.task
        assert task is not None
        worker.schedule()
        assert task is worker.task
        gate.set()
        await task
        assert deliveries == [(("Synthetic billing statement",), b"%PDF-1.4\n")]
        worker.schedule()
        assert worker.task is not None
        await worker.task
        assert requested == ["ocr", "pdf"]
