"""Exercise the real dashboard through native and prefixed ingress listeners."""

from __future__ import annotations

import base64
import hashlib
import http.client
import json
import os
import re
import sys
import threading
import time
from collections.abc import Generator
from contextlib import contextmanager
from datetime import UTC, datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import NotRequired, TypedDict, Unpack
from urllib.parse import urlsplit

from playwright.sync_api import (
    Browser,
    BrowserContext,
    CDPSession,
    Frame,
    Page,
    Route,
    ViewportSize,
    expect,
    sync_playwright,
)


@contextmanager
def test_browser() -> Generator[Browser]:
    """Use existing Chrome for local checks and the runner's Chrome in CI."""
    endpoint = os.environ.get("MAIL_CHROME_CDP")
    if endpoint:
        # Hidden pages appear as Chrome targets of type "other".
        os.environ["PW_CHROMIUM_ATTACH_TO_OTHER"] = "1"
    try:
        with sync_playwright() as playwright:
            if endpoint:
                yield playwright.chromium.connect_over_cdp(endpoint, no_defaults=True)
            else:
                with playwright.chromium.launch(channel="chrome") as browser:
                    yield browser
    finally:
        if endpoint:
            os.environ.pop("PW_CHROMIUM_ATTACH_TO_OTHER", None)


class ContextOptions(TypedDict):
    viewport: NotRequired[ViewportSize]
    is_mobile: NotRequired[bool]
    has_touch: NotRequired[bool]
    timezone_id: NotRequired[str]
    locale: NotRequired[str]


_context_ids: dict[BrowserContext, tuple[CDPSession, str]] = {}
_hidden_targets: dict[BrowserContext, list[str]] = {}


@contextmanager
def test_context(
    browser: Browser, **options: Unpack[ContextOptions]
) -> Generator[BrowserContext]:
    if not os.environ.get("MAIL_CHROME_CDP"):
        with browser.new_context(**options) as context:
            yield context
        return

    control = browser.new_browser_cdp_session()
    targets: list[str] = []
    try:
        previous = set(control.send("Target.getBrowserContexts")["browserContextIds"])
        with browser.new_context(**options) as context:
            current = set(
                control.send("Target.getBrowserContexts")["browserContextIds"]
            )
            created = current - previous
            assert len(created) == 1
            _context_ids[context] = (control, created.pop())
            _hidden_targets[context] = targets
            try:
                yield context
            finally:
                _context_ids.pop(context)
                _hidden_targets.pop(context)
    finally:
        try:
            live_targets = {
                info["targetId"]
                for info in control.send("Target.getTargets")["targetInfos"]
            }
            for target in set(targets) & live_targets:
                control.send("Target.closeTarget", {"targetId": target})
            for _ in range(50):
                live_targets = {
                    info["targetId"]
                    for info in control.send("Target.getTargets")["targetInfos"]
                }
                if not set(targets) & live_targets:
                    break
                time.sleep(0.1)
            else:
                raise AssertionError("A task-owned Chrome target remained open")
        finally:
            control.detach()


def new_page(context: BrowserContext) -> Page:
    if not os.environ.get("MAIL_CHROME_CDP"):
        return context.new_page()
    control, context_id = _context_ids[context]
    with context.expect_page() as opened:
        result = control.send(
            "Target.createTarget",
            {
                "url": "about:blank",
                "browserContextId": context_id,
                "hidden": True,
                "background": True,
            },
        )
        _hidden_targets[context].append(result["targetId"])
    return opened.value


def card_hover(page: Page) -> None:
    """The whole card opens mail, while the title remains a text action."""
    title = page.locator(".mail-card .item-open").first
    title.hover()
    expect(title).to_have_css("background-color", "rgba(0, 0, 0, 0)")
    expect(title).to_have_css("background-image", "none")
    expect(title).to_have_css("text-decoration-line", "underline")
    page.mouse.move(0, 0)


def original_pdf() -> bytes:
    """A real three-page vector PDF, with separately identifiable pages."""
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [4 0 R 6 0 R 8 0 R] /Count 3 >>",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    ]
    for number, note in enumerate(("First page", "Second page", "Third page")):
        stream = (
            "0.12 0.25 0.38 rg 38 410 284 5 re f "
            f"BT /F1 24 Tf 38 440 Td ({note}) Tj ET "
            "BT /F1 12 Tf 38 385 Td (Synthetic mail document) Tj ET"
        ).encode()
        page = (
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 360 510] "
            "/Resources << /Font << /F1 3 0 R >> >> "
            f"/Contents {5 + number * 2} 0 R >>"
        )
        objects.append(page.encode())
        objects.append(
            f"<< /Length {len(stream)} >>\nstream\n".encode() + stream + b"\nendstream"
        )
    data = bytearray(b"%PDF-1.4\n")
    offsets = [0]
    for index, item in enumerate(objects, start=1):
        offsets.append(len(data))
        data.extend(f"{index} 0 obj\n".encode() + item + b"\nendobj\n")
    xref = len(data)
    data.extend(f"xref\n0 {len(offsets)}\n0000000000 65535 f \n".encode())
    for offset in offsets[1:]:
        data.extend(f"{offset:010} 00000 n \n".encode())
    trailer = (
        f"trailer\n<< /Size {len(offsets)} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
    )
    data.extend(trailer.encode())
    return bytes(data)


def exercise_filters(page: Page) -> None:
    counts = page.get_by_role("region", name="Mailbox counts")
    expect(counts.get_by_text("Mail item", exact=True)).to_be_visible()
    expect(counts.get_by_text("Scan ready", exact=True)).to_be_visible()
    page.get_by_label("Sender or summary", exact=True).fill("not-present")
    page.get_by_role("button", name="Search", exact=True).click()
    expect(page.locator(".mail-card")).to_have_count(0)
    expect(
        page.get_by_text("No mail matches these filters.", exact=True)
    ).to_be_visible()
    clear = page.get_by_role("button", name="Clear filters", exact=True)
    clear.click()
    search = page.get_by_label("Sender or summary", exact=True)
    expect(search).to_have_value("")
    expect(search).to_be_focused()
    expect(page.locator(".mail-card")).to_have_count(1)
    search.fill("unsubmitted draft")
    scan_filter = page.get_by_role("combobox", name=re.compile("^Scan"))
    scan_filter.select_option("processing")
    expect(clear).to_be_visible()
    scan_filter.select_option("completed")
    expect(page.locator(".mail-card")).to_have_count(1)
    expect(clear).to_be_visible()
    expect(page.locator("#filters summary")).to_have_text("Filters (1)")
    expect(search).to_have_value("unsubmitted draft")
    original_size = page.viewport_size
    assert original_size
    search.focus()
    page.set_viewport_size({"width": 382, "height": 580})
    expect(scan_filter).to_be_hidden()
    expect(search).to_be_focused()
    page.set_viewport_size({"width": 669, "height": 867})
    expect(scan_filter).to_be_visible()
    expect(scan_filter).to_have_value("completed")
    expect(search).to_have_value("unsubmitted draft")
    page.set_viewport_size(original_size)
    unread = page.get_by_label("Unread only", exact=True)
    with page.expect_request(lambda request: "unread=true" in request.url):
        unread.check()
    page.get_by_label("Archived mail", exact=True).check()
    expect(page.locator("#filters summary")).to_have_text("Filters (3)")
    chips = page.get_by_role("group", name="Active filters")
    chips.get_by_role("button", name="Remove Scan ready").press("Enter")
    expect(scan_filter).to_have_value("")
    expect(unread).to_be_checked()
    expect(page.get_by_label("Archived mail", exact=True)).to_be_checked()
    expect(search).to_have_value("unsubmitted draft")
    expect(chips.get_by_role("button", name="Remove Unread only")).to_be_focused()
    expect(page.locator("#filters summary")).to_have_text("Filters (2)")
    expect(clear).to_be_visible()
    clear.click()
    expect(unread).not_to_be_checked()
    expect(scan_filter).to_have_value("")
    expect(page.locator(".mail-card")).to_have_count(1)


