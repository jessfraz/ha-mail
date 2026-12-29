import { shell } from "./shell.js?v=__HA_APP_ASSET_ID__";
import { createAppNavigation, createFilterToolbar, createImageLoader, createMetricGroup, createPdfDocument, createSearchToggle, createStatusBadge, createViewMenu, dismissOnBackdrop, homeAssistantReviewHost, isPlainNavigationClick, setButtonIcon, setNotice } from "./app-kit.js?v=__HA_KIT_ASSET_ID__";

const element = (id) => {
  const node = document.getElementById(id);
  if (!node) throw new Error("Missing interface element");
  return node;
};
let token = "";
let nextPage = null;
let nextLocationPage = null;
let loading = false;
let syncState = null;
let pendingCount = 0;
let quickScanRefreshUntil = 0;
let openScan = null;
let systemState = null;
let pendingOperation = null;
let manualFailure = null;
let active = false;
let closed = false;
let listController = null;
let detailController = null;
let detailGeneration = 0;
let detailOpener = null;
let refreshController = null;
let refreshPromise = null;
let refreshTimer = null;
let operationController = null;
let bindingController = null;
let locationController = null;
let locationsRequested = false;
let bindingLocation = null;
let loadedPages = 1;
let loadedVersion = null;
let appliedSearch = "";
const mailboxCounts = createMetricGroup(element("counts"));
const mailFilters = createFilterToolbar(element("mail-filter-options"), {
  clear: element("clear-filters"),
  onClear() {
    element("filters").reset();
    appliedSearch = "";
    element("search").focus();
    action(() => loadMail());
  },
  onRemove(id) {
    if (id === "query") {
      const search = element("search");
      if (search.value.trim() === appliedSearch) search.value = "";
      appliedSearch = "";
    } else if (id === "status") element("scan-status").value = "";
    else element(id).checked = false;
    action(() => loadMail());
  },
});
const embedded = shell.header.classList.contains("kit-view-bar");
const tools = element("mail-tools");
const layout = document.createElement("button");
layout.type = "button";
function setGallery(gallery) {
  element("items").classList.toggle("kit-gallery", gallery);
  element("items").classList.toggle("mail-grid", gallery);
  element("items").classList.toggle("mail-rows", !gallery);
  setButtonIcon(layout, gallery ? "rows" : "grid", gallery ? "Show rows with thumbnails" : "Show image grid");
}
setGallery(true);
layout.addEventListener("click", () => setGallery(element("items").classList.contains("mail-rows")));
tools.append(layout);
const find = embedded ? createSearchToggle(element("filters"), element("search"), "Search mail") : null;
const folders = [
  ["unread", "Unread"],
  ["completed", "Scans ready"],
  ["processing", "Scanning"],
  ["archived", "Archive"],
];
function selectFolder(name) {
  element("filters").reset();
  appliedSearch = "";
  if (name === "unread" || name === "archived") element(name).checked = true;
  if (name === "processing" || name === "completed") element("scan-status").value = name;
  find?.setOpen(false);
  if (shownRoute.view === "settings") void navigation.go(inboxRoute);
  action(() => loadMail());
}
if (find) {
  const actions = folders.map(([name, label]) => {
    const button = text("button", label);
    button.type = "button";
    button.dataset.folder = name;
    button.addEventListener("click", () => selectFolder(name));
    return button;
  });
  element("mail-tab").textContent = "Inbox";
  const settings = element("settings-tab");
  createViewMenu(document.querySelector(".view-switch"), { actions: [...actions, element("refresh")] });
  actions.at(-1).after(settings);
  tools.append(find.button);
  shell.header.querySelector(".header-actions").append(tools);
}

const itemCards = new Map();
const previews = createImageLoader();
const envelopes = createImageLoader();
let utilityReview = false;

