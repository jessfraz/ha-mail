"""Deliver completed scans from Mail’s durable queue to Utilities."""

import asyncio
import importlib
import json
import re
from typing import Protocol, cast
from uuid import UUID

from aiohttp import ClientError
from homeassistant.config_entries import ConfigEntry, ConfigEntryState
from homeassistant.core import HomeAssistant

from .client import Actor, MailClient

_DECISIONS = frozenset({"not_bill", "pending", "imported", "duplicate", "archived"})


class _Utilities(Protocol):
    def is_automatic_mail_candidate(self, sender: str, summary: str | None) -> bool: ...

    async def async_route_automatic_mail_scan(
        self,
        hass: HomeAssistant,
        instance_id: str,
        item_id: str,
        revision: int,
        pages: tuple[str, ...],
        pdf: bytes,
    ) -> str: ...


class UtilityReviews:
    """A single entry-owned worker. Transient failures retain their revision."""

    def __init__(
        self, hass: HomeAssistant, entry: ConfigEntry, client: MailClient
    ) -> None:
        self.hass = hass
        self.entry = entry
        self.client = client
        self.task: asyncio.Task[None] | None = None

    def schedule(self) -> None:
        """Keep document reads and a slow Utilities service off the status poll."""
        if self.entry.state is not ConfigEntryState.LOADED or (
            self.task and not self.task.done()
        ):
            return
        self.task = self.entry.async_create_background_task(
            self.hass, self._drain(), "Route completed Mail scans"
        )

    async def _drain(self) -> None:
        try:
            module = await self.hass.async_add_executor_job(
                importlib.import_module, "custom_components.utilities.mail_review"
            )
        except ImportError:
            return
        if not callable(
            getattr(module, "async_route_automatic_mail_scan", None)
        ) or not callable(getattr(module, "is_automatic_mail_candidate", None)):
            return
        actor = Actor(system_actor="ha:integration")
        try:
            response = await self.client.request(
                "GET", "/v1/integration/utility-reviews", actor=actor
            )
            if response.status != 200:
                return
            queue = response.json()
            if (
                not isinstance(queue, dict)
                or not isinstance(queue.get("items"), list)
                or not queue["items"]
            ):
                return
            instance = queue.get("instance_id")
            if not isinstance(instance, str) or str(UUID(instance)) != instance:
                return
            for item in queue["items"]:
                if self.entry.state is not ConfigEntryState.LOADED:
                    return
                await self._deliver(cast(_Utilities, module), actor, instance, item)
        except ClientError, TimeoutError, ValueError:
            # No checkpoint was lost. The next poll will retry after reconnect.
            return

    async def _deliver(
        self, utilities: _Utilities, actor: Actor, instance: str, item: object
    ) -> None:
        if not isinstance(item, dict):
            return
        item_id, revision = item.get("item_id"), item.get("revision")
        sender, summary = item.get("sender"), item.get("summary")
        if (
            not isinstance(item_id, str)
            or not re.fullmatch(r"[A-Za-z0-9_-]{1,200}", item_id)
            or type(revision) is not int
            or not 0 < revision < 2**63
            or not isinstance(sender, str)
            or not (summary is None or isinstance(summary, str))
        ):
            return
        path = f"/v1/integration/utility-reviews/{instance}/{item_id}/{revision}"
        decision = "not_bill"
        try:
            if utilities.is_automatic_mail_candidate(sender, summary):
                ocr = await self.client.request("GET", path + "/ocr", actor=actor)
                if ocr.status != 200:
                    raise ValueError("OCR unavailable")
                pages = ocr.ocr_pages()
                pdf = await self.client.request("GET", path + "/pdf", actor=actor)
                if pdf.status != 200 or not pdf.body.startswith(b"%PDF-"):
                    raise ValueError("PDF unavailable")
                if self.entry.state is not ConfigEntryState.LOADED:
                    return
                decision = await utilities.async_route_automatic_mail_scan(
                    self.hass, instance, item_id, revision, pages, pdf.body
                )
                if decision not in _DECISIONS:
                    decision = "retry"
        except Exception:
            # The optional companion may be offline, incompatible or unloading.
            # Its exception text may include a private scan.
            decision = "retry"
        if self.entry.state is ConfigEntryState.LOADED:
            await self.client.request(
                "POST", path, body=json.dumps(decision).encode(), actor=actor
            )