def exercise(page: Page, origin: str, *, native: bool, version: str) -> None:
    preview_reads: list[str] = []
    page.clock.set_fixed_time(datetime(2026, 12, 30, tzinfo=UTC))
    tiny_png = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMo75gJAAMSAZmECXFRAAAAAElFTkSuQmCC"
    )

    def preview(route: Route) -> None:
        preview_reads.append(route.request.url)
        route.fulfill(content_type="image/png", body=tiny_png)

    page.route("**/v1/instances/*/items/mail-a/revisions/*/preview", preview)
    page.goto(origin)
    if native:
        expect(page.get_by_role("heading", name="Connect", exact=True)).to_be_visible()
        page.get_by_label("API token", exact=True).fill("test-owner" * 4)
        page.get_by_role("button", name="Connect", exact=True).click()
    expect(page.get_by_role("heading", name="Mail & scans", exact=True)).to_be_visible()
    expect(page.locator(".mail-card")).to_have_count(1)
    expect(page.locator(".mail-card")).to_contain_text("<img src=x onerror=alert(1)>")
    scan = page.get_by_role("img", name="First page of mail scan")
    expect(scan).to_have_js_property("naturalWidth", 1)
    expect(page.locator(".item-content img")).to_have_count(0)
    card_hover(page)
    storage = page.locator(".mail-card time.storage-tag")
    path = (
        Path(capture) if (capture := os.environ.get("MAIL_DOC_CAPTURE_DIR")) else None
    )
    name = "native" if native else "ingress"
    if path:
        path.mkdir(parents=True, exist_ok=True)
        page.locator(".mail-card").screenshot(path=path / f"{name}-storage-tag.png")
    envelopes: list[Route] = []
    originals: list[Route] = []
    scan_route = "**/v1/instances/*/items/mail-a/revisions/1/pdf"
    page.route(scan_route, lambda route: originals.append(route))
    page.route(
        "**/v1/instances/*/items/mail-a/envelope", lambda route: envelopes.append(route)
    )
    with page.expect_request(scan_route, timeout=5000):
        page.get_by_role("link", name="Example Sender", exact=True).click()
    expect(page.get_by_role("dialog")).to_be_visible()
    expect(page).to_have_url(re.compile(r"#/item/[a-f0-9-]+/mail-a$"))
    bookmark = page.url
    expect(page.get_by_role("dialog")).to_contain_text("<img src=x onerror=alert(1)>")
    expect(storage).to_contain_text("Storage ends soon")
    expect(storage).to_have_attribute("datetime", "2026-12-31T12:00:00Z")
    expect(storage).to_have_attribute(
        "aria-label", re.compile("Storage ends soon.*Dec")
    )
    expect(page.locator(".scan-document")).to_have_attribute("aria-busy", "true")
    expect(page.locator(".detail-thumbnail")).to_have_js_property("naturalWidth", 1)
    assert page.locator(".storage-note").evaluate(
        """note => note.getBoundingClientRect().top <
            document.querySelector('.scan-document').getBoundingClientRect().top"""
    ), "An actionable storage deadline should precede the original PDF"
    assert not envelopes

    originals[0].fulfill(status=503, body="unavailable")
    expect(
        page.get_by_text("The original scan could not load.", exact=True)
    ).to_be_visible()
    with page.expect_request(scan_route):
        page.get_by_role("button", name="Retry scan", exact=True).click()
    pdf = original_pdf()
    with page.expect_download() as downloaded:
        page.get_by_role("button", name="Download scan PDF", exact=True).click()
        originals[1].fulfill(content_type="application/pdf", body=pdf)
    assert downloaded.value.suggested_filename == "mail-scan.pdf"
    assert downloaded.value.path().read_bytes() == pdf
    frame = page.locator('iframe[title="Original mail scan PDF"]')
    expect(frame).to_be_visible()
    expect(frame).to_have_attribute("src", re.compile("^blob:"))
    expect(page.locator(".detail-thumbnail")).to_have_count(0)
    blob_url = frame.get_attribute("src")
    assert blob_url is not None

    def is_native_viewer(target: Frame) -> bool:
        return (
            target.url.startswith("chrome-extension:")
            and target.parent_frame is not None
            and target.parent_frame.url == blob_url
        )

    viewer = next((target for target in page.frames if is_native_viewer(target)), None)
    if viewer is None:
        viewer = page.wait_for_event(
            "framenavigated", predicate=is_native_viewer, timeout=5000
        )
    page_number = viewer.get_by_role("textbox", name="Page number", exact=True)
    expect(page_number).to_have_value("1")
    third = viewer.get_by_role("tab", name="Thumbnail for page 3", exact=True)
    expect(third).to_be_attached()
    if path:
        page.get_by_role("dialog").screenshot(path=path / f"{name}-original-scan.png")
    page_number.fill("3")
    page_number.press("Enter")
    expect(third).to_have_attribute("aria-selected", "true")
    if path:
        dialog = page.get_by_role("dialog")
        dialog.screenshot(path=path / f"{name}-scan-page-3.png")
        if not native:
            viewport = page.viewport_size
            assert viewport is not None
            page.set_viewport_size({"width": 390, "height": 844})
            assert dialog.evaluate("node => node.scrollWidth <= node.clientWidth + 2")
            dialog.screenshot(path=path / "phone-original-scan.png")
            page.set_viewport_size(viewport)

    assert len(originals) == 2
    assert len(preview_reads) == 1
    with page.expect_request("**/v1/instances/*/items/mail-a/envelope"):
        page.get_by_text("Envelope scan", exact=True).click()
    image = page.get_by_role("img", name="Envelope scan", exact=True)
    expect(page.locator(".envelope")).to_have_attribute("aria-busy", "true")
    box = page.locator(".envelope").bounding_box()
    assert box is not None and box["width"] > 300 and box["height"] > 150
    assert len(envelopes) == 1
    envelopes[0].fulfill(content_type="image/png", body=tiny_png)
    expect(image).to_have_js_property("naturalWidth", 1)
    page.unroute("**/v1/instances/*/items/mail-a/envelope")
    page.route(
        "**/v1/instances/*/items/mail-a/revisions/1/ocr",
        lambda route: route.fulfill(json={"pages": ["Fictional OCR text"]}),
    )
    page.get_by_role("button", name="Read OCR text", exact=True).click()
    expect(page.get_by_role("heading", name="OCR text", exact=True)).to_be_focused()
    expect(page.get_by_role("dialog")).to_contain_text("Fictional OCR text")
    page.unroute("**/v1/instances/*/items/mail-a/revisions/1/ocr")
    page.unroute(scan_route)
    page.keyboard.press("Escape")
    expect(page.get_by_role("dialog")).not_to_be_visible()
    expect(page.get_by_role("link", name="Example Sender", exact=True)).to_be_focused()
    expect(frame).to_have_count(0)
    if native:
        with page.expect_request(scan_route):
            page.route(scan_route, lambda route: originals.append(route))
            page.get_by_role("link", name="Example Sender", exact=True).click()
        with page.expect_event(
            "requestfailed",
            predicate=lambda request: request.url.endswith("/revisions/1/pdf"),
        ):
            page.go_back()
        expect(page.get_by_role("dialog")).not_to_be_visible()
        page.unroute(scan_route)

        page.clock.set_fixed_time(datetime(2026, 12, 1, tzinfo=UTC))

        def malformed_deadline(route: Route) -> None:
            response = route.fetch()
            body = response.json()
            body["items"][0]["clear_at"] = "invalid-date"
            body["items"][0]["received_at"] = "invalid-date"
            route.fulfill(response=response, json=body)

        page.route("**/v1/inbox?**", malformed_deadline)
        page.get_by_role("button", name="Search", exact=True).click()
        expect(storage).to_have_count(0)
        expect(page.locator(".mail-card .date")).to_contain_text("First seen")
        page.unroute("**/v1/inbox?**", malformed_deadline)
        page.get_by_role("button", name="Search", exact=True).click()
        expect(storage).to_contain_text("Storage until")
        for date, label in [
            (datetime(2026, 12, 30, tzinfo=UTC), "Storage ends soon Dec 31"),
            (datetime(2027, 1, 1, tzinfo=UTC), "Past storage date Dec 31"),
        ]:
            page.clock.set_fixed_time(date)
            page.get_by_role("button", name="Search", exact=True).click()
            expect(storage).to_have_text(label)
            page.get_by_role("link", name="Example Sender", exact=True).click()
            expect(page.get_by_role("dialog")).to_be_visible()
            above_scan = page.locator(".storage-note").evaluate(
                """note => note.getBoundingClientRect().top <
                    document.querySelector('.scan-document').getBoundingClientRect().top"""
            )
            assert above_scan == label.startswith("Storage ends soon"), (
                "Only an actionable storage deadline should precede the original PDF"
            )
            page.get_by_role("button", name="Close mail details").click()
    else:
        # Reopen a direct bookmark with no previous in-app detail history.
        page.goto(bookmark)
        page.reload()
        expect(page.get_by_role("dialog", name="Example Sender")).to_be_visible()
        page.get_by_role("button", name="Close mail details", exact=True).click()
        expect(page.get_by_role("dialog")).not_to_be_visible()
    page.locator(".wordmark").click()
    expect(page.get_by_role("heading", name="Mail & scans", exact=True)).to_be_visible()
    expect(page.locator("#login")).not_to_be_visible()
    heading = page.get_by_role("heading", name="Mail & scans", exact=True)
    before_refresh = heading.bounding_box()
    expect(scan).to_have_js_property("naturalWidth", 1)
    before_preview_reads = len(preview_reads)
    pending: list[Route] = []
    page.route("**/v1/inbox?**", lambda route: pending.append(route))
    page.get_by_role("button", name="Search", exact=True).click()
    expect(page.locator("#items")).to_have_attribute("aria-busy", "true")
    after_refresh = heading.bounding_box()
    assert before_refresh and after_refresh
    assert before_refresh["y"] == after_refresh["y"]
    assert len(pending) == 1
    pending[0].continue_()
    expect(page.locator("#items")).to_have_attribute("aria-busy", "false")
    page.unroute("**/v1/inbox?**")
    assert len(preview_reads) == before_preview_reads
    exercise_filters(page)
    page.get_by_role("link", name="Settings", exact=True).click()
    expect(page.get_by_role("heading", name="Settings", exact=True)).to_be_visible()
    expect(page).to_have_url(re.compile(r"#/settings$"))
    expect(page.get_by_role("link", name="Settings", exact=True)).to_have_attribute(
        "aria-current", "page"
    )
    page.go_back()
    expect(page.get_by_role("heading", name="Mail & scans", exact=True)).to_be_visible()
    page.go_forward()
    expect(page.get_by_role("heading", name="Settings", exact=True)).to_be_visible()
    expect(page.locator("#binding")).to_have_text(
        "Example Street, Example mailbox, Example City, EX, 00000"
    )
    expect(page.locator("#location-form")).not_to_be_visible()
    operation_id = "00000000-0000-4000-8000-000000000001"
    completed = False

    def sync_response(route: Route) -> None:
        if route.request.method == "POST":
            route.fulfill(json={"id": operation_id})
        else:
            route.continue_()

    page.route("**/v1/sync", sync_response)
    page.route(
        f"**/v1/operations/{operation_id}",
        lambda route: route.fulfill(
            json={"state": "completed" if completed else "running"}
        ),
    )
    page.get_by_role("button", name="Sync now", exact=True).click()
    expect(page.locator("#sync-status")).to_contain_text("Sync queued")
    expect(page.locator("#notice")).to_be_empty()
    expect(page.get_by_role("button", name="Sync now", exact=True)).to_be_disabled()
    page.get_by_role("button", name="Refresh", exact=True).click()
    expect(page.locator("#notice")).not_to_have_text("Loading mail…")
    expect(page.get_by_role("button", name="Sync now", exact=True)).to_be_disabled()
    completed = True
    expect(page.get_by_role("button", name="Sync now", exact=True)).to_be_enabled()
    expect(page.locator("#notice")).to_be_empty()
    page.get_by_role("button", name="Refresh", exact=True).click()
    expect(page.locator("#notice")).not_to_have_text("Loading mail…")
    expect(page.get_by_role("button", name="Sync now", exact=True)).to_be_enabled()
    page.unroute("**/v1/sync")
    page.unroute(f"**/v1/operations/{operation_id}")
    page.get_by_role("link", name="Mail", exact=True).click()
    page.emulate_media(color_scheme="dark")
    expect(page.get_by_role("heading", name="Mail & scans", exact=True)).to_be_visible()
    page.set_viewport_size({"width": 375, "height": 812})
    assert page.evaluate("document.documentElement.scrollWidth <= window.innerWidth")
    expect(page.locator("#app-version")).to_have_text(version)
    page.route(
        "**/v1/inbox?**", lambda route: route.fulfill(status=503, body="unavailable")
    )
    page.get_by_role("button", name="Search", exact=True).click()
    expect(page.locator("#notice")).not_to_have_text("Loading mail…")
    expect(page.locator("#error")).to_be_visible()
    page.unroute("**/v1/inbox?**")
    if native:
        page.route(
            "**/v1/system", lambda route: route.fulfill(status=401, body="expired")
        )
        page.get_by_role("button", name="Refresh", exact=True).click()
        expect(page.get_by_role("heading", name="Connect", exact=True)).to_be_visible()
        expect(page.locator("#app")).not_to_be_visible()
        page.unroute("**/v1/system")