const base = new URL(document.baseURI);
const inHomeAssistant = base.pathname.startsWith("/api/hassio_ingress/");
const dateTime = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
const shortDate = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
function parseDate(value) {
  if (value == null || value === "") return null;
  const date = new Date(value).getTime();
  return Number.isFinite(date) ? date : null;
}
function formatDate(value) {
  const date = parseDate(value);
  return date === null ? "Not available" : dateTime.format(date);
}
function scanBadge(status) {
  switch (status) {
    case "none": return createStatusBadge("Not requested");
    case "processing": return createStatusBadge("Scanning", "info");
    case "completed": return createStatusBadge("Scan ready", "success");
    default: return createStatusBadge("Status unavailable");
  }
}
const plural = (count, singular, multiple = `${singular}s`) => `${count} ${count === 1 ? singular : multiple}`;
const syncProblem = (code) => ({
  location_required: "Choose a mailbox to start syncing.",
  provider_authentication_required: "Check the Stable connection settings.",
  provider_rate_limited: "Stable is limiting requests. Sync will retry later.",
  provider_location_mismatch: "Stable returned mail for another location. That page was not saved.",
})[code] || "Sync could not finish. Saved mail is still available.";
function notice(value) { setNotice(element("notice"), value); }
function showError(value, target = "error") { element(target).textContent = value; element(target).hidden = !value; }
function stopRefresh() {
  clearTimeout(refreshTimer);
  refreshController?.abort();
  listController?.abort();
  bindingController?.abort();
  locationController?.abort();
}
function expiredSession() {
  active = false;
  stopRefresh();
  operationController?.abort();
  token = "";
  clearDetails();
  clearPreviews();
  utilityReview = false;
  element("app").hidden = true; element("app-footer").hidden = true; element("refresh").hidden = true;
  element("login").hidden = base.pathname !== "/";
  notice(base.pathname === "/" ? "Connect to view mail." : "The Home Assistant session expired. Reload Home Assistant to reconnect.");
  if (!element("login").hidden) element("token").focus();
}
async function request(path, options = {}) {
  const headers = new Headers(options.headers);
  if (token) headers.set("Authorization", `Bearer ${token}`);
  headers.set("X-Mail-Request", "1");
  if (options.body) headers.set("Content-Type", "application/json");
  const response = await fetch(new URL(path, base), { ...options, headers, cache: "no-store", redirect: "error" });
  if (!response.ok) {
    if (response.status === 401 || response.status === 403 && (path.startsWith("v1/instances/") || path.startsWith("v1/inbox"))) expiredSession();
    const error = new Error(response.status === 401 ? "Reconnect to continue." : response.status === 403 ? "Administrator access is required." : response.status === 409 ? "A sync is already running, or this mailbox is already configured." : "Mail is unavailable. Try again shortly.");
    error.status = response.status;
    throw error;
  }
  return response;
}
async function json(path, options) { return (await request(path, options)).json(); }
async function action(task, target = "error") {
  showError("", target);
  try { await task(); } catch (error) {
    if (error.name !== "AbortError") showError(error.message || "The request could not be completed.", target);
  }
}
const inboxRoute = { view: "mail" };
const settingsRoute = { view: "settings" };
const itemRoutePattern = /^\/item\/([a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})\/([A-Za-z0-9_-]{1,200})$/;
let shownRoute = inboxRoute;
let detailRouteGeneration = 0;
const navigation = createAppNavigation({
  scope: "mail", base,
  parse: (path) => {
    if (path === "/") return inboxRoute;
    if (path === "/settings") return settingsRoute;
    const match = itemRoutePattern.exec(path);
    return match ? { view: "mail", instance: match[1], id: match[2] } : null;
  },
  format: (route) => route.id ? `/item/${route.instance}/${route.id}` : route.view === "settings" ? "/settings" : "/",
  fallback: () => inboxRoute,
  render: renderRoute,
  onHostChange: updateRouteLinks,
});

function updateRouteLinks() {
  element("mail-tab").href = navigation.url(inboxRoute);
  element("settings-tab").href = navigation.url(settingsRoute);
  document.querySelector(".wordmark").href = navigation.url(inboxRoute);
}

async function renderRoute(route, opener) {
  const previous = shownRoute;
  shownRoute = route;
  if (!active) return;
  if (!systemState?.binding && route.view !== "settings") {
    return navigation.go(settingsRoute, { replace: true });
  }
  const settings = route.view === "settings";
  tools.hidden = settings;
  if (embedded) {
    element("mail-tab").hidden = !systemState?.binding;
    for (const folder of document.querySelectorAll("[data-folder]")) folder.hidden = !systemState?.binding;
  }
  element("mail-view").hidden = settings;
  element("settings-view").hidden = !settings;
  const selected = element(settings ? "settings-tab" : "mail-tab");
  const other = element(settings ? "mail-tab" : "settings-tab");
  selected.setAttribute("aria-current", "page");
  other.removeAttribute("aria-current");
  if (!route.id) {
    if (previous.id || element("detail").open) {
      detailRouteGeneration += 1;
      clearDetails();
    }
    return;
  }
  if (route.instance !== systemState.binding.instance_id) {
    navigation.go(inboxRoute, { replace: true });
    showError("This scan belongs to a different mailbox.");
    return;
  }
  if (openScan?.instance === route.instance && openScan.item.id === route.id && element("detail").open) return;
  if (opener) detailOpener = opener;
  const generation = ++detailRouteGeneration;
  try {
    await showDetail(route.id, route.instance);
  } catch (error) {
    if (generation === detailRouteGeneration && active && error.name !== "AbortError") {
      navigation.go(inboxRoute, { replace: true });
      showError(error.status === 404 ? "That mail item is no longer available." : error.message);
    }
  }
}

