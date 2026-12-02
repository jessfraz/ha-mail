# Mail

A physical mailbox for Home Assistant, backed by Stable.

Mail shows first-page previews, envelopes, original PDFs, OCR, summaries, and
storage deadlines. It keeps
a local SQLite record and polls Stable for changes. Forwarding, shredding,
deposits, and scan requests stay in Stable.

## Install

Add this repository to the Home Assistant app store, install Mail, and set the
Stable API key in the app options. Open the dashboard and choose the location
for this deployment. A shared Stable credential is fine; each database is
bound to one location and environment.

Sync starts automatically once the key and location are ready, then repeats
every five minutes. Change `poll_seconds` in the app options to use another
interval. While an active scan is processing, Mail also checks up to 12 pending
items after 15 seconds. If scans keep processing, those checks back off toward
the regular interval. Both paths honor provider rate limits and continue when
the dashboard is closed.

Install the companion integration from this repository through Marketplace or
HACS, then add **Mail** in Devices & services. Supervisor discovery pairs it
without copying tokens. The integration exposes counts and sync health, not
mail contents. Choose which count entities to expose to Assist.

Location selection is permanent for a database. To move to another mailbox,
create a fresh deployment. Do not reuse another location's database.

## Review a scan in Property

With both companions installed, open a completed scan in the Home Assistant
Mail dashboard and select **Review in Property**. Mail suggests review when a
Los Angeles County tax collector sends a scan summarized as a supplemental tax bill.
Property checks the source against the bound parcel and previews any change.
The link identifies one item in one mailbox and requires administrator access.
Mail opens the registered app in the current Home Assistant tab. Browser Back
returns to the scan. The original review panel is available without a registered
app destination.
A companion can call `custom_components.ha_mail.http.async_read_scan(hass, user,
instance_id, item_id, revision)` with the authenticated Home Assistant user
to re-read the ordered OCR pages. The call checks the selected revision and
mailbox before and after the provider read. Consumers that retain source
evidence should also compare a digest of the pages when reopening a scan.

Completed scans show a small first-page image. Mail warms recent thumbnails in
the background and keeps them locally for up to 30 days, subject to capacity.
The original PDF and OCR remain available in the item details and are fetched
when requested.

## Review a paper bill in Utilities

With Utilities installed, Mail checks newly completed or updated scans in the
background. Earlier scans remain available for manual review.
Utilities recognizes likely bills by sender or summary before Mail fetches the
original and OCR. Utilities checks the actual document and records its review
decision. A service interruption leaves the revision queued for another try.
An administrator can also open a completed scan and select **Review in
Utilities**, including a scan with only a PDF.

## CLI

```sh
ha-mail --help
ha-mail health
ha-mail items list --unread
ha-mail items get ITEM_ID
ha-mail items pdf ITEM_ID --output mail-scan.pdf
ha-mail sync request --idempotency-key REQUEST_ID
```

Native access uses `MAIL_API_URL` and `MAIL_API_TOKEN`. Use
`--transport home-assistant` with `HOME_ASSISTANT_URL` and
`HOME_ASSISTANT_TOKEN` for the HA
bridge. There is no credential or property fallback. PDF files are written
owner-only and never overwrite an existing file.

The CLI is also available as `nix run github:jessfraz/ha-mail#ha-mail`.

## Run locally

```sh
nix develop
export MAIL_STABLE_KEY=...
export MAIL_API_TOKEN=... # at least 32 printable characters
cargo run --bin mail
```

The native listener binds to loopback by default. `MAIL_ENVIRONMENT=sandbox`
uses Stable's separate sandbox. Never use production mail as test fixtures.

Run `uv run --frozen python scripts/build-integration` before the Home Assistant
tests. Add `--output dist` to build the Marketplace ZIP from indexed source.
Rust owns storage and API types. API docs are served at `/openapi.json`.

## Backups

The app uses cold native HA backups. Preserve `credentials.json` and
`mail.sqlite3`. A restored database retains its location binding, records, and
sync checkpoints. Stable is still the authority for physical handling and
provider state.

First-page thumbnails stay in a private, disposable cache next to the
database. Home Assistant backs up neither the thumbnails nor the cache
directory. Disk entries expire after 30 days and are capped at 512 files and
64 MiB. Up to 32 entries also stay in memory for ten minutes. The app prunes
expired files on startup and while it runs. After a
successful sync, it generates thumbnails for recent completed scans one at a
time when the worker is idle. Original PDFs and OCR never enter this cache.