def automatic_sync(origin: str) -> None:
    """Observe real worker ingestion, then a later durable native-store update."""
    with test_browser() as browser, test_context(browser) as context:
        page = new_page(context)
        try:
            page.clock.install()
            posts = []
            page.on(
                "request",
                lambda request: (
                    posts.append(request.url)
                    if request.method == "POST" and request.url.endswith("/v1/sync")
                    else None
                ),
            )
            page.goto(origin)
            page.get_by_label("API token", exact=True).fill("test-owner" * 4)
            page.get_by_role("button", name="Connect", exact=True).click()
            page.get_by_label("Stable location", exact=True).select_option("location-a")
            expect(
                page.get_by_role("button", name="Refresh", exact=True)
            ).to_be_enabled()
            unbound_reads: list[Route] = []

            def hold_unbound_read(route: Route) -> None:
                if not unbound_reads:
                    unbound_reads.append(route)
                else:
                    route.continue_()

            page.route("**/v1/summary", hold_unbound_read)
            with page.expect_request("**/v1/summary", timeout=5000):
                page.clock.fast_forward(31000)
            page.get_by_role("button", name="Use this mailbox", exact=True).click()
            expect(page.locator("#location-form")).to_be_hidden()
            page.get_by_role("link", name="Mail", exact=True).click()
            expect(page.get_by_role("heading", name="Mail & scans")).to_be_visible()
            # No Sync now or Refresh gesture: the worker and read-only UI do both jobs.
            expect(page.locator(".mail-card")).to_have_count(50, timeout=12000)
            expect(page.locator("#mail-sync-status")).to_contain_text("Updated ")
            assert len(unbound_reads) >= 1
            page.unroute("**/v1/summary")
            # A row beyond this cursor moves to the very front before the next read.
            print("move-fictional-mail", flush=True)
            assert sys.stdin.readline().strip() == "updated"
            page.get_by_role("button", name="Load more", exact=True).click()
            expect(page.locator(".mail-card")).to_have_count(60)
            expect(page.locator(".mail-card").first).to_contain_text(
                "Fictional sender 000"
            )
            page.get_by_label("Sender or summary", exact=True).fill("Fictional")
            page.get_by_role("button", name="Search", exact=True).click()
            expect(page.locator(".mail-card")).to_have_count(50)
            page.get_by_role("button", name="Load more", exact=True).click()
            expect(page.locator(".mail-card")).to_have_count(60)
            first = page.locator("#items .mail-card").first
            expect(first.get_by_role("link")).to_have_accessible_name(
                "Fictional sender 000"
            )
            expect(first.get_by_role("link")).to_be_visible()
            search = page.get_by_label("Sender or summary", exact=True)
            search.fill("Unsubmitted draft")
            search.focus()
            print("update-fictional-mail", flush=True)
            assert sys.stdin.readline().strip() == "updated"
            with page.expect_response("**/v1/summary"):
                page.clock.fast_forward(31000)
            expect(
                page.get_by_role("button", name="Refresh", exact=True)
            ).to_be_enabled()
            expect(page.locator(".mail-card")).to_have_count(60)
            expect(page.locator("#items")).to_contain_text(
                "Updated by the next server sync"
            )
            expect(search).to_have_value("Unsubmitted draft")
            expect(search).to_be_focused()
            unchanged_page_reads: list[str] = []
            page.on(
                "request",
                lambda request: (
                    unchanged_page_reads.append(request.url)
                    if "/v1/inbox?" in request.url
                    else None
                ),
            )
            with page.expect_response("**/v1/summary"):
                page.clock.fast_forward(31000)
            expect(
                page.get_by_role("button", name="Refresh", exact=True)
            ).to_be_enabled()
            assert not unchanged_page_reads, "Unchanged mailbox replayed inbox pages"

            def set_reviews(available: bool) -> None:
                response = context.request.post(
                    f"{origin}/v1/integration/presence",
                    headers={"Authorization": "Bearer " + "test-integration" * 3},
                    data={
                        "version": "1.0.0",
                        "backup": {"status": "unavailable"},
                        "property_review": available,
                        "utility_review": available,
                    },
                )
                assert response.ok, response.status

            def withdraw_reviews_after_probe(route: Route) -> None:
                response = route.fetch()
                assert response.json()["utility_review"] is True
                set_reviews(False)
                route.fulfill(response=response)

            set_reviews(True)
            page.route("**/v1/inbox/version", withdraw_reviews_after_probe, times=1)
            with page.expect_response("**/v1/inbox?**") as interim:
                page.clock.fast_forward(31000)
            assert interim.value.json()["utility_review"] is False
            refresh = page.get_by_role("button", name="Refresh", exact=True)
            expect(refresh).to_be_enabled()
            set_reviews(True)
            # The previous probe also said true, while its actual pages said false.
            with page.expect_response("**/v1/inbox?**", timeout=5000) as restored:
                page.clock.fast_forward(31000)
            assert restored.value.json()["utility_review"] is True
            expect(refresh).to_be_enabled()
            target = page.get_by_role("link", name="Fictional sender 059", exact=True)
            target.click()
            dialog = page.get_by_role("dialog")
            expect(dialog).to_contain_text("Updated by the next server sync")
            page.get_by_role("button", name="Close mail details", exact=True).focus()
            with page.expect_response("**/v1/summary"):
                page.clock.fast_forward(31000)
            expect(
                page.get_by_role("button", name="Refresh", exact=True)
            ).to_be_enabled()
            expect(dialog).to_be_visible()
            expect(
                page.get_by_role("button", name="Close mail details", exact=True)
            ).to_be_focused()
            page.keyboard.press("Escape")
            expect(target).to_be_focused()
            assert posts == []
            pending = []

            def hold_once(route: Route) -> None:
                if not pending:
                    pending.append(route)
                else:
                    route.continue_()

            page.route("**/v1/summary", hold_once)
            with page.expect_request("**/v1/summary"):
                page.clock.fast_forward(31000)
            expect(page.locator(".mail-card")).to_have_count(60)
            assert len(pending) == 1
            page.clock.fast_forward(10000)
            assert len(pending) == 1
            pending[0].continue_()
            page.unroute("**/v1/summary")
            expect(
                page.get_by_role("button", name="Refresh", exact=True)
            ).to_be_enabled()
            page.route(
                "**/v1/summary",
                lambda route: route.fulfill(status=503, body="unavailable"),
            )
            with page.expect_response("**/v1/summary"):
                page.clock.fast_forward(31000)
            expect(page.locator("#notice")).to_contain_text("Showing saved results.")
            expect(page.locator(".mail-card")).to_have_count(60)
            page.unroute("**/v1/summary")
            expect(
                page.get_by_role("button", name="Refresh", exact=True)
            ).to_be_enabled()
            with page.expect_response("**/v1/summary"):
                page.clock.fast_forward(31000)
            expect(
                page.get_by_role("button", name="Refresh", exact=True)
            ).to_be_enabled()
            expect(page.locator("#notice")).to_be_empty()
            page.route(
                "**/v1/system", lambda route: route.fulfill(status=401, body="expired")
            )
            with page.expect_request("**/v1/system"):
                page.clock.fast_forward(31000)
            expect(
                page.get_by_role("heading", name="Connect", exact=True)
            ).to_be_visible()
            expect(page.locator("#app")).not_to_be_visible()
            assert posts == []
        finally:
            page.close()


