"""Home Assistant adapter for Mail."""

from homeassistant.config_entries import ConfigEntry
from homeassistant.const import Platform
from homeassistant.core import HomeAssistant
from homeassistant.exceptions import ConfigEntryNotReady
from homeassistant.helpers import config_validation as cv
from homeassistant.helpers.aiohttp_client import async_get_clientsession
from homeassistant.helpers.typing import ConfigType

from ._app_kit.repairs import async_check_startup_version
from .client import MailClient
from .const import CONF_BACKEND_URL, CONF_TOKEN, DOMAIN
from .coordinator import MailCoordinator
from .http import MailView
from .repairs import VERSION_REPAIR, VersionChecks

PLATFORMS = [Platform.SENSOR, Platform.BINARY_SENSOR]
CONFIG_SCHEMA = cv.config_entry_only_config_schema(DOMAIN)
type MailConfigEntry = ConfigEntry[MailCoordinator]


async def async_setup(hass: HomeAssistant, config: ConfigType) -> bool:
    """Resolve the loaded entry on each request; never retain an unloaded client."""
    hass.http.register_view(MailView(hass))
    return True


async def async_setup_entry(hass: HomeAssistant, entry: MailConfigEntry) -> bool:
    """Attach one polling coordinator to this entry's lifecycle."""
    client = MailClient(
        async_get_clientsession(hass),
        entry.data[CONF_BACKEND_URL],
        entry.data[CONF_TOKEN],
    )
    coordinator = MailCoordinator(hass, entry, client)
    try:
        await coordinator.async_config_entry_first_refresh()
    except ConfigEntryNotReady:
        await async_check_startup_version(hass, entry, VERSION_REPAIR)
        raise
    entry.runtime_data = coordinator
    # Routing and new-mail notifications also run if all count entities are disabled.
    entry.async_on_unload(coordinator.async_add_listener(lambda: None))
    VersionChecks(hass, entry).async_start()
    await hass.config_entries.async_forward_entry_setups(entry, PLATFORMS)
    return True


async def async_unload_entry(hass: HomeAssistant, entry: MailConfigEntry) -> bool:
    """Release entities and their entry-owned polling without closing HA's session."""
    return await hass.config_entries.async_unload_platforms(entry, PLATFORMS)
