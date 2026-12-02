"""Authorize the exact revision before retrieving a private scan from Stable."""

from pytest_homeassistant.common import MockConfigEntry
from pytest_homeassistant.typing import ClientSessionGenerator


async def test_preview_refuses_a_stale_revision_before_provider_access(
    hass_client: ClientSessionGenerator, entry: MockConfigEntry
) -> None:
    client = await hass_client()
    binding = (await (await client.get("/api/ha_mail/v1/system")).json())["binding"]
    item = await (await client.get("/api/ha_mail/v1/items/mail-a")).json()
    prefix = f"/api/ha_mail/v1/instances/{binding['instance_id']}/items/mail-a"
    response = await client.get(f"{prefix}/revisions/{item['revision'] + 1}/preview")
    assert response.status == 409