def onboarding_discovery(origin: str, scenario: str) -> None:
    """Use real unbound native state and a controlled provider lookup boundary."""
    with test_browser() as browser, test_context(browser) as context:
        page = new_page(context)
        try:
            page.clock.install()
            lookups: list[Route] = []

            def locations(route: Route) -> None:
                lookups.append(route)
                if len(lookups) > 1:
                    route.continue_()
                elif scenario == "empty":
                    route.fulfill(json={"items": [], "next_page_token": None})
                elif scenario == "unavailable":
                    route.fulfill(status=503, body="unavailable")

            page.route("**/v1/locations", locations)
            page.goto(origin)
            page.get_by_label("API token", exact=True).fill("test-owner" * 4)
            with page.expect_request("**/v1/locations"):
                page.get_by_role("button", name="Connect", exact=True).click()
            expect(
                page.get_by_role("heading", name="Settings", exact=True)
            ).to_be_visible()
            assert len(lookups) == 1
            refresh = page.get_by_role("button", name="Refresh", exact=True)
            if scenario == "stalled":
                # The actual fetch must fail when its owned20s lifetime expires.
                with page.expect_event(
                    "requestfailed",
                    predicate=lambda request: request.url.endswith("/v1/locations"),
                    timeout=5000,
                ):
                    page.clock.fast_forward(21000)
                expect(refresh).to_be_enabled()
                expect(page.locator("#error")).to_be_visible()
            else:
                expect(refresh).to_be_enabled()
                for _ in range(2):
                    with page.expect_response("**/v1/summary"):
                        page.clock.fast_forward(31000)
                    expect(refresh).to_be_enabled()
                    assert len(lookups) == 1, (
                        "Background local refresh repeated "
                        "provider-facing location discovery"
                    )
            # Refresh is an explicit retry, including after empty,503 or timeout.
            with page.expect_request("**/v1/locations"):
                refresh.click()
            expect(
                page.get_by_label("Stable location", exact=True).locator("option")
            ).to_have_count(2)
            expect(refresh).to_be_enabled()
            assert len(lookups) == 2
            assert page.get_by_label("Stable location", exact=True).input_value() == ""
        finally:
            page.close()


