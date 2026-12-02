"""Bounded HTTP transport to the configured Mail service."""

import json
from dataclasses import dataclass
from typing import Literal
from urllib.parse import urlsplit

from aiohttp import ClientSession, ClientTimeout

from .const import MAX_DOCUMENT_BYTES, MAX_RESPONSE_BYTES, REQUEST_TIMEOUT_SECONDS


class InvalidBackendURL(ValueError):
    """The backend must be an HTTP origin without embedded credentials."""


class ResponseTooLarge(ValueError):
    """The service exceeded the adapter response limit."""


@dataclass(frozen=True, slots=True)
class Actor:
    """Identity resolved by Home Assistant, never by a request payload."""

    user_id: str | None = None
    name: str = "Home Assistant automation"
    admin: bool = False
    system_actor: Literal["ha:automation", "ha:integration"] = "ha:automation"
    owner: bool = False

    def headers(self) -> dict[str, str]:
        """Carry either an authenticated user or explicit system attribution."""
        if self.user_id is None:
            return {"X-Mail-System-Actor": self.system_actor}
        result = {"X-Mail-User-Id": self.user_id}
        if self.admin:
            result["X-Mail-User-Is-Admin"] = "1"
        return result


def normalize_backend_url(value: str) -> str:
    """Accept one explicit origin; requests never select a destination."""
    try:
        parsed = urlsplit(value)
        port = parsed.port
    except ValueError as err:
        raise InvalidBackendURL from err
    if (
        parsed.scheme not in {"http", "https"}
        or not parsed.hostname
        or parsed.username is not None
        or parsed.password is not None
        or parsed.path not in {"", "/"}
        or parsed.query
        or parsed.fragment
        or any(character.isspace() for character in value)
        or "\\" in value
        or port == 0
    ):
        raise InvalidBackendURL
    return value.rstrip("/")


@dataclass(frozen=True, slots=True)
class BackendResponse:
    """The status, payload, and public protocol headers from the service."""

    status: int
    body: bytes
    headers: dict[str, str]

    def json(self) -> object:
        """Decode an upstream JSON document."""
        return json.loads(self.body)

    def ocr_pages(self) -> tuple[str, ...]:
        """Return canonical OCR without accepting a malformed page list."""
        data = self.json()
        pages = data.get("pages") if isinstance(data, dict) else None
        if not isinstance(pages, list) or not all(
            isinstance(page, str) for page in pages
        ):
            raise ValueError("Invalid OCR response")
        return tuple(pages)


class MailClient:
    """Forward only requests constructed by the adapter."""

    def __init__(self, session: ClientSession, backend_url: str, token: str) -> None:
        self._session = session
        self._backend_url = normalize_backend_url(backend_url)
        self._token = token

    async def request(
        self,
        method: str,
        path: str,
        *,
        body: bytes | None = None,
        actor: Actor | None = None,
        headers: dict[str, str] | None = None,
    ) -> BackendResponse:
        """Contact a fixed backend without following redirects or leaking auth."""
        upstream_headers = {
            "Authorization": f"Bearer {self._token}",
            "Accept": "application/json",
        }
        if body:
            upstream_headers["Content-Type"] = "application/json"
        if headers:
            upstream_headers.update(
                (key, value)
                for key, value in headers.items()
                if key in {"If-Match", "If-None-Match", "Idempotency-Key"}
            )
        if actor is not None:
            upstream_headers.update(actor.headers())

        async with self._session.request(
            method,
            f"{self._backend_url}{path}",
            data=body,
            headers=upstream_headers,
            allow_redirects=False,
            timeout=ClientTimeout(total=REQUEST_TIMEOUT_SECONDS),
        ) as response:
            response_limit = (
                MAX_DOCUMENT_BYTES
                if method == "GET"
                and (path.endswith("/pdf") or path.endswith("/envelope"))
                else MAX_RESPONSE_BYTES
            )
            payload = bytearray()
            async for chunk in response.content.iter_chunked(16 * 1024):
                payload.extend(chunk)
                if len(payload) > response_limit:
                    raise ResponseTooLarge
            public_headers = {
                header: response.headers[header]
                for header in ("Content-Type", "ETag", "Retry-After", "Cache-Control")
                if header in response.headers
            }
            return BackendResponse(response.status, bytes(payload), public_headers)