function text(tag, content, className) {
  const node = document.createElement(tag); node.textContent = content;
  if (className) node.className = className;
  return node;
}
const reviewDestinations = {
  property: { label: "Property", path: "/mail-review", legacy: "/property-mail-review" },
  utilities: { label: "Utilities", path: "/paper-bills/scan", legacy: "/utilities-mail-review" },
};
function reviewAction(app, instance, id) {
  const destination = reviewDestinations[app];
  const scan = `/${encodeURIComponent(instance)}/${encodeURIComponent(id)}`;
  const host = homeAssistantReviewHost();
  const canonical = host?.panelUrl(app, `${destination.path}${scan}`);
  const href = canonical ?? `${destination.legacy}${scan}`;
  const link = text("a", `Review in ${destination.label}`, "review-link");
  link.href = href;
  link.referrerPolicy = "no-referrer";
  if (!canonical && window.parent !== window) link.target = "_parent";
  if (host) link.addEventListener("click", (event) => {
    if (isPlainNavigationClick(event) && host.navigate(href)) event.preventDefault();
  });
  return link;
}
function storageState(item) {
  if (!item.clear_at || item.shred_status === "completed") return null;
  const deadline = parseDate(item.clear_at);
  if (deadline === null) return null;
  return deadline <= Date.now() ? "past" : deadline <= Date.now() + 72 * 60 * 60 * 1000 ? "soon" : "stored";
}
function storageLabel(state) {
  return { past: "Past storage date", soon: "Storage ends soon", stored: "Storage until" }[state];
}
function clearDetails() {
  detailGeneration += 1;
  detailController?.abort();
  openScan = null;
  releaseDocuments();
  if (element("detail").open) element("detail").close();
  element("detail-title").textContent = "";
  element("detail-content").replaceChildren();
  element("detail-actions").replaceChildren();
}
function clearPreviews() {
  loadedVersion = null;
  previews.reset();
  itemCards.clear();
  element("items").replaceChildren();
}
function releaseDocuments() {
  envelopes.reset();
}
function mountScan(container, actions, { path, signal, thumbnail, quiet }) {
  const original = text("section", "", "scan-document");
  const heading = text("h3", "Original scan");
  original.append(heading);
  const status = text("p", "", "muted");
  status.setAttribute("role", "status");
  const placeholder = thumbnail?.naturalWidth ? text("img", "", "detail-thumbnail") : null;
  if (placeholder) {
    placeholder.src = thumbnail.src;
    placeholder.alt = "First page of mail scan";
    original.append(placeholder);
  }
  original.append(status);
  const retry = text("button", "Retry scan", "quiet");
  retry.type = "button";
  retry.hidden = true;
  original.append(retry);
  const download = text("button", "Download scan PDF", quiet ? "quiet" : "");
  download.type = "button";
  actions.append(download);
  container.prepend(original);

  const pdf = createPdfDocument(signal, async (owner) => {
    const requestSignal = AbortSignal.any([owner, AbortSignal.timeout(35000)]);
    return (await request(path, { signal: requestSignal })).blob();
  });
  let pending;
  function load() {
    if (pending) return pending;
    status.textContent = "Loading original scan…";
    retry.hidden = true;
    original.setAttribute("aria-busy", "true");
    pending = (async () => {
      try {
        const url = await pdf.url();
        if (signal.aborted) return null;
        const frame = pdf.frame(original.ownerDocument, "Original mail scan PDF");
        if (frame) {
          frame.className = "scan-pdf";
          frame.addEventListener("load", () => {
            if (signal.aborted) return;
            placeholder?.remove();
          }, { once: true });
          original.insertBefore(frame, status);
          status.textContent = "";
        } else {
          status.textContent = "Download the original to read all pages in this browser.";
        }
        return url;
      } catch (error) {
        pending = null;
        if (!signal.aborted) {
          retry.hidden = false;
          status.textContent = error.status === 409
            ? "This scan changed. Reopen the mail item to view the current version."
            : "The original scan could not load.";
        }
        return null;
      } finally {
        original.removeAttribute("aria-busy");
      }
    })();
    return pending;
  }
  retry.addEventListener("click", load);
  download.addEventListener("click", async () => {
    download.disabled = true;
    try {
      const url = await load();
      if (!url || signal.aborted) return;
      const link = document.createElement("a");
      link.href = url;
      link.download = "mail-scan.pdf";
      link.click();
    } finally {
      download.disabled = false;
    }
  });
  load();
}