def visual_review(browser: Browser, origin: str, output: Path) -> None:
    """Render the actual UI with fictional mail at its API boundary."""
    output.mkdir(parents=True, exist_ok=True)
    fixture_response = browser.new_context()
    try:
        response = fixture_response.request.get(
            origin + "/v1/items/mail-a",
            headers={"Authorization": "Bearer " + "test-owner" * 4},
        )
        assert response.ok
        template = response.json()
    finally:
        fixture_response.close()
    now = datetime(2026, 11, 11, 12, tzinfo=UTC)
    rows = []
    for index, (sender, summary, scan, deadline, shredded) in enumerate(
        [
            (
                "Maple Studio",
                "Your fabric samples are ready to review.",
                "completed",
                "2023-06-01T12:00:00Z",
                False,
            ),
            (
                "Meadow Workshop",
                "A guide to caring for your new tools.",
                "completed",
                "2026-11-13T12:00:00Z",
                False,
            ),
            (
                "Marigold Water",
                "Your monthly statement is ready.",
                "completed",
                None,
                False,
            ),
            ("Northstar Insurance", None, "processing", "2026-12-01T12:00:00Z", False),
            ("Cedar Library", None, "none", None, False),
            (
                "Harbor Press",
                "The autumn catalog.",
                "completed",
                "2023-06-01T12:00:00Z",
                True,
            ),
        ]
    ):
        item = dict(template)
        item.update(
            id=f"fictional-{index}",
            sender=sender,
            summary=summary,
            scan_status=scan,
            received_at="2026-11-09T12:00:00Z",
            clear_at=deadline,
            shred_status="completed" if shredded else None,
            has_envelope=False,
            has_ocr=False,
            has_pdf=scan == "completed",
            read_at=None if index < 2 else "2026-11-10T12:00:00Z",
        )
        rows.append(item)
    for device, width, height, touch in [
        ("iphone", 390, 844, True),
        ("ipad", 820, 1180, True),
        ("desktop", 1440, 1000, False),
    ]:
        visual_device(browser, origin, output, rows, now, device, width, height, touch)


