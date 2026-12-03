use crate::{
    installation::{Installation, InstallationReport, PresenceReport},
    models::{
        Binding, Environment, Event, InboxItem, InboxPage, ListQuery, MailItem, Ocr, Page, Summary,
        SyncOperation, SyncStatus,
    },
    preview::{ScanError, ScanKey},
    stable::{Connection, DocumentKind, Location, ProviderError, Stable},
    store::Store,
};
use anyhow::{Context as _, Result};
use dropshot::{
    ApiDescription, Body, ClientErrorStatusCode as Status, ConfigDropshot, HttpError,
    HttpResponseHeaders, HttpResponseOk, HttpResponseUpdatedNoContent, HttpServer,
    HttpServerStarter, Path, Query, RequestContext, TypedBody, endpoint,
};
use http::Response;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use subtle::ConstantTimeEq;

#[derive(Clone)]
pub struct Context {
    pub store: Store,
    pub stable: Stable,
    pub environment: Environment,
    owner: [u8; 32],
    integration: Option<[u8; 32]>,
    ingress_peer: Option<IpAddr>,
    installation: Arc<Installation>,
}
impl Context {
    pub fn new(store: Store, stable: Stable, environment: Environment, owner: &str) -> Self {
        Self {
            store,
            stable,
            environment,
            owner: Sha256::digest(owner).into(),
            integration: None,
            ingress_peer: None,
            installation: Arc::new(Installation::default()),
        }
    }
    pub fn with_integration(mut self, token: &str) -> Self {
        self.integration = Some(Sha256::digest(token).into());
        self
    }
    pub fn for_ingress(mut self, peer: IpAddr) -> Self {
        self.ingress_peer = Some(peer);
        self
    }
}
#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Owner,
    Integration,
}
struct Principal {
    role: Role,
    admin: bool,
}
fn header<'a>(request: &'a RequestContext<Arc<Context>>, name: &str) -> Option<&'a str> {
    request
        .request
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
}
fn fail(status: Status, code: &str) -> HttpError {
    HttpError::for_client_error(Some(code.into()), status, code.into())
}
fn ingress_access(request: &RequestContext<Arc<Context>>) -> Result<(), HttpError> {
    if request
        .context()
        .ingress_peer
        .is_some_and(|p| p != request.request.remote_addr().ip())
    {
        return Err(fail(Status::FORBIDDEN, "ingress_peer_required"));
    }
    Ok(())
}
fn authenticate(request: &RequestContext<Arc<Context>>) -> Result<Principal, HttpError> {
    let context = request.context();
    if context.ingress_peer.is_some() {
        ingress_access(request)?;
        if header(request, "x-remote-user-id").is_none_or(|s| s.is_empty() || s.len() > 200) {
            return Err(fail(Status::UNAUTHORIZED, "ha_user_required"));
        }
        if request.request.method() != http::Method::GET
            && header(request, "x-mail-request") != Some("1")
        {
            return Err(fail(Status::FORBIDDEN, "browser_request_required"));
        }
        // Supervisor enforces panel_admin on this separate, peer-bound listener.
        return Ok(Principal {
            role: Role::Owner,
            admin: true,
        });
    }
    let token = header(request, "authorization")
        .and_then(|s| s.strip_prefix("Bearer "))
        .filter(|s| s.len() <= 256)
        .ok_or_else(|| fail(Status::UNAUTHORIZED, "credential_required"))?;
    let digest: [u8; 32] = Sha256::digest(token).into();
    if bool::from(digest.ct_eq(&context.owner)) {
        return Ok(Principal {
            role: Role::Owner,
            admin: true,
        });
    }
    if context
        .integration
        .as_ref()
        .is_some_and(|v| bool::from(digest.ct_eq(v)))
    {
        return Ok(Principal {
            role: Role::Integration,
            admin: header(request, "x-mail-user-is-admin") == Some("1")
                && header(request, "x-mail-user-id")
                    .is_some_and(|s| !s.is_empty() && s.len() <= 200),
        });
    }
    Err(fail(Status::UNAUTHORIZED, "invalid_credential"))
}
fn administrator(request: &RequestContext<Arc<Context>>) -> Result<Principal, HttpError> {
    let p = authenticate(request)?;
    if !p.admin {
        return Err(fail(Status::FORBIDDEN, "administrator_required"));
    }
    Ok(p)
}
fn owner(request: &RequestContext<Arc<Context>>) -> Result<(), HttpError> {
    if !matches!(authenticate(request)?.role, Role::Owner) {
        return Err(fail(Status::FORBIDDEN, "owner_required"));
    }
    Ok(())
}
fn provider(error: ProviderError) -> HttpError {
    HttpError::for_unavail(None, error.code.into())
}
#[derive(Serialize, JsonSchema)]
struct PrivateHeaders {
    #[serde(rename = "cache-control")]
    cache_control: String,
}
fn private<T: Serialize + JsonSchema + Send + Sync + 'static>(
    value: T,
) -> HttpResponseHeaders<HttpResponseOk<T>, PrivateHeaders> {
    HttpResponseHeaders::new(
        HttpResponseOk(value),
        PrivateHeaders {
            cache_control: "no-store".into(),
        },
    )
}
type Private<T> = HttpResponseHeaders<HttpResponseOk<T>, PrivateHeaders>;
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct System {
    pub version: String,
    pub environment: Environment,
    pub binding: Option<Binding>,
    pub role: Role,
}
#[derive(Deserialize, JsonSchema)]
struct ItemPath {
    id: String,
}
#[derive(Deserialize, JsonSchema)]
struct ScopedItemPath {
    instance: uuid::Uuid,
    id: String,
}
#[derive(Deserialize, JsonSchema)]
struct RevisionPath {
    instance: uuid::Uuid,
    id: ha_mail_reference::MailItemId,
    revision: ha_mail_reference::ScanRevision,
}
#[derive(Deserialize, JsonSchema)]
struct OperationPath {
    id: uuid::Uuid,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EventQuery {
    after: Option<i64>,
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LocationQuery {
    page_token: Option<String>,
}
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectLocation {
    pub location_id: String,
}
#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncRequest {
    pub idempotency_key: String,
}

#[endpoint {method=GET,path="/health",tags=["system"]}]
async fn health(
    request: RequestContext<Arc<Context>>,
) -> Result<HttpResponseOk<String>, HttpError> {
    ingress_access(&request)?;
    request.context().store.ready().await?;
    Ok(HttpResponseOk("ok".into()))
}
#[endpoint {method=GET,path="/v1/system",tags=["system"]}]
async fn system(request: RequestContext<Arc<Context>>) -> Result<Private<System>, HttpError> {
    let principal = authenticate(&request)?;
    Ok(private(System {
        version: env!("CARGO_PKG_VERSION").into(),
        environment: request.context().environment,
        binding: request.context().store.binding().await?,
        role: principal.role,
    }))
}
#[endpoint {method=GET,path="/v1/summary",tags=["mail"]}]
async fn summary(request: RequestContext<Arc<Context>>) -> Result<Private<Summary>, HttpError> {
    authenticate(&request)?;
    Ok(private(request.context().store.summary().await?))
}
#[endpoint {method=GET,path="/v1/items",tags=["mail"]}]
async fn items_list(
    request: RequestContext<Arc<Context>>,
    query: Query<ListQuery>,
) -> Result<Private<Page<MailItem>>, HttpError> {
    administrator(&request)?;
    Ok(private(
        request.context().store.list(&query.into_inner()).await?,
    ))
}
#[derive(Serialize, JsonSchema)]
struct InboxVersion {
    revision: i64,
    property_review: bool,
    utility_review: bool,
}

#[derive(Serialize, JsonSchema)]
struct InboxHeaders {
    #[serde(rename = "cache-control")]
    cache_control: String,
    #[serde(rename = "x-mail-inbox-version")]
    version: String,
}

type InboxResponse<T> = HttpResponseHeaders<HttpResponseOk<T>, InboxHeaders>;

impl InboxVersion {
    fn new(revision: i64, companions: &InstallationReport) -> Self {
        Self {
            revision,
            property_review: companions.property_review,
            utility_review: companions.utility_review,
        }
    }

