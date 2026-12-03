"""Fixed-destination, allowlisted bridge using Home Assistant authentication."""

import re
from urllib.parse import urlencode

from aiohttp import ClientError, web
from homeassistant.auth.models import User
from homeassistant.config_entries import ConfigEntryState
from homeassistant.core import HomeAssistant
from homeassistant.helpers.http import HomeAssistantView

from .client import Actor, BackendResponse, ResponseTooLarge
from .const import DOMAIN
from .coordinator import MailCoordinator

_ID = r"[a-zA-Z0-9_-]{1,200}"
_UUID = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"
_ROUTES = (
    (
        re.compile(
            rf"instances/{_UUID}/items/{_ID}/revisions/[1-9][0-9]{{0,18}}/(?:preview|pdf|ocr)"
        ),
        frozenset({"GET"}),
    ),
    (
        re.compile(rf"instances/{_UUID}/items/{_ID}(?:/(?:pdf|envelope|ocr))?"),
        frozenset({"GET"}),
    ),
    (re.compile(r"health|summary|system|sync"), frozenset({"GET"})),
    (re.compile(r"sync"), frozenset({"POST"})),
    (re.compile(r"items"), frozenset({"GET"})),
    (re.compile(rf"items/{_ID}(?:/(?:pdf|envelope|ocr|events))?"), frozenset({"GET"})),
    (re.compile(rf"operations/{_ID}"), frozenset({"GET"})),
    (re.compile(r"events"), frozenset({"GET"})),
)


def loaded_coordinator(hass: HomeAssistant) -> MailCoordinator | None:
    for entry in hass.config_entries.async_entries(DOMAIN):
        if entry.state is ConfigEntryState.LOADED:
            return entry.runtime_data
    return None


async def async_read_scan(
    hass: HomeAssistant, user: User, instance_id: str, item_id: str, revision: int
) -> tuple[str, ...]:
    """Read canonical OCR at one mailbox/item revision for a request's HA user."""
    pages, _ = await _read_scan(
        hass, user, instance_id, item_id, revision, document=False
    )
    return pages


async def async_read_scan_document(
    hass: HomeAssistant, user: User, instance_id: str, item_id: str, revision: int
) -> tuple[tuple[str, ...], bytes]:
    """Read the authorized original and available OCR from a single current scan."""
    return await _read_scan(hass, user, instance_id, item_id, revision, document=True)


async def _read_scan(
    hass: HomeAssistant,
    user: User,
    instance_id: str,
    item_id: str,
    revision: int,
    *,
    document: bool,
) -> tuple[tuple[str, ...], bytes]:
    if not user.is_active or not user.is_admin:
        raise web.HTTPForbidden
    if not re.fullmatch(_UUID, instance_id) or not re.fullmatch(_ID, item_id):
        raise web.HTTPNotFound
    if type(revision) is not int or not 0 < revision < 2**63:
        raise web.HTTPBadRequest
    coordinator = loaded_coordinator(hass)
    if coordinator is None:
        raise web.HTTPServiceUnavailable
    path = f"/v1/instances/{instance_id}/items/{item_id}"

    async def check_access() -> None:
        current = await hass.auth.async_get_user(user.id)
        if current is None or not current.is_admin or not current.is_active:
            raise web.HTTPForbidden
        if loaded_coordinator(hass) is not coordinator:
            raise web.HTTPServiceUnavailable

    async def read(endpoint: str) -> BackendResponse:
        await check_access()
        try:
            response = await coordinator.client.request(
                "GET", endpoint, actor=Actor(user_id=user.id, admin=True)
            )
        except (ClientError, TimeoutError, ResponseTooLarge) as err:
            raise web.HTTPBadGateway from err
        await check_access()
        if response.status == 404:
            raise web.HTTPNotFound
        if response.status == 409:
            raise web.HTTPConflict
        if response.status != 200:
            raise web.HTTPBadGateway
        return response

    async def check_revision() -> bool:
        try:
            item = (await read(path)).json()
        except ValueError as err:
            raise web.HTTPBadGateway from err
        if not isinstance(item, dict) or item.get("id") != item_id:
            raise web.HTTPBadGateway
        available = item.get("has_ocr") is True
        if (
            item.get("revision") != revision
            or item.get("scan_status") != "completed"
            or item.get("has_pdf") is not True
            or (not document and not available)
        ):
            raise web.HTTPConflict
        return available

    pages: tuple[str, ...] = ()
    document_path = f"{path}/revisions/{revision}" if document else path
    if await check_revision():
        try:
            pages = (await read(document_path + "/ocr")).ocr_pages()
        except ValueError as err:
            raise web.HTTPBadGateway from err
    pdf = (await read(document_path + "/pdf")).body if document else b""
    if document and not pdf.startswith(b"%PDF-"):
        raise web.HTTPBadGateway
    await check_revision()
    return pages, pdf