def visual_device(
    browser: Browser,
    origin: str,
    output: Path,
    rows: list[dict[str, object]],
    now: datetime,
    device: str,
    width: int,
    height: int,
    touch: bool,
) -> None:
    with test_context(
        browser,
        viewport={"width": width, "height": height},
        is_mobile=touch,
        has_touch=touch,
        locale="en-US",
        timezone_id="UTC",
    ) as context:
        page = new_page(context)
        page.clock.install(time=now)
        status = {
            "last_success_at": int(now.timestamp()),
            "last_attempt_at": int(now.timestamp()),
            "initial_sync_complete": True,
            "error_code": None,
        }
        operation = {
            "id": "00000000-0000-4000-8000-000000000002",
            "state": "queued",
            "error_code": None,
            "created_at": int(now.timestamp()),
            "completed_at": None,
        }
        first = False

        def sync_result(route: Route) -> None:
            if route.request.method == "POST":
                route.fulfill(json=operation)
            else:
                route.fulfill(json=status)

        page.route("**/v1/sync", sync_result)
        page.route(
            "**/v1/summary",
            lambda route: route.fulfill(
                json={
                    "total": 0 if first else len(rows),
                    "unread": 0 if first else 2,
                    "pending_scans": 0 if first else 1,
                    "ready_scans": 0 if first else 4,
                    "storage_due": 2,
                }
            ),
        )
        page.route(
            "**/v1/inbox?**",
            lambda route: route.fulfill(
                headers={"x-mail-inbox-version": "fictional-snapshot"},
                json={
                    "items": [] if first else rows,
                    "next_page_token": None,
                    "instance_id": "00000000-0000-4000-8000-000000000001",
                },
            ),
        )

        def mail_detail(route: Route) -> None:
            item_id = route.request.url.rsplit("/", 1)[-1]
            route.fulfill(json=next(item for item in rows if item["id"] == item_id))

        page.route("**/v1/instances/*/items/fictional-*", mail_detail)
        page.route(
            "**/v1/operations/" + str(operation["id"]),
            lambda route: route.fulfill(json=operation),
        )
        page.goto(origin)
        page.get_by_label("API token", exact=True).fill("test-owner" * 4)
        page.get_by_role("button", name="Connect", exact=True).click()
        expect(page.locator(".mail-card")).to_have_count(len(rows))
        assets = {}
        for name in ["app.js", "style.css", "index.html"]:
            route = "/" if name == "index.html" else "/" + name
            native_asset = context.request.get(origin + route)
            data = native_asset.body()
            source = (Path(__file__).resolve().parents[1] / "web" / name).read_bytes()
            if name != "index.html":
                assert data == source
            assets[name] = hashlib.sha256(data).hexdigest()
        (output / f"{device}-assets.json").write_text(
            json.dumps(assets, indent=2) + "\n"
        )

        def capture(name: str) -> None:
            assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
            page.screenshot(
                path=str(output / f"{device}-{name}.png"),
                full_page=not page.get_by_role("dialog").is_visible(),
            )

        capture("mailbox")
        for sender, name in [
            ("Maple Studio", "past-storage"),
            ("Meadow Workshop", "due-soon"),
        ]:
            page.get_by_role("link", name=sender, exact=True).click()
            expect(page.get_by_role("dialog")).to_be_visible()
            if name == "past-storage":
                expect(page.get_by_role("dialog")).to_contain_text(
                    "Stable has not reported this item shredded."
                )
                expect(page.get_by_role("dialog")).not_to_contain_text(
                    "Physical mail shredded"
                )
            capture(name)
            page.get_by_role("button", name="Close mail details", exact=True).click()
        page.get_by_role("link", name="Settings", exact=True).click()
        capture("settings")
        page.get_by_role("button", name="Sync now", exact=True).click()
        expect(page.locator("#sync-status")).to_contain_text("Sync queued")
        expect(page.locator("#notice")).to_be_empty()
        capture("queued")
        page.get_by_role("link", name="Mail", exact=True).click()
        capture("mail-queued")
        page.get_by_role("link", name="Settings", exact=True).click()
        operation["state"] = "running"
        page.clock.fast_forward(2100)
        expect(page.locator("#sync-status")).to_contain_text("Syncing")
        capture("syncing")
        page.get_by_role("link", name="Mail", exact=True).click()
        capture("mail-syncing")
        page.get_by_role("link", name="Settings", exact=True).click()
        operation["state"] = "completed"
        status["last_success_at"] = int(now.timestamp()) + 60
        page.clock.fast_forward(61000)
        expect(page.get_by_role("button", name="Sync now", exact=True)).to_be_enabled()
        expect(page.locator("#notice")).to_be_empty()
        expect(page.locator("#sync-status")).to_contain_text("12:01 PM")
        capture("complete")
        status["error_code"] = "provider_rate_limited"
        page.get_by_role("button", name="Refresh", exact=True).click()
        expect(page.locator("#sync-status")).to_contain_text("Sync needs attention")
        capture("failure")
        page.get_by_role("link", name="Mail", exact=True).click()
        capture("mail-failure")
        page.get_by_role("link", name="Settings", exact=True).click()
        status.update(
            last_success_at=None, initial_sync_complete=False, error_code=None
        )
        first = True
        page.get_by_role("button", name="Refresh", exact=True).click()
        page.get_by_role("link", name="Mail", exact=True).click()
        expect(
            page.get_by_role("heading", name="Getting your mail", exact=True)
        ).to_be_visible()
        capture("first-sync")
        first = False
        status.update(last_success_at=int(now.timestamp()), initial_sync_complete=True)
        page.get_by_role("button", name="Refresh", exact=True).click()
        expect(page.locator(".mail-card")).to_have_count(len(rows))
        page.emulate_media(color_scheme="dark")
        capture("mailbox-dark")
        page.get_by_role("button", name="Maple Studio", exact=True).click()
        expect(page.get_by_role("dialog")).to_be_visible()
        capture("past-storage-dark")
        page.get_by_role("button", name="Close mail details", exact=True).click()
        page.get_by_role("link", name="Settings", exact=True).click()
        capture("settings-dark")


def connected_reviews(route: Route) -> None:
    response = route.fetch()
    body = response.json()
    body["utility_review"] = True
    if route.request.url.endswith("/version"):
        body["property_review"] = True
    else:
        for row in body["items"]:
            row.update(
                property_review="suggested",
                sender="Example County Office",
                summary="Supplemental tax bill enclosed.",
                has_envelope=False,
                clear_at=None,
            )
    headers = response.headers
    headers["x-mail-inbox-version"] += ".connected-reviews"
    route.fulfill(response=response, headers=headers, json=body)


def review_navigation(browser: Browser, ingress: str, captures: Path | None) -> None:
    """Click the real Mail action at each viewport, then verify the private locator."""
    for name, width, height in [
        ("phone", 390, 844),
        ("phone-landscape", 844, 390),
        ("tablet", 820, 1180),
        ("tablet-landscape", 1180, 820),
        ("desktop", 1440, 900),
    ]:
        with test_context(
            browser, viewport={"width": width, "height": height}
        ) as context:
            page = new_page(context)
            page.goto(ingress)
            expect(page.locator(".mail-card")).to_have_count(1)
            scan_filter = page.get_by_role("combobox", name="Scan", exact=True)
            if name == "phone":
                expect(page.get_by_role("searchbox")).to_be_visible()
                expect(scan_filter).to_be_hidden()
                page.locator("#filters summary").click()
                expect(scan_filter).to_be_visible()
                page.locator("#filters summary").click()
            else:
                expect(scan_filter).to_be_visible()
            item = page.get_by_role("link", name="Example Sender", exact=True)
            item.click()
            link = page.get_by_role("link", name="Review in Property", exact=True)
            expect(link).to_have_count(0)
            page.get_by_role("button", name="Close mail details", exact=True).click()

            # The coordinator's short-lived presence enables the optional panel.
            page.route("**/v1/inbox**", connected_reviews)
            page.route(
                "**/v1/instances/*/items/mail-a/revisions/1/pdf",
                lambda route: route.fulfill(
                    content_type="application/pdf", body=original_pdf()
                ),
            )
            # Card open must not wait on a second metadata round trip.
            page.route("**/v1/instances/*/items/mail-a", lambda route: route.abort())
            page.get_by_role("button", name="Refresh", exact=True).click()
            expect(
                page.get_by_text("Property review suggested", exact=True)
            ).to_be_visible()
            page.get_by_role("link", name="Example County Office", exact=True).click()
            expect(link).to_be_visible()
            assert page.evaluate("document.documentElement.scrollWidth <= innerWidth")
            assert page.get_by_role("dialog").evaluate(
                "dialog => dialog.scrollWidth <= dialog.clientWidth"
            )
            system = context.request.get(ingress + "v1/system").json()
            target = f"/property-mail-review/{system['binding']['instance_id']}/mail-a"
            expect(link).to_have_attribute("href", target)
            utility = page.get_by_role("link", name="Review in Utilities", exact=True)
            utility_target = (
                f"/utilities-mail-review/{system['binding']['instance_id']}/mail-a"
            )
            expect(utility).to_have_attribute("href", utility_target)
            expect(utility).to_be_visible()
            footer = page.get_by_role("group", name="Scan documents")
            if name == "phone":
                pdf = page.locator('iframe[title="Original mail scan PDF"]')
                expect(pdf).to_have_attribute("src", re.compile("^blob:"))
                for viewport in [
                    ViewportSize(width=568, height=264),
                    ViewportSize(width=320, height=512),
                ]:
                    page.set_viewport_size(viewport)
                    for control in (
                        footer.get_by_role("button").all()
                        + footer.get_by_role("link").all()
                    ):
                        control.click(trial=True)
                    page.get_by_role("button", name="Close mail details").click()
                    page.get_by_role(
                        "link", name="Example County Office", exact=True
                    ).click()
                    expect(pdf).to_have_attribute("src", re.compile("^blob:"))
                    assert pdf.evaluate(
                        """frame => {
                            const box = frame.getBoundingClientRect();
                            const header = frame.closest('dialog')
                                .querySelector('.dialog-heading').getBoundingClientRect();
                            const x = box.left + box.width / 2;
                            const y = Math.max(box.top, header.bottom);
                            return [1, 100].every(offset =>
                                document.elementFromPoint(x, y + offset) === frame);
                        }"""
                    ), "Reopening a scan must show at least 100px of the original PDF"
                page.set_viewport_size({"width": width, "height": height})
            elif height > 420:
                bounds = footer.bounding_box()
                assert (
                    bounds
                    and 0 <= bounds["y"]
                    and bounds["y"] + bounds["height"] <= height
                )
            if captures:
                page.screenshot(path=str(captures / f"review-{name}.png"))
            page.route(
                "**/property-mail-review/**",
                lambda route: route.fulfill(body="Fictional Property receiver"),
            )
            page.route(
                "**/utilities-mail-review/**",
                lambda route: route.fulfill(body="Fictional Utilities receiver"),
            )
            if name == "tablet":
                utility.click()
                expect(page).to_have_url(
                    urlsplit(ingress)._replace(path=utility_target).geturl()
                )
            else:
                link.click()
                expect(page).to_have_url(
                    urlsplit(ingress)._replace(path=target).geturl()
                )