function mountEnvelope(container, itemPath, signal, showFirst) {
  const disclosure = text("details", "", "envelope-disclosure");
  const frame = text("div", "", "envelope");
  disclosure.append(text("summary", "Envelope scan"), frame);
  disclosure.addEventListener("toggle", () => {
    if (!disclosure.open || signal.aborted || frame.dataset.imageState === "ready"
      || frame.getAttribute("aria-busy") === "true") return;
    envelopes.mount(frame, {
      alt: "Envelope scan",
      eager: true,
      source: async (signal) => (await request(`${itemPath}/envelope`, { signal })).blob(),
      errorText: "Envelope image unavailable",
    });
  });
  if (showFirst) {
    disclosure.open = true;
    container.prepend(disclosure);
  } else container.append(disclosure);
}
function detailStorage(item) {
  const storage = storageState(item);
  if (storage) {
    const storageNote = text("div", "", `storage-note ${storage === "soon" ? "attention" : ""}`);
    const deadline = text("time", formatDate(item.clear_at), "storage-time");
    deadline.dateTime = item.clear_at;
    storageNote.append(text("strong", storageLabel(storage)), deadline);
    if (storage === "past") storageNote.append(text("p", "The date has passed. Stable has not reported this item shredded. Check its current status in Stable."));
    if (storage === "soon") storageNote.append(text("p", "Review this item in Stable before the storage period ends."));
    return storageNote;
  }
  return null;
}
function placeDetailStorage(content, item) {
  content.querySelector(".storage-note")?.remove();
  const note = detailStorage(item);
  if (!note) return;
  const scan = content.querySelector(".scan-document");
  if (scan && storageState(item) === "soon") scan.before(note);
  else content.querySelector(".mail-metadata").append(note);
}
async function showDetail(id, instance = itemCards.get(id)?.instance) {
  if (!instance) throw new Error("This mailbox is unavailable.");
  const itemPath = `v1/instances/${encodeURIComponent(instance)}/items/${encodeURIComponent(id)}`;
  const generation = ++detailGeneration;
  detailController?.abort();
  const controller = new AbortController();
  detailController = controller;
  releaseDocuments();
  showError("", "detail-error");
  // The inbox already carries the authorized item snapshot and its mailbox.
  // Only deep links outside those results need a separate metadata round trip.
  const entry = itemCards.get(id);
  const item = entry?.instance === instance ? entry.item : await json(itemPath, { signal: controller.signal });
  if (generation !== detailGeneration) return;
  openScan = { item, instance, storage: storageState(item) };
  element("detail-title").textContent = item.sender || "Mail item";
  const content = element("detail-content");
  const metadata = text("div", "", "mail-metadata");
  content.replaceChildren(metadata);
  const badges = text("div", "", "item-badges");
  if (!item.read_at) badges.append(text("span", "Unread", "unread-label"));
  badges.append(scanBadge(item.scan_status));
  if (item.shred_status === "completed") badges.append(createStatusBadge("Shredded"));
  metadata.append(badges);
  const received = parseDate(item.received_at);
  metadata.append(text("p", `Received ${received === null ? "date unavailable" : dateTime.format(received)}`, "muted"));
  if (received === null) metadata.append(text("p", `First seen ${formatDate(item.first_seen_at * 1000)}`, "muted"));
  const actions = element("detail-actions");
  actions.replaceChildren();
  const review = inHomeAssistant && item.has_pdf && item.scan_status === "completed" && item.property_review;
  const scanPath = `${itemPath}/revisions/${item.revision}`;
  if (item.has_pdf && item.scan_status === "completed") {
    mountScan(content, actions, {
      path: `${scanPath}/pdf`,
      signal: controller.signal,
      thumbnail: entry?.previewPath === `${scanPath}/preview` ? entry.frame?.querySelector("img") : null,
      quiet: review === "suggested",
    });
  }
  placeDetailStorage(content, item);
  if (item.scan_notice) metadata.append(text("p", "This scan needs attention. Check its scan notice in Stable.", "scan-notice"));
  if (item.summary) metadata.append(text("h3", "Summary"), text("p", item.summary, "summary"));
  let reviewLink = null;
  if (review) {
    reviewLink = reviewAction("property", instance, id);
    if (review === "suggested") {
      const hint = text("p", "Compare this possible supplemental tax bill with the parcel and installments in Property.", "review-hint");
      hint.id = "property-review-reason";
      reviewLink.setAttribute("aria-describedby", hint.id);
      reviewLink.classList.add("suggested");
      metadata.append(hint);
      actions.prepend(reviewLink);
    }
  }
  if (item.has_envelope) mountEnvelope(content, itemPath, controller.signal, !item.has_pdf || item.scan_status !== "completed");
  if (item.has_ocr) {
    const button = text("button", "Read OCR text", "quiet"); button.type = "button";
    button.addEventListener("click", () => action(async () => {
      button.disabled = true;
      try {
        const ocrPath = item.has_pdf && item.scan_status === "completed" ? scanPath : itemPath;
        const result = await json(`${ocrPath}/ocr`, { signal: controller.signal });
        if (generation === detailGeneration) {
          const heading = text("h3", "OCR text"); heading.tabIndex = -1;
          metadata.append(heading, text("pre", result.pages.join("\n\n"), "ocr"));
          heading.focus(); button.remove();
        }
      } finally { button.disabled = false; }
    }, "detail-error")); actions.append(button);
  }
  if (reviewLink && review !== "suggested") actions.append(reviewLink);
  if (inHomeAssistant && utilityReview && item.has_pdf && item.scan_status === "completed") {
    actions.append(reviewAction("utilities", instance, id));
  }
  const dialog = element("detail");
  if (!dialog.open) {
    dialog.showModal();
    dialog.scrollTop = 0;
    dialog.querySelector(".dialog-body").scrollTop = 0;
  }
}
function updatePreview(entry, item, instance) {
  // Only request an envelope if there is no ready first page. The envelope
  // route has no revision suffix, so invalidate it on a new snapshot too.
  const scan = item.scan_status === "completed" && item.has_pdf;
  const root = `v1/instances/${encodeURIComponent(instance)}/items/${encodeURIComponent(item.id)}`;
  const path = !instance ? null : scan ? `${root}/revisions/${item.revision}/preview`
    : item.has_envelope ? `${root}/envelope` : null;
  const retry = entry.frame?.dataset.imageState === "error" && Date.now() >= entry.retryAfter;
  if (entry.previewPath === path && entry.item?.revision === item.revision && !retry) return;
  entry.disposePreview?.();
  entry.frame?.remove();
  entry.frame = null;
  entry.disposePreview = null;
  entry.previewPath = path;
  if (!path) return;
  const frame = text("div", "", "scan-preview kit-preview");
  entry.frame = frame;
  entry.card.querySelector(".mail-link").prepend(frame);
  entry.retryAfter = Date.now() + 30000;
  entry.disposePreview = previews.mount(frame, {
    alt: scan ? "First page of mail scan" : "Envelope scan",
    source: async (signal) => (await request(path, { signal })).blob(),
    errorText: "Preview unavailable",
  });
}
function updateItemCard(card, item) {
  const storage = storageState(item);
  card.classList.toggle("unread", !item.read_at);
  const sender = item.sender || "Unknown sender";
  card.querySelector(".item-open").textContent = sender;
  card.querySelector(".mail-link").setAttribute("aria-label", sender);
  const badges = text("div", "", "item-badges");

  if (item.scan_status !== "none") badges.append(scanBadge(item.scan_status));
  if (!item.has_envelope && !(item.scan_status === "completed" && item.has_pdf)) {
    badges.append(text("span", "No preview"));
  }
  if (inHomeAssistant && item.property_review === "suggested") badges.append(createStatusBadge("Property review suggested", "info"));
  if (item.scan_notice) badges.append(createStatusBadge("Scan needs attention", "warning"));
  if (item.shred_status === "completed") badges.append(createStatusBadge("Shredded"));
  const body = card.querySelector(".item-content");
  if (storage) {
    const label = `${storageLabel(storage)} ${shortDate.format(new Date(item.clear_at))}`;
    const tag = text("time", label, "kit-status-badge storage-tag");
    tag.dataset.tone = storage === "soon" ? "warning" : "neutral";
    if (storage === "stored") tag.classList.add("kit-visually-hidden");
    tag.dateTime = item.clear_at;
    tag.title = `${storageLabel(storage)} · ${formatDate(item.clear_at)}`;
    tag.setAttribute("aria-label", tag.title);
    badges.append(tag);
  }
  body.replaceChildren();
  if (item.summary) body.append(text("p", item.summary, "item-summary"));
  const received = parseDate(item.received_at);
  const date = text("span", received === null ? `First seen ${formatDate(item.first_seen_at * 1000)}`
    : new Date(received).getFullYear() === new Date().getFullYear() ? shortDate.format(received)
    : new Date(received).toLocaleDateString(undefined, { dateStyle: "medium" }), "date");
  if (received !== null) {
    date.title = `Received ${dateTime.format(received)}`;
    date.setAttribute("aria-label", date.title);
  }
  badges.prepend(date);
  if (!item.read_at) badges.prepend(text("span", "Unread", "kit-visually-hidden"));
  body.append(badges);
}
function renderItem(item, instance) {
  const card = text("article", "", "mail-card");
  const link = text("a", "", "mail-link");
  navigation.bindLink(link, () => ({ view: "mail", instance, id: item.id }));
  const content = text("div", "", "item-content");
  content.id = `mail-caption-${item.id}`;
  link.setAttribute("aria-describedby", content.id);
  link.append(text("span", "", "item-open"), content);
  card.append(link);
  updateItemCard(card, item);
  return card;
}
function activeMailFilters() {
  const filters = [];
  if (appliedSearch) filters.push({ id: "query", label: `Search: ${appliedSearch}`, value: appliedSearch });
  const scan = element("scan-status");
  if (scan.value) filters.push({ id: "status", label: scan.selectedOptions[0].label, value: scan.value });
  for (const id of ["unread", "archived"]) {
    const checkbox = element(id);
    if (checkbox.checked) filters.push({ id, label: checkbox.labels[0].textContent.trim(), value: "true" });
  }
  return filters;
}
function renderEmpty() {
  const empty = element("empty");
  empty.hidden = itemCards.size !== 0;
  const waiting = !syncState?.initial_sync_complete && itemCards.size === 0;
  element("counts").hidden = waiting;
  if (find) {
    find.button.hidden = waiting;
    layout.hidden = waiting;
    if (waiting) find.setOpen(false);
  } else element("filters").hidden = waiting;
  const filtered = activeMailFilters().length > 0;
  const title = !systemState?.binding ? "Choose your mailbox" : !syncState?.initial_sync_complete ? "Getting your mail" : filtered ? "No matching mail" : "No mail here";
  const description = !systemState?.binding ? "Choose a Stable location in Settings to get started." : !syncState?.initial_sync_complete ? "Mail will appear automatically as the first sync completes." : filtered ? "No mail matches these filters." : "New mail will appear here.";
  element("empty-title").textContent = title;
  element("empty-description").textContent = description;
}
function refreshVisibleDates() {
  for (const entry of itemCards.values()) {
    const storage = storageState(entry.item);
    if (storage !== entry.storage) {
      updateItemCard(entry.card, entry.item);
      entry.storage = storage;
    }
    if (entry.frame?.dataset.imageState === "error") updatePreview(entry, entry.item, entry.instance);
  }
  if (openScan && openScan.storage !== storageState(openScan.item)) {
    placeDetailStorage(element("detail-content"), openScan.item);
    openScan.storage = storageState(openScan.item);
  }
}