class MailView(HomeAssistantView):
    """Never accept an upstream origin, token, or arbitrary path from a caller."""

    url = "/api/ha_mail/v1/{path:.*}"
    name = "api:ha_mail:v1"
    requires_auth = True

    def __init__(self, hass: HomeAssistant) -> None:
        self._hass = hass

    async def _proxy(self, request: web.Request, path: str) -> web.Response:
        route = next(
            (
                route
                for route in _ROUTES
                if route[0].fullmatch(path) and request.method in route[1]
            ),
            None,
        )
        if route is None:
            raise web.HTTPNotFound
        user = request["hass_user"]
        needs_admin = request.method != "GET" or path not in {
            "health",
            "summary",
            "sync",
        }

        def check_user() -> None:
            if not user.is_active or (needs_admin and not user.is_admin):
                raise web.HTTPForbidden

        check_user()
        allowed = (
            {"query", "status", "archived", "unread", "limit", "page_token"}
            if path == "items"
            else {"after"}
            if path == "events" or path.endswith("/events")
            else set()
        )
        if len(request.query_string) > 4096 or request.query.keys() - allowed:
            raise web.HTTPBadRequest
        coordinator = loaded_coordinator(self._hass)
        if coordinator is None:
            raise web.HTTPServiceUnavailable
        payload = bytearray()
        async for chunk in request.content.iter_chunked(4096):
            payload.extend(chunk)
            if len(payload) > 16 * 1024:
                raise web.HTTPRequestEntityTooLarge(
                    max_size=16 * 1024, actual_size=len(payload)
                )
        backend_path = "/health" if path == "health" else f"/v1/{path}"
        if request.query:
            backend_path += "?" + urlencode(list(request.query.items()))

        async def check_access() -> None:
            check_user()
            if needs_admin:
                current = await self._hass.auth.async_get_user(user.id)
                if current is None or not current.is_admin or not current.is_active:
                    raise web.HTTPForbidden
            if loaded_coordinator(self._hass) is not coordinator:
                raise web.HTTPServiceUnavailable

        await check_access()
        try:
            response = await coordinator.client.request(
                request.method,
                backend_path,
                body=bytes(payload) if payload else None,
                actor=Actor(user_id=user.id, admin=user.is_admin),
            )
        except (ClientError, TimeoutError, ResponseTooLarge) as err:
            raise web.HTTPBadGateway from err
        await check_access()
        return web.Response(
            body=response.body,
            status=response.status,
            headers={
                **response.headers,
                "Cache-Control": "no-store",
                "X-Content-Type-Options": "nosniff",
            },
        )

    async def get(self, request: web.Request, path: str) -> web.Response:
        """Read an allowlisted resource."""
        return await self._proxy(request, path)

    async def post(self, request: web.Request, path: str) -> web.Response:
        """Schedule GET-only synchronization for an administrator."""
        return await self._proxy(request, path)