def preview_gallery(page: Page, origin: str) -> None:
    """The same links and decoded previews work in the grid and compact rows."""
    page.set_viewport_size({"width": 382, "height": 580})
    png = base64.b64decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMo75gJAAMSAZmECXFRAAAAAElFTkSuQmCC"
    )
    reads: list[str] = []

    def media(route: Route) -> None:
        reads.append(urlsplit(route.request.url).path.split("/items/")[1])
        route.fulfill(content_type="image/png", body=png)

    def items(route: Route) -> None:
        response = route.fetch()
        body = response.json()
        ready = body["items"][0]
        pending = dict(
            ready,
            id="pending",
            sender="Publisher",
            scan_status="processing",
            has_pdf=False,
        )
        missing = dict(pending, id="absent", sender="Workshop", has_envelope=False)
        body["items"] = [ready, pending, missing]
        route.fulfill(response=response, json=body)

    page.route("**/v1/inbox?**", items)
    page.route("**/items/*/envelope", media)
    page.route("**/items/*/revisions/*/preview", media)
    page.goto(origin)
    app = page.frame_locator("iframe")
    scan = app.get_by_role("img", name="First page of mail scan")
    envelope = app.get_by_role("img", name="Envelope scan")
    expect(scan).to_have_js_property("naturalWidth", 1)
    expect(envelope).to_have_js_property("naturalWidth", 1)
    expect(app.get_by_role("link", name="Workshop")).to_contain_text("No preview")
    first = app.locator(".scan-preview").first
    second = app.locator(".scan-preview").last
    grid, neighbor = first.bounding_box(), second.bounding_box()
    assert grid and neighbor and grid["y"] == neighbor["y"]
    assert grid["width"] > 145 and neighbor["x"] > grid["x"]
    app.get_by_role("button", name="Show rows with thumbnails").click()
    expect(app.get_by_role("button", name="Show image grid")).to_be_visible()
    row, below = first.bounding_box(), second.bounding_box()
    assert row and below and row["width"] < grid["width"]
    assert below["y"] > row["y"] and below["x"] == row["x"]
    expect(envelope).to_be_visible()
    app.get_by_role("button", name="Show image grid").click()
    expect(scan).to_be_visible()
    assert sorted(reads) == ["mail-a/revisions/1/preview", "pending/envelope"]
    app.get_by_role("button", name="Search mail").press("Enter")
    field = app.get_by_role("searchbox")
    expect(field).to_be_focused()
    field.press("Escape")
    expect(field).to_be_hidden()
    page.unroute("**/v1/inbox?**", items)
    app.locator("nav summary").press("Enter")
    with page.expect_request(lambda request: "status=processing" in request.url):
        app.get_by_role("button", name="Scanning", exact=True).press("Enter")
    expect(app.locator("nav summary")).to_have_accessible_name("Scanning, change view")
    expect(app.get_by_role("heading", name="No matching mail")).to_be_visible()


def exercise_sidebar(page: Page, origin: str) -> None:
    """Use the native app inside a same-origin HA sidebar host."""
    page.route(
        "**/v1/instances/*/items/mail-a/revisions/1/pdf",
        lambda route: route.fulfill(
            content_type="application/pdf", body=original_pdf()
        ),
    )
    page.goto(origin)
    app = page.frame_locator("iframe")
    card = app.get_by_role("link", name="Example Sender", exact=True)
    card.press("Enter")
    detail = app.get_by_role("dialog", name="Example Sender", exact=True)
    expect(detail).to_be_visible()
    expect(page).to_have_url(re.compile(r"/0123abcd_mail/item/[a-f0-9-]+/mail-a$"))
    page.reload()
    expect(detail).to_be_visible()
    expect(
        detail.get_by_role("heading", name="Original scan", exact=True)
    ).to_be_visible()
    page.go_back()
    expect(page).to_have_url(origin)
    expect(detail).not_to_be_visible()
    menu = app.locator("nav summary")
    expect(menu).to_have_accessible_name("Inbox, change view")
    menu.press("Enter")
    settings = app.get_by_role("link", name="Settings", exact=True)
    settings.press("Enter")
    expect(page).to_have_url(origin + "/settings")
    page.reload()
    expect(app.get_by_role("heading", name="Settings", exact=True)).to_be_visible()