async function inboxPages(filters, count, start, expected, signal) {
  let cursor = start;
  let key = expected;
  let result;
  let pages = 0;
  const items = [];
  do {
    const query = new URLSearchParams(filters);
    query.set("limit", "50");
    if (cursor) query.set("page_token", cursor);
    const response = await request(`v1/inbox?${query}`, { signal });
    const version = response.headers.get("X-Mail-Inbox-Version");
    if (!version) throw new Error("The mailbox version is unavailable. Refresh to try again.");
    const actual = JSON.stringify([version, filters]);
    if (key && actual !== key) return null;
    key = actual;
    result = await response.json();
    items.push(...result.items);
    cursor = result.next_page_token;
    pages += 1;
  } while (cursor && pages < count);
  return { key, items, cursor, pages, mailbox: result.instance_id, utilitiesAvailable: result.utility_review };
}

async function loadMail(append = false, background = false, version = null) {
  if (loading && (append || background)) return;
  const criteria = activeMailFilters();
  mailFilters.update(criteria);
  find?.setActive(criteria.length > 0);
  const folder = criteria.length === 1 && folders.find(([name]) => name === criteria[0].id ||
    (criteria[0].id === "status" && name === criteria[0].value));
  const title = folder ? folder[1] : criteria.length ? "Filtered mail" : "Inbox";
  element("mail-tab").dataset.title = title;
  for (const action of document.querySelectorAll("button[data-folder]")) {
    action.hidden = !systemState?.binding;
    action.setAttribute("aria-pressed", String(action.dataset.folder === folder?.[0]));
  }
  const query = new URLSearchParams({ archived: "false" });
  for (const { id, value } of criteria) query.set(id, value);
  const filters = query.toString();
  const key = version && JSON.stringify([version, filters]);
  if (background && key && key === loadedVersion) {
    refreshVisibleDates();
    renderEmpty();
    return;
  }
  listController?.abort();
  const controller = new AbortController();
  listController = controller;
  const timeout = setTimeout(() => controller.abort(new DOMException("Mail could not be refreshed.", "TimeoutError")), 20000);
  loading = true; element("load-more").disabled = true;
  try {
    if (!background) element("items").setAttribute("aria-busy", "true");
    // Appending is valid only if the previous pages and new page are one snapshot.
    let adding = append && Boolean(loadedVersion && nextPage);
    let batch = adding ? await inboxPages(filters, 1, nextPage, loadedVersion, controller.signal) : null;
    if (!batch) {
      adding = false;
      const count = append ? loadedPages + 1 : background ? loadedPages : 1;
      for (let attempt = 0; attempt < 2 && !batch; attempt += 1)
        batch = await inboxPages(filters, count, null, null, controller.signal);
      if (!batch) throw new Error("The mailbox is changing. Refresh again for a consistent view.");
    }
    if (listController !== controller || controller.signal.aborted || !active) return;
    const { items: incoming, mailbox, utilitiesAvailable } = batch;
    const capabilityChanged = utilityReview !== utilitiesAvailable;
    utilityReview = utilitiesAvailable;
    if (openScan && mailbox !== openScan.instance) element("detail").close();
    if (itemCards.size && itemCards.values().next().value.instance !== mailbox) clearPreviews();
    let removedFocus = false;
    if (!adding) {
      const keep = new Set(incoming.map(item => item.id));
      for (const [id, { card, disposePreview }] of itemCards) if (!keep.has(id)) {
        disposePreview?.();
        removedFocus ||= card.contains(document.activeElement);
        card.remove(); itemCards.delete(id);
      }
    }
    for (const [index, item] of incoming.entries()) {
      const instance = mailbox;
      let entry = itemCards.get(item.id);
      if (!entry) { entry = { card: renderItem(item, instance) }; itemCards.set(item.id, entry); }
      else if (entry.item.revision !== item.revision || entry.item.property_review !== item.property_review || entry.storage !== storageState(item)) updateItemCard(entry.card, item);
      entry.storage = storageState(item);
      updatePreview(entry, item, instance);
      entry.item = item;
      entry.instance = instance;
      if (element("detail").open && openScan?.item.id === item.id && openScan.instance === instance && (openScan.item.revision !== item.revision || openScan.item.property_review !== item.property_review || capabilityChanged)) {
        await showDetail(item.id, instance);
      }
      // Keep the focused link and dialog return target across reads.
      const container = element("items");
      if (adding) container.append(entry.card);
      else if (container.children[index] !== entry.card) container.insertBefore(entry.card, container.children[index] ?? null);
    }
    loadedVersion = batch.key;
    refreshVisibleDates();
    nextPage = batch.cursor;
    loadedPages = adding ? loadedPages + batch.pages : batch.pages;
    element("load-more").hidden = !nextPage;
    renderEmpty();
    if (background && removedFocus && !element("detail").open) element("mail-heading").focus();
  } catch (error) {
    if (error.name !== "AbortError") {
      if (error.status !== 401) notice("Mail could not be refreshed. Showing saved results.");
      throw error;
    }
  } finally {
    clearTimeout(timeout);
    if (listController === controller) { loading = false; element("load-more").disabled = false; element("items").setAttribute("aria-busy", "false"); }
  }
}
async function loadLocations(ownerSignal) {
  if (locationController) return;
  const controller = new AbortController(); locationController = controller;
  const signal = ownerSignal ? AbortSignal.any([ownerSignal, controller.signal]) : controller.signal;
  const timeout = setTimeout(() => controller.abort(new DOMException("Mailboxes could not be loaded. Refresh to try again.", "TimeoutError")), 20000);
  locationsRequested = true;
  element("more-locations").disabled = true;
  try {
    const query = nextLocationPage ? `?page_token=${encodeURIComponent(nextLocationPage)}` : "";
    const result = await json(`v1/locations${query}`, { signal });
    if (signal.aborted || !active || closed || systemState?.binding) return;
    for (const location of result.items) {
      const option = text("option", [location.address.line1, location.address.line2, location.address.city, location.address.state, location.address.postalCode, location.onboarding?.status].filter(Boolean).join(", "));
      option.value = location.id; element("location").append(option);
    }
    nextLocationPage = result.next_page_token; element("more-locations").hidden = !nextLocationPage;
  } finally {
    clearTimeout(timeout);
    if (locationController === controller) { locationController = null; element("more-locations").disabled = false; }
  }
}
function renderSyncStatus() {
  if (!syncState) return;
  if (manualFailure && syncState.last_success_at !== manualFailure.lastSuccess) manualFailure = null;
  const failure = syncState.error_code || manualFailure?.code;
  const state = pendingOperation ? pendingOperation.state === "running" ? "Syncing" : "Sync queued" : failure ? "Sync needs attention" : !systemState?.binding ? "Choose mailbox" : syncState.initial_sync_complete ? "Up to date" : "First sync";
  const tone = failure ? "warning" : !pendingOperation && syncState.initial_sync_complete ? "success" : "neutral";
  for (const id of ["mail-sync-status", "sync-status"]) {
    const status = element(id);
    status.replaceChildren();
    status.classList.toggle("current", state === "Up to date");
    if (id !== "mail-sync-status" || state !== "Up to date" || !syncState.last_success_at) {
      status.append(createStatusBadge(state, tone));
    }
    if (failure) status.append(text("span", syncProblem(failure), "sync-description"));
    if (syncState.last_success_at) status.append(text("span", `Updated ${formatDate(syncState.last_success_at * 1000)}`, "muted"));

  }
  element("sync").disabled = !systemState?.binding || operationController !== null || pendingOperation !== null;
  shell.setStatus("Connected to Mail");
}
function loadBinding(system) {
  element("environment").textContent = system.environment === "sandbox" ? "Sandbox" : "Production";
  element("location-form").hidden = Boolean(system.binding);
  if (!system.binding) { element("binding").textContent = "Choose the mailbox for this deployment."; return; }
  locationController?.abort();
  if (bindingLocation === system.binding.location_id) return;
  bindingController?.abort();
  const controller = new AbortController(); bindingController = controller;
  const locationId = system.binding.location_id;
  json("v1/installation/location", { signal: controller.signal }).then((location) => {
    if (!active || controller.signal.aborted || systemState?.binding?.location_id !== locationId) return;
    element("binding").textContent = [location.address.line1, location.address.line2, location.address.city, location.address.state, location.address.postalCode].filter(Boolean).join(", ");
    bindingLocation = locationId;
  }).catch(() => {});
}
function scheduleRefresh() {
  clearTimeout(refreshTimer);
  if (!active || closed || document.hidden) return;
  const firstSync = systemState?.binding && !syncState?.initial_sync_complete && !syncState?.error_code;
  const delay = pendingOperation || firstSync ? 2000 : pendingCount > 0 && Date.now() < quickScanRefreshUntil ? 5000 : 30000;
  refreshTimer = setTimeout(() => refresh(true).catch(() => {}), delay);
}
function refresh(background = false, retryLocations = false) {
  if (refreshPromise) return refreshPromise;
  if (closed || (background && (!active || document.hidden))) return Promise.resolve();
  const controller = new AbortController(); refreshController = controller;
  clearTimeout(refreshTimer);
  const timeout = setTimeout(() => controller.abort(new DOMException("Mail could not be refreshed.", "TimeoutError")), 20000);
  element("refresh").disabled = true;
  refreshPromise = (async () => {
    try {
      const options = { signal: controller.signal };
      const [system, status, summary, operation, version] = await Promise.all([
        json("v1/system", options), json("v1/sync", options), json("v1/summary", options),
        pendingOperation ? json(`v1/operations/${pendingOperation.id}`, options) : null,
        request("v1/inbox/version", options).then(response => response.headers.get("X-Mail-Inbox-Version")),
      ]);
      if (controller.signal.aborted || closed) return;
      active = true; systemState = system; syncState = status;
      if (summary.pending_scans !== pendingCount) quickScanRefreshUntil = Date.now() + 120000;
      pendingCount = summary.pending_scans;
      if (operation) {
        if (operation.state === "failed") manualFailure = { code: operation.error_code || "sync_failed", lastSuccess: status.last_success_at };
        pendingOperation = ["queued", "running"].includes(operation.state) ? { ...pendingOperation, ...operation } : null;
      }
      element("login").hidden = true; element("app").hidden = false; element("refresh").hidden = false; element("app-footer").hidden = false;
      shell.setVersion(system.version);
      loadBinding(system); renderSyncStatus();
      if (!system.binding) {
        navigation.go(settingsRoute, { replace: true });
        // Discovery contacts Stable. Automatic projection reads must never repeat it.
        if ((!background && !locationsRequested) || (retryLocations && element("location").options.length === 1)) await loadLocations(controller.signal);
      }
      mailboxCounts.update([
        { id: "total", label: summary.total === 1 ? "Mail item" : "Mail items", value: summary.total },
        { id: "unread", label: "Unread", value: summary.unread },
        { id: "ready", label: summary.ready_scans === 1 ? "Scan ready" : "Scans ready", value: summary.ready_scans },
        { id: "pending", label: "Scanning", value: summary.pending_scans },
      ]);
      notice(""); showError("");
      await loadMail(false, background, version);
      await navigation.restore();
    } catch (error) {
      if (error.name !== "AbortError" && error.status !== 401) {
        shell.setStatus("Connection lost · showing saved mail", "stale");
        if (background) notice("Mail could not be refreshed. Showing saved results.");
        else throw error;
      }
    } finally {
      clearTimeout(timeout);
      if (refreshController === controller) refreshController = null;
      refreshPromise = null;
      element("refresh").disabled = false;
      scheduleRefresh();
    }
  })();
  return refreshPromise;
}
element("login").addEventListener("submit", (event) => { event.preventDefault(); token = element("token").value; element("token").value = ""; action(() => refresh()); });
element("filters").addEventListener("submit", (event) => {
  event.preventDefault();
  appliedSearch = element("search").value.trim();
  action(() => loadMail());
});
for (const id of ["scan-status", "unread", "archived"]) {
  element(id).addEventListener("change", () => action(() => loadMail()));
}
element("refresh").addEventListener("click", () => action(() => refresh(true, true)));
element("load-more").addEventListener("click", () => action(() => loadMail(true)));
for (const [link, route] of [[element("mail-tab"), inboxRoute], [element("settings-tab"), settingsRoute], [document.querySelector(".wordmark"), inboxRoute]]) {
  link.addEventListener("click", (event) => {
    if (!isPlainNavigationClick(event)) return;
    event.preventDefault();
    if (embedded && link === element("mail-tab") && systemState?.binding && activeMailFilters().length) {
      selectFolder("");
    } else void navigation.go(route);
  });
}
element("more-locations").addEventListener("click", () => action(loadLocations));
element("location-form").addEventListener("submit", (event) => { event.preventDefault(); action(async () => {
  await json("v1/installation/location", { method: "POST", body: JSON.stringify({ location_id: element("location").value }) });
  // The binding changed while a local read may still describe the unbound state.
  stopRefresh();
  await refreshPromise?.catch(() => {});
  await refresh();
}); });
element("sync").addEventListener("click", () => action(async () => {
  if (operationController || pendingOperation || !systemState?.binding) return;
  const controller = new AbortController(); operationController = controller;
  renderSyncStatus();
  try {
    const operation = await json("v1/sync", { method: "POST", body: JSON.stringify({ idempotency_key: crypto.randomUUID() }), signal: controller.signal });
    pendingOperation = { ...operation, state: operation.state || "queued" };
    manualFailure = null;
  } finally {
    if (operationController === controller) operationController = null;
    renderSyncStatus(); scheduleRefresh();
  }
}));
function closeDetailRoute() { void navigation.backTo(inboxRoute); }
dismissOnBackdrop(element("detail"), closeDetailRoute);
element("close-detail").addEventListener("click", closeDetailRoute);
element("detail").addEventListener("cancel", (event) => { event.preventDefault(); closeDetailRoute(); });
element("detail").addEventListener("close", () => {
  if (element("detail").open) return;
  openScan = null;
  detailGeneration += 1; detailController?.abort(); releaseDocuments();
  if (active) (detailOpener?.isConnected ? detailOpener : element(shownRoute.view === "settings" ? "settings-tab" : "mail-heading")).focus();
  detailOpener = null;
});
document.addEventListener("visibilitychange", () => {
  if (document.hidden) stopRefresh();
  else if (active && !closed) {
    Promise.resolve(refreshPromise).catch(() => {}).then(() => { if (active && !closed && !document.hidden) refresh(true).catch(() => {}); });
  }
});
window.addEventListener("pagehide", () => { closed = true; active = false; clearPreviews(); clearDetails(); stopRefresh(); operationController?.abort(); });
window.addEventListener("pageshow", (event) => { if (event.persisted) { closed = false; refresh().catch(() => {}); } });
updateRouteLinks();
navigation.start();
refresh().catch((error) => {
  if (error.status !== 401) showError(error.message || "Mail is unavailable.");
});