    fn headers(&self, instance: Option<uuid::Uuid>) -> InboxHeaders {
        InboxHeaders {
            cache_control: "no-store".into(),
            version: format!(
                "{}.{}.{}.{}",
                instance.unwrap_or_default(),
                self.revision,
                u8::from(self.property_review),
                u8::from(self.utility_review)
            ),
        }
    }
}

#[endpoint {method=GET,path="/v1/inbox/version",tags=["mail"]}]
async fn inbox_version(
    request: RequestContext<Arc<Context>>,
) -> Result<InboxResponse<InboxVersion>, HttpError> {
    administrator(&request)?;
    let context = request.context();
    let snapshot = context.store.inbox_snapshot().await?;
    let version = InboxVersion::new(snapshot.revision, &context.installation.report().await);
    let headers = version.headers(snapshot.instance_id);
    Ok(HttpResponseHeaders::new(HttpResponseOk(version), headers))
}

#[endpoint {method=GET,path="/v1/inbox",tags=["mail"]}]
async fn inbox(
    request: RequestContext<Arc<Context>>,
    query: Query<ListQuery>,
) -> Result<InboxResponse<InboxPage>, HttpError> {
    administrator(&request)?;
    let context = request.context();
    let (snapshot, page) = context.store.inbox_page(&query.into_inner()).await?;
    let version = InboxVersion::new(snapshot.revision, &context.installation.report().await);
    let headers = version.headers(snapshot.instance_id);
    Ok(HttpResponseHeaders::new(
        HttpResponseOk(InboxPage {
            utility_review: version.utility_review,
            instance_id: snapshot.instance_id,
            items: page
                .items
                .into_iter()
                .map(|item| InboxItem::new(item, version.property_review))
                .collect(),
            next_page_token: page.next_page_token,
        }),
        headers,
    ))
}

#[endpoint {method=GET,path="/v1/items/{id}",tags=["mail"]}]
async fn item_get(
    request: RequestContext<Arc<Context>>,
    path: Path<ItemPath>,
) -> Result<Private<MailItem>, HttpError> {
    administrator(&request)?;
    Ok(private(
        request.context().store.item(&path.into_inner().id).await?,
    ))
}
#[endpoint {method=GET,path="/v1/instances/{instance}/items/{id}",tags=["mail"]}]
async fn scoped_item(
    request: RequestContext<Arc<Context>>,
    path: Path<ScopedItemPath>,
) -> Result<Private<MailItem>, HttpError> {
    administrator(&request)?;
    let path = path.into_inner();
    checked_binding(request.context(), Some(path.instance)).await?;
    Ok(private(request.context().store.item(&path.id).await?))
}

#[endpoint {method=GET,path="/v1/items/{id}/events",tags=["mail"]}]
async fn item_events(
    request: RequestContext<Arc<Context>>,
    path: Path<ItemPath>,
    query: Query<EventQuery>,
) -> Result<Private<Page<Event>>, HttpError> {
    administrator(&request)?;
    let id = path.into_inner().id;
    request.context().store.item(&id).await?;
    Ok(private(
        request
            .context()
            .store
            .events(query.into_inner().after.unwrap_or(0), Some(&id))
            .await?,
    ))
}
#[endpoint {method=GET,path="/v1/events",tags=["mail"]}]
async fn events(
    request: RequestContext<Arc<Context>>,
    query: Query<EventQuery>,
) -> Result<Private<Page<Event>>, HttpError> {
    authenticate(&request)?;
    Ok(private(
        request
            .context()
            .store
            .events(query.into_inner().after.unwrap_or(0), None)
            .await?,
    ))
}
#[endpoint {method=GET,path="/v1/events/head",tags=["mail"]}]
async fn event_head(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<crate::models::EventHead>, HttpError> {
    authenticate(&request)?;
    Ok(private(request.context().store.event_head().await?))
}
async fn checked_binding(
    context: &Context,
    instance: Option<uuid::Uuid>,
) -> Result<Binding, HttpError> {
    let binding = context
        .store
        .binding()
        .await?
        .ok_or_else(|| fail(Status::CONFLICT, "location_required"))?;
    if instance.is_some_and(|expected| expected != binding.instance_id) {
        return Err(fail(Status::NOT_FOUND, "mailbox_not_found"));
    }
    Ok(binding)
}

async fn observed_item(
    context: &Context,
    id: &str,
    instance: Option<uuid::Uuid>,
) -> Result<crate::stable::ProviderItem, HttpError> {
    let binding = checked_binding(context, instance).await?;
    context.store.item(id).await?;
    context
        .stable
        .item(id, &binding.location_id)
        .await
        .map_err(provider)
}

async fn item_document(
    context: &Context,
    id: &str,
    instance: Option<uuid::Uuid>,
    kind: DocumentKind,
) -> Result<Response<Body>, HttpError> {
    let item = observed_item(context, id, instance).await?;
    let document = context
        .stable
        .document(&item, kind)
        .await
        .map_err(provider)?;
    document_response(document.bytes, document.content_type)
}

impl From<ScanError> for HttpError {
    fn from(error: ScanError) -> Self {
        match error {
            ScanError::Unbound => fail(Status::CONFLICT, "location_required"),
            ScanError::WrongMailbox => fail(Status::NOT_FOUND, "mailbox_not_found"),
            ScanError::Missing => crate::error::Error::NotFound.into(),
            ScanError::Changed => fail(Status::CONFLICT, "scan_changed"),
            ScanError::Invalid => crate::error::Error::Invalid("invalid item ID").into(),
            ScanError::Storage => HttpError::for_internal_error("mail storage unavailable".into()),
            ScanError::Provider(error) => provider(error),
            ScanError::Unavailable => HttpError::for_unavail(None, "preview_unavailable".into()),
        }
    }
}

impl From<&RevisionPath> for ScanKey {
    fn from(path: &RevisionPath) -> Self {
        Self {
            instance: path.instance,
            item: path.id.as_str().to_owned(),
            revision: path.revision.get(),
        }
    }
}

async fn revision_pdf(context: &Context, key: ScanKey) -> Result<Response<Body>, HttpError> {
    let item = key.observed(&context.store, &context.stable).await?;
    let document = context
        .stable
        .document(&item, DocumentKind::Pdf)
        .await
        .map_err(provider)?;
    key.current(&context.store).await?;
    document_response(document.bytes, document.content_type)
}

async fn revision_ocr(context: &Context, key: ScanKey) -> Result<Private<Ocr>, HttpError> {
    let item = key.observed(&context.store, &context.stable).await?;
    let pages = context.stable.ocr(&item).await.map_err(provider)?;
    key.current(&context.store).await?;
    Ok(private(pages))
}

#[endpoint {method=GET,path="/v1/instances/{instance}/items/{id}/revisions/{revision}/pdf",tags=["documents"]}]
async fn scan_original(
    request: RequestContext<Arc<Context>>,
    path: Path<RevisionPath>,
) -> Result<Response<Body>, HttpError> {
    administrator(&request)?;
    revision_pdf(request.context(), (&path.into_inner()).into()).await
}

#[endpoint {method=GET,path="/v1/instances/{instance}/items/{id}/revisions/{revision}/ocr",tags=["documents"]}]
async fn scan_ocr(
    request: RequestContext<Arc<Context>>,
    path: Path<RevisionPath>,
) -> Result<Private<Ocr>, HttpError> {
    administrator(&request)?;
    revision_ocr(request.context(), (&path.into_inner()).into()).await
}

#[endpoint {method=GET,path="/v1/instances/{instance}/items/{id}/revisions/{revision}/preview",tags=["documents"]}]
async fn scan_preview(
    request: RequestContext<Arc<Context>>,
    path: Path<RevisionPath>,
) -> Result<Response<Body>, HttpError> {
    administrator(&request)?;
    let key = (&path.into_inner()).into();
    let context = request.context();
    let page = context
        .store
        .previews()
        .page(&context.store, &context.stable, &key)
        .await
        .map_err(|error| match error {
            ScanError::Provider(_) => ScanError::Unavailable,
            other => other,
        })?;
    document_response((*page).clone(), "image/jpeg")
}

#[endpoint {method=GET,path="/v1/items/{id}/pdf",tags=["documents"]}]
async fn pdf(
    request: RequestContext<Arc<Context>>,
    path: Path<ItemPath>,
) -> Result<Response<Body>, HttpError> {
    administrator(&request)?;
    item_document(
        request.context(),
        &path.into_inner().id,
        None,
        DocumentKind::Pdf,
    )
    .await
}

#[endpoint {method=GET,path="/v1/instances/{instance}/items/{id}/pdf",tags=["documents"]}]
async fn scoped_pdf(
    request: RequestContext<Arc<Context>>,
    path: Path<ScopedItemPath>,
) -> Result<Response<Body>, HttpError> {
    administrator(&request)?;
    let path = path.into_inner();
    item_document(
        request.context(),
        &path.id,
        Some(path.instance),
        DocumentKind::Pdf,
    )
    .await
}
#[endpoint {method=GET,path="/v1/items/{id}/envelope",tags=["documents"]}]
async fn envelope(
    request: RequestContext<Arc<Context>>,
    path: Path<ItemPath>,
) -> Result<Response<Body>, HttpError> {
    administrator(&request)?;
    item_document(
        request.context(),
        &path.into_inner().id,
        None,
        DocumentKind::Envelope,
    )
    .await
}

#[endpoint {method=GET,path="/v1/instances/{instance}/items/{id}/envelope",tags=["documents"]}]
async fn scoped_envelope(
    request: RequestContext<Arc<Context>>,
    path: Path<ScopedItemPath>,
) -> Result<Response<Body>, HttpError> {
    administrator(&request)?;
    let path = path.into_inner();
    item_document(
        request.context(),
        &path.id,
        Some(path.instance),
        DocumentKind::Envelope,
    )
    .await
}

async fn scan_text(
    context: &Context,
    id: &str,
    instance: Option<uuid::Uuid>,
) -> Result<Private<Ocr>, HttpError> {
    let item = observed_item(context, id, instance).await?;
    Ok(private(context.stable.ocr(&item).await.map_err(provider)?))
}

#[endpoint {method=GET,path="/v1/items/{id}/ocr",tags=["documents"]}]
async fn ocr(
    request: RequestContext<Arc<Context>>,
    path: Path<ItemPath>,
) -> Result<Private<Ocr>, HttpError> {
    administrator(&request)?;
    scan_text(request.context(), &path.into_inner().id, None).await
}

#[endpoint {method=GET,path="/v1/instances/{instance}/items/{id}/ocr",tags=["documents"]}]
async fn scoped_ocr(
    request: RequestContext<Arc<Context>>,
    path: Path<ScopedItemPath>,
) -> Result<Private<Ocr>, HttpError> {
    administrator(&request)?;
    let path = path.into_inner();
    scan_text(request.context(), &path.id, Some(path.instance)).await
}
#[endpoint {method=GET,path="/v1/locations",tags=["installation"]}]
async fn locations(
    request: RequestContext<Arc<Context>>,
    query: Query<LocationQuery>,
) -> Result<Private<Page<Location>>, HttpError> {
    owner(&request)?;
    let query = query.into_inner();
    if query.page_token.as_ref().is_some_and(|s| s.len() > 4096) {
        return Err(fail(Status::BAD_REQUEST, "invalid_page_token"));
    }
    let connection: Connection<Location> = request
        .context()
        .stable
        .locations(query.page_token.as_deref())
        .await
        .map_err(provider)?;
    Ok(private(Page {
        items: connection.edges.into_iter().map(|e| e.node).collect(),
        next_page_token: if connection.page_info.has_next_page {
            connection.page_info.end_cursor
        } else {
            None
        },
    }))
}

#[endpoint {method=GET,path="/v1/installation/location",tags=["installation"]}]
async fn bound_location(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<Location>, HttpError> {
    owner(&request)?;
    let binding = request
        .context()
        .store
        .binding()
        .await?
        .ok_or(crate::error::Error::NotFound)?;
    Ok(private(
        request
            .context()
            .stable
            .location(&binding.location_id)
            .await
            .map_err(provider)?,
    ))
}
#[endpoint {method=POST,path="/v1/installation/location",tags=["installation"]}]
async fn select_location(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<SelectLocation>,
) -> Result<Private<Binding>, HttpError> {
    owner(&request)?;
    let location = body.into_inner().location_id;
    request
        .context()
        .stable
        .location(&location)
        .await
        .map_err(provider)?;
    Ok(private(
        request
            .context()
            .store
            .bind(request.context().environment, &location)
            .await?,
    ))
}
#[endpoint {method=GET,path="/v1/sync",tags=["sync"]}]
async fn sync_status(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<SyncStatus>, HttpError> {
    authenticate(&request)?;
    Ok(private(request.context().store.sync_status().await?))
}
#[endpoint {method=POST,path="/v1/sync",tags=["sync"]}]
async fn sync_request(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<SyncRequest>,
) -> Result<Private<SyncOperation>, HttpError> {
    administrator(&request)?;
    if request.context().store.binding().await?.is_none() {
        return Err(fail(Status::CONFLICT, "location_required"));
    }
    Ok(private(
        request
            .context()
            .store
            .enqueue(&body.into_inner().idempotency_key)
            .await?,
    ))
}
#[endpoint {method=GET,path="/v1/operations/{id}",tags=["sync"]}]
async fn operation(
    request: RequestContext<Arc<Context>>,
    path: Path<OperationPath>,
) -> Result<Private<SyncOperation>, HttpError> {
    administrator(&request)?;
    Ok(private(
        request
            .context()
            .store
            .operation(path.into_inner().id)
            .await?,
    ))
}
#[endpoint {method=GET,path="/v1/installation",tags=["installation"]}]
async fn installation(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<InstallationReport>, HttpError> {
    owner(&request)?;
    Ok(private(request.context().installation.report().await))
}
#[endpoint {method=POST,path="/v1/installation/check",tags=["installation"]}]
async fn installation_check(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<InstallationReport>, HttpError> {
    owner(&request)?;
    Ok(private(request.context().installation.report().await))
}
fn integration(request: &RequestContext<Arc<Context>>) -> Result<(), HttpError> {
    if request.context().ingress_peer.is_some()
        || !matches!(authenticate(request)?.role, Role::Integration)
    {
        return Err(fail(Status::FORBIDDEN, "integration_required"));
    }
    Ok(())
}

#[endpoint {method=GET,path="/v1/integration/utility-reviews",tags=["mail"]}]
async fn utility_queue(
    request: RequestContext<Arc<Context>>,
) -> Result<Private<crate::models::UtilityQueue>, HttpError> {
    integration(&request)?;
    let store = &request.context().store;
    Ok(private(crate::models::UtilityQueue {
        instance_id: store
            .binding()
            .await?
            .map(|binding| uuid::NonNilUuid::try_from(binding.instance_id))
            .transpose()
            .map_err(|_| crate::error::Error::Corrupt)?,
        items: store.utility_candidates().await?,
    }))
}

async fn queued_scan(context: &Context, path: &RevisionPath) -> Result<(), HttpError> {
    checked_binding(context, Some(path.instance)).await?;
    if !context
        .store
        .utility_pending(path.id.as_str(), path.revision.get())
        .await?
    {
        return Err(fail(Status::CONFLICT, "scan_not_queued"));
    }
    Ok(())
}

#[endpoint {method=GET,path="/v1/integration/utility-reviews/{instance}/{id}/{revision}/pdf",tags=["documents"]}]
async fn utility_pdf(
    request: RequestContext<Arc<Context>>,
    path: Path<RevisionPath>,
) -> Result<Response<Body>, HttpError> {
    integration(&request)?;
    let path = path.into_inner();
    let context = request.context();
    queued_scan(context, &path).await?;
    let original = revision_pdf(context, (&path).into()).await?;
    queued_scan(context, &path).await?;
    Ok(original)
}

#[endpoint {method=GET,path="/v1/integration/utility-reviews/{instance}/{id}/{revision}/ocr",tags=["documents"]}]
async fn utility_ocr(
    request: RequestContext<Arc<Context>>,
    path: Path<RevisionPath>,
) -> Result<Private<Ocr>, HttpError> {
    integration(&request)?;
    let path = path.into_inner();
    let context = request.context();
    queued_scan(context, &path).await?;
    let pages = revision_ocr(context, (&path).into()).await?;
    queued_scan(context, &path).await?;
    Ok(pages)
}

#[endpoint {method=POST,path="/v1/integration/utility-reviews/{instance}/{id}/{revision}",tags=["mail"]}]
async fn utility_finish(
    request: RequestContext<Arc<Context>>,
    path: Path<RevisionPath>,
    body: TypedBody<crate::models::UtilityDecision>,
) -> Result<HttpResponseUpdatedNoContent, HttpError> {
    integration(&request)?;
    let path = path.into_inner();
    ScanKey::from(&path)
        .current(&request.context().store)
        .await?;
    request
        .context()
        .store
        .finish_utility(path.id.as_str(), path.revision.get(), body.into_inner())
        .await?;
    Ok(HttpResponseUpdatedNoContent())
}

#[endpoint {method=POST,path="/v1/integration/presence",tags=["installation"]}]
async fn presence(
    request: RequestContext<Arc<Context>>,
    body: TypedBody<PresenceReport>,
) -> Result<HttpResponseUpdatedNoContent, HttpError> {
    integration(&request)?;
    request
        .context()
        .installation
        .record(body.into_inner())
        .await?;
    Ok(HttpResponseUpdatedNoContent())
}

fn document_response(
    bytes: Vec<u8>,
    content_type: &'static str,
) -> Result<Response<Body>, HttpError> {
    Response::builder()
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .header("referrer-policy", "no-referrer")
        .header("content-security-policy", "default-src 'none'; sandbox")
        .body(Body::from(bytes))
        .map_err(|_| HttpError::for_internal_error("response unavailable".into()))
}
fn static_response(
    content: String,
    content_type: &'static str,
) -> Result<Response<Body>, HttpError> {
    static_response_with_cache(content, content_type, "no-store")
}

fn app_asset(
    request: &RequestContext<Arc<Context>>,
    content: &'static str,
    mime: &'static str,
) -> Result<Response<Body>, HttpError> {
    ingress_access(request)?;
    static_response_with_cache(
        content,
        mime,
        ha_app_ui::cache_control_for(env!("HA_APP_ASSET_ID"), request.request.uri().query()),
    )
}

fn static_response_with_cache(
    content: impl Into<Body>,
    content_type: &'static str,
    cache_control: &'static str,
) -> Result<Response<Body>, HttpError> {
    Response::builder().header("content-type",content_type).header("cache-control", cache_control).header("content-security-policy","default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' blob:; frame-src blob:; object-src 'none'; base-uri 'self'; form-action 'self'; frame-ancestors 'self'").header("x-content-type-options","nosniff").header("referrer-policy","no-referrer").body(content.into()).map_err(|_|HttpError::for_internal_error("response unavailable".into()))
}
#[endpoint {method=GET,path="/",tags=["web"]}]
async fn index(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    let base = if request.context().ingress_peer.is_some() {
        header(&request, "x-ingress-path").unwrap_or("")
    } else {
        ""
    };
    if !base.is_empty()
        && (!base.starts_with('/')
            || base.starts_with("//")
            || base.len() > 2048
            || !base
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-')))
    {
        return Err(fail(Status::BAD_REQUEST, "invalid_ingress_path"));
    }
    static_response(
        ha_app_ui::web_asset!("index.html")
            .replace("__MAIL_BASE__", &format!("{}/", base.trim_end_matches('/'))),
        "text/html; charset=utf-8",
    )
}
#[endpoint {method=GET,path="/app.js",tags=["web"]}]
async fn script(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    app_asset(
        &request,
        ha_app_ui::web_asset!("app.js"),
        "text/javascript; charset=utf-8",
    )
}
#[endpoint {method=GET,path="/app-kit.js",tags=["web"]}]
async fn kit_script(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    static_response_with_cache(
        ha_app_ui::SCRIPT,
        "text/javascript; charset=utf-8",
        ha_app_ui::asset_cache_control(request.request.uri().query()),
    )
}
#[endpoint {method=GET,path="/app-kit.css",tags=["web"]}]
async fn kit_style(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    static_response_with_cache(
        ha_app_ui::STYLESHEET,
        "text/css; charset=utf-8",
        ha_app_ui::asset_cache_control(request.request.uri().query()),
    )
}
#[endpoint {method=GET,path="/shell.js",tags=["web"]}]
async fn shell_script(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    app_asset(
        &request,
        ha_app_ui::web_asset!("shell.js"),
        "text/javascript; charset=utf-8",
    )
}
#[endpoint {method=GET,path="/style.css",tags=["web"]}]
async fn style(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    app_asset(
        &request,
        ha_app_ui::web_asset!("style.css"),
        "text/css; charset=utf-8",
    )
}
#[endpoint {method=GET,path="/brand.svg",tags=["web"]}]
async fn brand(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    app_asset(
        &request,
        ha_app_ui::web_asset!("brand.svg"),
        "image/svg+xml",
    )
}
#[endpoint {method=GET,path="/openapi.json",tags=["system"]}]
async fn schema(request: RequestContext<Arc<Context>>) -> Result<Response<Body>, HttpError> {
    ingress_access(&request)?;
    static_response(
        serde_json::to_string(
            &openapi().map_err(|_| HttpError::for_internal_error("schema unavailable".into()))?,
        )
        .map_err(|_| HttpError::for_internal_error("schema unavailable".into()))?,
        "application/json",
    )
}
pub fn description() -> Result<ApiDescription<Arc<Context>>> {
    let mut api = ApiDescription::new();
    let endpoints: [dropshot::ApiEndpoint<Arc<Context>>; 41] = [
        health.into(),
        system.into(),
        summary.into(),
        items_list.into(),
        inbox.into(),
        inbox_version.into(),
        item_get.into(),
        scoped_item.into(),
        scoped_pdf.into(),
        scan_preview.into(),
        scan_original.into(),
        scan_ocr.into(),
        scoped_envelope.into(),
        scoped_ocr.into(),
        item_events.into(),
        events.into(),
        event_head.into(),
        pdf.into(),
        envelope.into(),
        ocr.into(),
        locations.into(),
        bound_location.into(),
        select_location.into(),
        sync_status.into(),
        sync_request.into(),
        operation.into(),
        installation.into(),
        installation_check.into(),
        presence.into(),
        utility_queue.into(),
        utility_ocr.into(),
        utility_pdf.into(),
        utility_finish.into(),
        index.into(),
        script.into(),
        kit_script.into(),
        kit_style.into(),
        shell_script.into(),
        style.into(),
        brand.into(),
        schema.into(),
    ];
    for endpoint in endpoints {
        api.register(endpoint).context("register API endpoint")?;
    }
    Ok(api)
}
pub fn openapi() -> Result<serde_json::Value> {
    description()?.openapi("Mail API",semver::Version::parse(env!("CARGO_PKG_VERSION"))?).description("Location-bound physical mail snapshots, documents, and GET-only synchronization. Stable credentials remain server-side. Physical mail actions are not implemented.").json().map_err(Into::into)
}
pub fn start(bind: SocketAddr, context: Arc<Context>) -> Result<HttpServer<Arc<Context>>> {
    HttpServerStarter::new(
        &ConfigDropshot {
            bind_address: bind,
            default_request_body_max_bytes: 16 * 1024,
            default_handler_task_mode: dropshot::HandlerTaskMode::Detached,
            ..Default::default()
        },
        description()?,
        context,
        &crate::logging::logger(),
    )
    .map_err(|_| anyhow::anyhow!("start HTTP listener"))
    .map(HttpServerStarter::start)
}