def review_from_sidebar(page: Page, origin: str) -> None:
    page.route("**/v1/inbox**", connected_reviews)
    page.route(
        "**/v1/instances/*/items/mail-a/revisions/1/pdf",
        lambda route: route.fulfill(
            content_type="application/pdf", body=original_pdf()
        ),
    )
    page.goto(origin)
    origin_root = urlsplit(origin)._replace(path="").geturl()
    app = page.frame_locator('iframe[title="Mail"]')
    app.get_by_role("link", name="Example County Office", exact=True).click()
    detail = app.get_by_role("dialog", name="Example County Office", exact=True)
    expect(detail).to_be_visible()
    expect(page).to_have_url(re.compile(r"/0123abcd_mail/item/[a-f0-9-]+/mail-a$"))
    mail_bookmark = page.url
    instance, item = urlsplit(mail_bookmark).path.rsplit("/", 2)[1:]
    for label, path in (
        ("Property", f"/2345abcd_property/mail-review/{instance}/{item}"),
        ("Utilities", f"/3456abcd_utilities/paper-bills/scan/{instance}/{item}"),
    ):
        link = detail.get_by_role("link", name=f"Review in {label}", exact=True)
        expect(link).to_have_attribute("href", path)
        assert link.evaluate(
            """link => new Promise(resolve => {
                link.addEventListener('click', event => {
                    resolve(!event.defaultPrevented);
                    event.preventDefault();
                }, { once: true });
                link.dispatchEvent(new MouseEvent('click', {
                    cancelable: true, bubbles: true, metaKey: true,
                }));
            })"""
        )
        time_origin = page.evaluate("performance.timeOrigin")
        link.click()
        expect(page).to_have_url(origin_root + path)
        expect(
            page.get_by_role("heading", name=f"{label} review", exact=True)
        ).to_be_visible()
        assert page.evaluate("performance.timeOrigin") == time_origin
        page.go_back()
        expect(page).to_have_url(mail_bookmark)
        expect(detail).to_be_visible()

    page.goto(origin + "?legacy=1")
    app.get_by_role("link", name="Example County Office", exact=True).click()
    legacy = f"/utilities-mail-review/{instance}/{item}"
    link = detail.get_by_role("link", name="Review in Utilities", exact=True)
    expect(link).to_have_attribute("href", legacy)
    link.click()
    expect(page).to_have_url(origin_root + legacy)
    expect(
        page.get_by_role("heading", name="Utilities review", exact=True)
    ).to_be_visible()


def main() -> None:
    if sys.argv[1] == "--onboarding":
        onboarding_discovery(sys.argv[2], sys.argv[3])
        return
    if sys.argv[1] == "--automatic":
        automatic_sync(sys.argv[2])
        return
    native, ingress, version = sys.argv[1:]
    upstream = urlsplit(ingress)
    hostname = upstream.hostname
    assert hostname is not None
    prefix = "/api/hassio_ingress/fixture"
    sidebar = "/0123abcd_mail"
    # Same-origin host for Home Assistant's app-panel messaging contract.
    host = (
        "<!doctype html><style>body{margin:0}"
        "iframe{border:0;width:100%;height:100vh}</style>"
        f'<home-assistant><iframe title="Mail" src="{prefix}/"></iframe>'
        "<h1 hidden></h1></home-assistant>"
        f"<script>const prefix = '{sidebar}'; const ingress = '{prefix}/';"
        """
        const host = document.querySelector('home-assistant');
        let frame = document.querySelector('iframe');
        const heading = document.querySelector('h1');
        const registry = ['2345abcd_property', '3456abcd_utilities'];
        const legacy = new URLSearchParams(location.search).has('legacy');
        host.hass = {
            fetchWithAuth: fetch.bind(window),
            panels: Object.fromEntries((legacy ? [] : registry).map(addon => [addon, {
                url_path: addon, component_name: 'app', config: {addon},
            }])),
        };
        const properties = () => frame?.contentWindow?.postMessage({
            type: 'home-assistant/properties',
            route: {prefix, path: location.pathname.slice(prefix.length)},
        }, location.origin);
        const reviewPanels = {
            '2345abcd_property': 'Property', '3456abcd_utilities': 'Utilities',
            'property-mail-review': 'Property', 'utilities-mail-review': 'Utilities',
        };
        const renderRoute = () => {
            const review = reviewPanels[location.pathname.split('/')[1]];
            heading.hidden = !review;
            if (review) {
                heading.textContent = review + ' review';
                frame?.remove();
                frame = null;
                return;
            }
            if (!frame) {
                frame = document.createElement('iframe');
                frame.title = 'Mail';
                frame.src = ingress;
                host.prepend(frame);
            }
            properties();
        };
        addEventListener('message', event => {
            if (event.source !== frame?.contentWindow) return;
            if (event.origin !== location.origin) return;
            const {type, path, options} = event.data;
            if (type === 'home-assistant/subscribe-properties') properties();
            if (type === 'home-assistant/navigate' && path.startsWith('/')) {
                const method = options.replace ? 'replaceState' : 'pushState';
                history[method](options.data, '', path);
                renderRoute();
            }
        });
        addEventListener('popstate', renderRoute);
        renderRoute();
        </script>
        """
    ).encode()

    class Proxy(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            path = urlsplit(self.path).path
            if path == sidebar or path.startswith(
                (sidebar + "/", "/utilities-mail-review/")
            ):
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(host)))
                self.end_headers()
                self.wfile.write(host)
                return
            if not self.path.startswith(prefix + "/"):
                self.send_error(404)
                return
            connection = http.client.HTTPConnection(hostname, upstream.port, timeout=10)
            try:
                connection.request(
                    "GET",
                    self.path[len(prefix) :],
                    headers={
                        "X-Remote-User-Id": "fixture-user",
                        "X-Ingress-Path": prefix,
                    },
                )
                response = connection.getresponse()
                payload = response.read()
                self.send_response(response.status)
                # Forward application headers as Home Assistant ingress does.
                for key, value in response.getheaders():
                    if key.lower() not in {
                        "connection",
                        "content-length",
                        "date",
                        "server",
                        "transfer-encoding",
                    }:
                        self.send_header(key, value)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            finally:
                connection.close()

        def log_message(self, format: str, *args: object) -> None:
            return

    proxy = ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
    thread = threading.Thread(target=proxy.serve_forever, daemon=True)
    thread.start()
    try:
        with test_browser() as browser:
            ingress_url = f"http://127.0.0.1:{proxy.server_port}{prefix}/"
            capture = os.environ.get("MAIL_UI_CAPTURE_DIR")
            if capture:
                visual_review(browser, native, Path(capture))
            with test_context(browser, locale="en-US", timezone_id="UTC") as context:
                exercise(new_page(context), native, native=True, version=version)
            with test_context(browser, locale="en-US", timezone_id="UTC") as context:
                exercise(new_page(context), ingress_url, native=False, version=version)
            with test_context(browser, locale="en-US", timezone_id="UTC") as context:
                preview_gallery(
                    new_page(context), f"http://127.0.0.1:{proxy.server_port}{sidebar}"
                )
            with test_context(browser, locale="en-US", timezone_id="UTC") as context:
                exercise_sidebar(
                    new_page(context), f"http://127.0.0.1:{proxy.server_port}{sidebar}"
                )
            with test_context(browser, locale="en-US", timezone_id="UTC") as context:
                review_from_sidebar(
                    new_page(context), f"http://127.0.0.1:{proxy.server_port}{sidebar}"
                )
            review_navigation(browser, ingress_url, Path(capture) if capture else None)
    finally:
        proxy.shutdown()
        proxy.server_close()
        thread.join(timeout=10)


if __name__ == "__main__":
    main()
