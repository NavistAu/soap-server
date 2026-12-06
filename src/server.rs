// ServerBuilder + SoapService — integration layer composing all components.
// Produces an axum::Router serving SOAP 1.2 requests.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, MatchedPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use bytes::Bytes;
use chrono::Utc;
use tokio::sync::Mutex;

use crate::dispatch::{self, DispatchError, DispatchTable};
use crate::envelope::{
    parse_content_type, parse_envelope, response_content_type, serialize_envelope, HeaderBlock,
};
use crate::fault::{NotUnderstoodHeader, SoapFault};
use crate::handler::SoapHandler;
use crate::http_digest::{
    validate_digest_authorization, www_authenticate_header, HttpDigestNonceStore,
};
use crate::qname::QName;
use crate::wsdl::definitions::SoapVersion;
use crate::wsdl::resolver::{
    resolve_wsdl, rewrite_wsdl_address, rewrite_wsdl_address_for_service, WsdlLoader,
};
use crate::wssec::{
    nonce_cache::RotatingNonceCache, timestamp::validate_security_timestamp,
    username_token::validate_username_token,
};
use crate::xsd::types::TypeRegistry;

/// Default timestamp tolerance in seconds (±300s).
const DEFAULT_TIMESTAMP_TOLERANCE_SECS: i64 = 300;
/// Default maximum request body size: 2 MiB.
const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const SOAP12_ENV_NS: &str = "http://www.w3.org/2003/05/soap-envelope";

/// Authentication function type: takes a username and returns the stored plaintext password if valid.
type AuthFn = Option<Arc<dyn Fn(&str) -> Option<String> + Send + Sync + 'static>>;
/// Per-operation authorization callback: `(username, operation_name) -> Result<(), SoapFault>`.
type AuthzFn = Option<Arc<dyn Fn(&str, &str) -> Result<(), SoapFault> + Send + Sync + 'static>>;

// ── ServerBuilder ─────────────────────────────────────────────────────────────

/// Builder for a SoapService. Accumulates WSDL source, handlers, auth config, and routing.
pub struct ServerBuilder {
    wsdl_bytes: Option<Vec<u8>>,
    wsdl_path: Option<std::path::PathBuf>,
    custom_loader: Option<Arc<dyn WsdlLoader>>,
    handlers: HashMap<String, Arc<dyn SoapHandler>>,
    default_handler: Option<Arc<dyn SoapHandler>>,
    auth_fn: AuthFn,
    authz_fn: AuthzFn,
    http_digest_realm: Option<String>,
    auth_bypass: HashSet<String>,
    mount_path: String,
    timestamp_tolerance_secs: i64,
    max_body_bytes: usize,
    require_soap12: bool,
    understood_headers: HashSet<(Option<String>, String)>,
}

impl ServerBuilder {
    fn new() -> Self {
        Self {
            wsdl_bytes: None,
            wsdl_path: None,
            custom_loader: None,
            handlers: HashMap::new(),
            default_handler: None,
            auth_fn: None,
            authz_fn: None,
            http_digest_realm: None,
            auth_bypass: HashSet::new(),
            mount_path: "/soap".to_string(),
            timestamp_tolerance_secs: DEFAULT_TIMESTAMP_TOLERANCE_SECS,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            require_soap12: false,
            understood_headers: HashSet::new(),
        }
    }

    /// Load WSDL from the given file path at build time.
    pub fn from_wsdl_file(path: impl Into<std::path::PathBuf>) -> Self {
        let mut builder = Self::new();
        builder.wsdl_path = Some(path.into());
        builder
    }

    /// Use the provided WSDL bytes directly (no file I/O).
    /// For WSDLs with external imports, use `from_wsdl_file` or `from_wsdl_bytes_with_loader`.
    pub fn from_wsdl_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        let mut builder = Self::new();
        builder.wsdl_bytes = Some(bytes.into());
        builder
    }

    /// Use the provided WSDL bytes with a custom loader for resolving external imports.
    /// The loader is invoked for any `wsdl:import` or `xs:import` location strings.
    pub fn from_wsdl_bytes_with_loader(
        bytes: impl Into<Vec<u8>>,
        loader: impl WsdlLoader + 'static,
    ) -> Self {
        let mut builder = Self::new();
        builder.wsdl_bytes = Some(bytes.into());
        builder.custom_loader = Some(Arc::new(loader));
        builder
    }

    /// Register a handler for the named WSDL operation.
    pub fn handler(mut self, operation: impl Into<String>, handler: impl SoapHandler) -> Self {
        self.handlers.insert(operation.into(), Arc::new(handler));
        self
    }

    /// Register a catch-all handler invoked for any WSDL operation without a specific handler.
    /// When set, `build()` will not return `UnregisteredOperation` for unhandled operations.
    pub fn default_handler(mut self, handler: impl SoapHandler) -> Self {
        self.default_handler = Some(Arc::new(handler));
        self
    }

    /// Configure credential lookup, enabling WS-Security enforcement. The closure is called
    /// with a username and must return the stored password (plaintext) for that user, or
    /// `None` if the user does not exist.
    ///
    /// If `auth` is never called, the server runs **unauthenticated**: WS-Security headers
    /// are not required or validated on any operation. Calling `auth` enables WS-Security
    /// enforcement on all non-bypassed operations (see [`auth_bypass`](Self::auth_bypass)).
    pub fn auth<F>(mut self, f: F) -> Self
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        self.auth_fn = Some(Arc::new(f));
        self
    }

    /// Mark the named operations as auth-bypassed (no WS-Security header required).
    /// Accepts any iterable of string-like values.
    pub fn auth_bypass<I, S>(mut self, ops: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for op in ops {
            self.auth_bypass.insert(op.into());
        }
        self
    }

    /// Override the mount path (default: "/soap").
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.mount_path = path.into();
        self
    }

    /// Override the WS-Security timestamp tolerance in seconds (default: 300).
    pub fn timestamp_tolerance_secs(mut self, secs: i64) -> Self {
        self.timestamp_tolerance_secs = secs;
        self
    }

    /// Set the maximum allowed request body size in bytes (default: 2 MiB).
    ///
    /// Requests whose body exceeds this limit are rejected before XML parsing
    /// begins, preventing memory exhaustion from oversized payloads.
    pub fn max_body_bytes(mut self, bytes: usize) -> Self {
        self.max_body_bytes = bytes;
        self
    }

    /// Enforce SOAP 1.2 exclusively (rejects SOAP 1.1 requests with a SOAP 1.2
    /// `env:VersionMismatch` fault and `<env:Upgrade>` header).
    pub fn require_soap12(mut self) -> Self {
        self.require_soap12 = true;
        self
    }

    /// Enable HTTP Digest Authentication (RFC 2617 / RFC 7616) alongside WS-Security using
    /// the given realm string (e.g., `"ONVIF"`). Uses the same credential lookup configured
    /// via [`auth`](Self::auth).
    pub fn http_digest_realm(mut self, realm: impl Into<String>) -> Self {
        self.http_digest_realm = Some(realm.into());
        self
    }

    /// Configure a per-operation authorization callback invoked after a user has been
    /// authenticated (via WS-Security or HTTP Digest). Receives `(username, operation_name)`
    /// and returns `Ok(())` to allow or `Err(SoapFault)` to reject (e.g. ONVIF `ter:NotAuthorized`).
    pub fn operation_authorizer<F>(mut self, f: F) -> Self
    where
        F: Fn(&str, &str) -> Result<(), SoapFault> + Send + Sync + 'static,
    {
        self.authz_fn = Some(Arc::new(f));
        self
    }

    /// Register a SOAP header QName `(namespace, local_name)` as understood by this service
    /// so incoming headers with `mustUnderstand="1"` / `"true"` are permitted through to handlers.
    pub fn understood_header(
        mut self,
        namespace: impl Into<String>,
        local_name: impl Into<String>,
    ) -> Self {
        self.understood_headers
            .insert((Some(namespace.into()), local_name.into()));
        self
    }

    /// Build the SoapService, resolving the WSDL and building the dispatch table.
    /// Returns an error if the WSDL cannot be resolved or the dispatch table is inconsistent.
    pub fn build(self) -> Result<SoapService, BuildError> {
        // Step 1: Load WSDL bytes, preserving the file path for loader selection.
        let (wsdl_bytes, wsdl_file_path) = match (self.wsdl_bytes, self.wsdl_path) {
            (Some(bytes), _) => (bytes, None),
            (None, Some(path)) => {
                let bytes = std::fs::read(&path).map_err(|e| BuildError::WsdlIo(e.to_string()))?;
                (bytes, Some(path))
            }
            (None, None) => return Err(BuildError::MissingWsdl),
        };

        // Step 2: Resolve WSDL (pass 1 + pass 2).
        // Loader selection priority:
        //   1. custom_loader (explicitly provided via from_wsdl_bytes_with_loader)
        //   2. FileWsdlLoader (when loaded from a file path)
        //   3. NoOpLoader (embedded bytes — imports unsupported)
        let mut visited = HashSet::new();
        let resolved = if let Some(ref loader) = self.custom_loader {
            resolve_wsdl(&wsdl_bytes, loader.as_ref(), &mut visited)
                .map_err(|e| BuildError::WsdlParse(e.to_string()))?
        } else if let Some(ref path) = wsdl_file_path {
            let base_dir = path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .to_path_buf();
            let loader = FileWsdlLoader { base_dir };
            resolve_wsdl(&wsdl_bytes, &loader, &mut visited)
                .map_err(|e| BuildError::WsdlParse(e.to_string()))?
        } else {
            let loader = NoOpLoader;
            resolve_wsdl(&wsdl_bytes, &loader, &mut visited)
                .map_err(|e| BuildError::WsdlParse(e.to_string()))?
        };

        // Step 3: Build dispatch table(s).
        // If WSDL has multiple services, build per-service dispatch tables.
        // Otherwise, build a single dispatch table for backward compatibility.
        let service_names: Vec<String> = resolved.definition.services.keys().cloned().collect();
        let is_multi_service = service_names.len() > 1;

        let (dispatch_table, service_tables, service_path_names) = if is_multi_service {
            // Multi-service mode: build one table per service, mount at per-service path.
            // The handlers HashMap is shared across services — each service only uses the
            // handlers for operations it owns. We clone handlers for each service.
            let mut service_tables: HashMap<String, Arc<DispatchTable>> = HashMap::new();
            let mut service_path_names: HashMap<String, String> = HashMap::new();
            let mut all_ops_in_all_services: HashSet<String> = HashSet::new();

            // First pass: collect which ops belong to each service.
            for svc_name in &service_names {
                let svc = resolved
                    .definition
                    .services
                    .get(svc_name)
                    .ok_or_else(|| BuildError::UnknownService(svc_name.clone()))?;
                for port in &svc.ports {
                    let binding_local = &port.binding.local_name;
                    if let Some(binding) = resolved.definition.bindings.get(binding_local) {
                        for binding_op in &binding.operations {
                            all_ops_in_all_services.insert(binding_op.name.clone());
                        }
                    }
                }
            }

            // Verify no handlers registered for unknown operations.
            for handler_name in self.handlers.keys() {
                if !all_ops_in_all_services.contains(handler_name) {
                    return Err(BuildError::UnknownOperation(handler_name.clone()));
                }
            }

            for svc_name in &service_names {
                let svc = resolved
                    .definition
                    .services
                    .get(svc_name)
                    .ok_or_else(|| BuildError::UnknownService(svc_name.clone()))?;

                // Collect ops for this service and build handlers subset.
                let mut svc_op_names: Vec<String> = Vec::new();
                for port in &svc.ports {
                    let binding_local = &port.binding.local_name;
                    if let Some(binding) = resolved.definition.bindings.get(binding_local) {
                        for binding_op in &binding.operations {
                            svc_op_names.push(binding_op.name.clone());
                        }
                    }
                }

                // Build handlers for this service only.
                let mut svc_handlers: HashMap<String, Arc<dyn SoapHandler>> = HashMap::new();
                for op_name in &svc_op_names {
                    if let Some(h) = self.handlers.get(op_name) {
                        svc_handlers.insert(op_name.clone(), h.clone());
                    }
                }

                let table = dispatch::build_dispatch_table_for_service(
                    svc_name,
                    &resolved,
                    svc_handlers,
                    &self.auth_bypass,
                    self.default_handler.clone(),
                )
                .map_err(|e| match e {
                    DispatchError::UnregisteredOperation(op) => {
                        BuildError::UnregisteredOperation(op)
                    }
                    DispatchError::UnknownOperation(op) => BuildError::UnknownOperation(op),
                    DispatchError::UnresolvableInputType { op, element, type_ref } => {
                        BuildError::WsdlParse(format!(
                            "Operation '{op}' input element '{element}' references unresolvable type '{type_ref}'"
                        ))
                    }
                })?;

                // Derive the route path from the first port's address.
                let path = svc
                    .ports
                    .first()
                    .map(|p| extract_path_from_url(&p.address))
                    .unwrap_or_else(|| format!("/{}", svc_name.to_lowercase()));

                service_path_names.insert(path.clone(), svc_name.clone());
                service_tables.insert(path, Arc::new(table));
            }

            // Build a combined table for the dispatch_table field (used for single-route fallback).
            // Use the first service's table as the primary — in multi-service mode,
            // routing uses service_tables exclusively.
            let first_table = service_tables
                .values()
                .next()
                .cloned()
                .unwrap_or_else(|| Arc::new(DispatchTable::empty()));

            (first_table, service_tables, service_path_names)
        } else {
            // Single-service mode: build one dispatch table, no per-service tables.
            let table = dispatch::build_dispatch_table(
                &resolved,
                self.handlers,
                &self.auth_bypass,
                self.default_handler,
            )
            .map_err(|e| match e {
                DispatchError::UnregisteredOperation(op) => BuildError::UnregisteredOperation(op),
                DispatchError::UnknownOperation(op) => BuildError::UnknownOperation(op),
                DispatchError::UnresolvableInputType { op, element, type_ref } => {
                    BuildError::WsdlParse(format!(
                        "Operation '{op}' input element '{element}' references unresolvable type '{type_ref}'"
                    ))
                }
            })?;
            (Arc::new(table), HashMap::new(), HashMap::new())
        };

        let type_registry = Arc::new(resolved.type_registry);
        // Nonce cache half-window must be at least 2 * timestamp_tolerance_secs so that
        // any nonce accepted within the ±tolerance freshness window is retained for at least
        // the entire window (preventing replay after early bucket rotation).
        let nonce_half_window = ((self.timestamp_tolerance_secs.max(1) as u64) * 2).max(1);

        Ok(SoapService {
            dispatch_table,
            service_tables,
            service_path_names,
            type_registry,
            wsdl_raw: Arc::new(wsdl_bytes),
            auth_fn: self.auth_fn,
            authz_fn: self.authz_fn,
            http_digest_realm: self.http_digest_realm,
            nonce_cache: Arc::new(Mutex::new(RotatingNonceCache::new(nonce_half_window))),
            digest_nonce_store: Arc::new(Mutex::new(HttpDigestNonceStore::default())),
            timestamp_tolerance_secs: self.timestamp_tolerance_secs,
            mount_path: self.mount_path,
            max_body_bytes: self.max_body_bytes,
            require_soap12: self.require_soap12,
            understood_headers: self.understood_headers,
        })
    }
}

// ── Build errors ──────────────────────────────────────────────────────────────

/// Errors that can occur during ServerBuilder::build().
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("No WSDL source provided — call from_wsdl_bytes() or from_wsdl_file()")]
    MissingWsdl,
    #[error("Failed to read WSDL file: {0}")]
    WsdlIo(String),
    #[error("Failed to parse or resolve WSDL: {0}")]
    WsdlParse(String),
    #[error("WSDL operation '{0}' has no registered handler")]
    UnregisteredOperation(String),
    #[error("Registered handler '{0}' has no matching WSDL operation")]
    UnknownOperation(String),
    #[error("WSDL service '{0}' not found in resolved definition")]
    UnknownService(String),
}

// ── WSDL loader (no-op for embedded/self-contained WSDLs) ────────────────────

struct NoOpLoader;

impl WsdlLoader for NoOpLoader {
    fn load(&self, location: &str) -> Result<Vec<u8>, crate::wsdl::parser::WsdlError> {
        Err(crate::wsdl::parser::WsdlError::MalformedXml(format!(
            "External WSDL import '{location}' not supported in embedded mode"
        )))
    }
}

/// A WsdlLoader that resolves import locations relative to a base directory on the filesystem.
/// Used automatically when ServerBuilder::from_wsdl_file() is called.
pub struct FileWsdlLoader {
    base_dir: std::path::PathBuf,
}

impl WsdlLoader for FileWsdlLoader {
    fn load(&self, location: &str) -> Result<Vec<u8>, crate::wsdl::parser::WsdlError> {
        // Resolve the location relative to the base directory, normalizing ".." components.
        let raw_path = self.base_dir.join(location);
        let path = normalize_path(&raw_path);
        std::fs::read(&path).map_err(|e| {
            crate::wsdl::parser::WsdlError::MalformedXml(format!(
                "Failed to load WSDL import '{location}' from '{}': {e}",
                path.display()
            ))
        })
    }
}

/// Normalize a path by resolving ".." components without requiring the path to exist.
/// This is needed because std::fs::canonicalize requires the path to exist on disk.
fn normalize_path(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => {
                normalized.push(other);
            }
        }
    }
    normalized
}

/// Extract the path component from a URL string (e.g., "http://host/soap/ServiceA" → "/soap/ServiceA").
/// Falls back to "/" if the URL has no path.
fn extract_path_from_url(url: &str) -> String {
    if let Some(after_scheme) = url.split_once("://").map(|x| x.1) {
        if let Some(slash_pos) = after_scheme.find('/') {
            return after_scheme[slash_pos..].to_string();
        }
        return "/".to_string();
    }
    if url.starts_with('/') {
        url.to_string()
    } else {
        format!("/{url}")
    }
}

// ── SoapService ───────────────────────────────────────────────────────────────

/// A fully configured SOAP service that can be converted into an axum Router.
pub struct SoapService {
    dispatch_table: Arc<DispatchTable>,
    /// Per-service dispatch tables keyed by route path.
    /// Non-empty when the WSDL has multiple services (multi-service mode).
    /// Empty in single-service mode (backward-compat).
    service_tables: HashMap<String, Arc<DispatchTable>>,
    /// Maps route path → WSDL service name (for per-service WSDL address rewriting).
    /// Non-empty only in multi-service mode.
    service_path_names: HashMap<String, String>,
    type_registry: Arc<TypeRegistry>,
    wsdl_raw: Arc<Vec<u8>>,
    auth_fn: AuthFn,
    authz_fn: AuthzFn,
    http_digest_realm: Option<String>,
    nonce_cache: Arc<Mutex<RotatingNonceCache>>,
    digest_nonce_store: Arc<Mutex<HttpDigestNonceStore>>,
    timestamp_tolerance_secs: i64,
    mount_path: String,
    max_body_bytes: usize,
    require_soap12: bool,
    understood_headers: HashSet<(Option<String>, String)>,
}

impl std::fmt::Debug for SoapService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoapService")
            .field("mount_path", &self.mount_path)
            .finish_non_exhaustive()
    }
}

impl SoapService {
    /// Convert this service into an axum Router with POST (SOAP) and GET (?wsdl) routes.
    /// The returned Router is composable with Router::merge().
    ///
    /// In multi-service mode: registers one POST route per service path (from service_tables).
    /// In single-service mode: registers a single POST + GET route at mount_path (backward-compat).
    pub fn into_router(self) -> Router {
        let max_body = self.max_body_bytes;
        if !self.service_tables.is_empty() {
            // Multi-service mode: each service gets its own POST + GET (?wsdl) route.
            let state = Arc::new(self);
            let mut router = Router::new();
            // Collect (path, table, service_name) triples before entering the loop to
            // avoid holding immutable borrows on `state` while we call `state.clone()`.
            let routes: Vec<(String, Arc<DispatchTable>, String)> = state
                .service_tables
                .iter()
                .map(|(path, table)| {
                    let svc_name = state
                        .service_path_names
                        .get(path)
                        .cloned()
                        .unwrap_or_default();
                    (path.clone(), table.clone(), svc_name)
                })
                .collect();
            for (path, table, service_name) in routes {
                let route_state = SoapServiceRoute {
                    svc: state.clone(),
                    table,
                    service_name,
                };
                router = router.route(
                    &path,
                    post(soap_post_handler_for_route)
                        .get(wsdl_get_handler_for_route)
                        .with_state(route_state),
                );
            }
            router.layer(DefaultBodyLimit::max(max_body))
        } else {
            // Single-service mode: single route (backward-compat).
            let mount_path = self.mount_path.clone();
            let state = Arc::new(self);
            Router::new()
                .route(&mount_path, post(soap_post_handler).get(wsdl_get_handler))
                .with_state(state)
                .layer(DefaultBodyLimit::max(max_body))
        }
    }
}

/// Thin wrapper for per-service route state in multi-service mode.
#[derive(Clone)]
struct SoapServiceRoute {
    svc: Arc<SoapService>,
    table: Arc<DispatchTable>,
    /// The WSDL service name this route belongs to (used for per-service WSDL address rewriting).
    service_name: String,
}

// ── Helper: return a spec-compliant SOAP fault response ───────────────────────

fn fault_response(fault: SoapFault, version: crate::wsdl::definitions::SoapVersion) -> Response {
    let status = StatusCode::from_u16(fault.http_status_code(&version))
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = fault.to_xml_bytes_versioned(&version);
    let ct = response_content_type(&version);
    (status, [("Content-Type", ct)], bytes).into_response()
}

// ── Helper: extract optional QName of the first element in body_element bytes ─

fn extract_body_qname_opt(body_bytes: &[u8]) -> Result<Option<QName>, SoapFault> {
    if body_bytes.is_empty() {
        return Ok(None);
    }
    use quick_xml::events::Event;
    use quick_xml::NsReader;

    let mut reader = NsReader::from_reader(body_bytes);
    reader.config_mut().trim_text(true);

    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| SoapFault::sender(format!("XML parse error in body: {e}")))?
        {
            (_, Event::Eof) => return Ok(None),
            (resolved_ns, Event::Start(e)) | (resolved_ns, Event::Empty(e)) => {
                let local = std::str::from_utf8(e.local_name().as_ref())
                    .map_err(|e| SoapFault::sender(format!("Invalid UTF-8 in element name: {e}")))?
                    .to_string();
                let ns = match resolved_ns {
                    quick_xml::name::ResolveResult::Bound(ns) => std::str::from_utf8(ns.0)
                        .map_err(|e| SoapFault::sender(format!("Invalid UTF-8 in namespace: {e}")))?
                        .to_string(),
                    _ => String::new(),
                };
                if ns.is_empty() {
                    return Ok(Some(QName::local(&local)));
                } else {
                    return Ok(Some(QName::new(&ns, &local)));
                }
            }
            _ => {}
        }
    }
}

// ── Helper: select wsse:Security header per OASIS WS-Security Core §5 ─────────

/// WS-Security namespace URI.
const WSSE_NS: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";

/// Find the `<wsse:Security>` header block targeted at this SOAP node, enforcing
/// OASIS WS-Security Core §5:
/// - Reject multiple `<wsse:Security>` headers with the same `role`/`actor` (`wsse:InvalidSecurity`).
/// - Ignore headers targeting `.../role/none` or a different intermediary role.
fn select_security_header<'a>(
    header_blocks: &'a [HeaderBlock],
    version: &SoapVersion,
) -> Result<Option<&'a HeaderBlock>, SoapFault> {
    let mut seen_roles: HashSet<Option<&str>> = HashSet::new();
    let mut targeted: Option<&'a HeaderBlock> = None;

    for block in header_blocks {
        if block.local_name == "Security" && block.namespace.as_deref() == Some(WSSE_NS) {
            let role_key = block.role_or_actor.as_deref();
            if !seen_roles.insert(role_key) {
                return Err(SoapFault::wsse(
                    "InvalidSecurity",
                    "Multiple wsse:Security headers with the same role/actor",
                ));
            }
            if !block.is_role_none() && block.targets_ultimate_receiver(version) {
                if targeted.is_some() {
                    return Err(SoapFault::wsse(
                        "InvalidSecurity",
                        "Multiple wsse:Security headers targeted at this node",
                    ));
                }
                targeted = Some(block);
            }
        }
    }

    Ok(targeted)
}

// ── Unified SOAP POST pipeline (single-service & multi-service) ───────────────

async fn handle_soap_post(
    svc: &SoapService,
    table: &DispatchTable,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Step 1: Parse Content-Type (HTTP 415 on unsupported media type or charset).
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let parsed_ct = match parse_content_type(content_type) {
        Ok(ct) => ct,
        Err(_) => return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response(),
    };

    if svc.require_soap12 && parsed_ct.soap_version != SoapVersion::Soap12 {
        return fault_response(
            SoapFault::version_mismatch().with_upgrade_envelopes(vec![SOAP12_ENV_NS.to_string()]),
            SoapVersion::Soap12,
        );
    }

    // Step 2: Parse SOAP envelope.
    let envelope = match parse_envelope(&body) {
        Ok(e) => e,
        Err(fault) => return fault_response(fault, parsed_ct.soap_version),
    };

    // Verify Content-Type SOAP version matches Envelope namespace.
    if envelope.soap_version != parsed_ct.soap_version {
        let mut fault = SoapFault::version_mismatch();
        if svc.require_soap12 {
            fault = fault.with_upgrade_envelopes(vec![SOAP12_ENV_NS.to_string()]);
        }
        return fault_response(fault, parsed_ct.soap_version);
    }

    if svc.require_soap12 && envelope.soap_version != SoapVersion::Soap12 {
        return fault_response(
            SoapFault::version_mismatch().with_upgrade_envelopes(vec![SOAP12_ENV_NS.to_string()]),
            SoapVersion::Soap12,
        );
    }

    // Step 3: Extract optional body first-child QName.
    let body_qname = match extract_body_qname_opt(&envelope.body_element) {
        Ok(q) => q,
        Err(fault) => return fault_response(fault, envelope.soap_version.clone()),
    };

    // Step 4: Determine action (SOAP 1.2 Content-Type action param; SOAP 1.1 SOAPAction header).
    let header_soap_action = headers
        .get("soapaction")
        .or_else(|| headers.get("SOAPAction"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim_matches('"'));

    let effective_action = match envelope.soap_version {
        SoapVersion::Soap12 => parsed_ct.action.as_deref().or(header_soap_action),
        SoapVersion::Soap11 => header_soap_action,
    };

    let entry = match dispatch::route_optional(table, body_qname.as_ref(), effective_action) {
        Ok(e) => e,
        Err(fault) => return fault_response(fault, envelope.soap_version.clone()),
    };

    // Step 5: WS-Security header selection & validation.
    let security_block =
        match select_security_header(&envelope.header_blocks, &envelope.soap_version) {
            Ok(b) => b,
            Err(fault) => return fault_response(fault, envelope.soap_version.clone()),
        };

    let mut wsse_understood = false;
    let mut authenticated_user: Option<String> = None;

    if let (true, Some(auth_fn)) = (entry.auth_required, svc.auth_fn.as_ref()) {
        if let Some(sec) = security_block {
            let mut nonce_cache = svc.nonce_cache.lock().await;
            let now = Utc::now();
            match validate_username_token(
                &sec.raw,
                auth_fn.as_ref(),
                &mut nonce_cache,
                svc.timestamp_tolerance_secs,
                now,
            ) {
                Ok(username) => {
                    authenticated_user = Some(username);
                    wsse_understood = true;
                }
                Err(fault) => return fault_response(fault, envelope.soap_version.clone()),
            }
        } else if let (Some(realm), Some(auth_hdr)) = (
            svc.http_digest_realm.as_deref(),
            headers.get("authorization").and_then(|v| v.to_str().ok()),
        ) {
            let mut store = svc.digest_nonce_store.lock().await;
            match validate_digest_authorization(
                auth_hdr,
                "POST",
                realm,
                auth_fn.as_ref(),
                &mut store,
            ) {
                Ok(username) => {
                    authenticated_user = Some(username);
                }
                Err(failure) => {
                    let fresh_nonce = store.issue_nonce();
                    let www_auth = www_authenticate_header(realm, &fresh_nonce, failure.stale);
                    let fault = SoapFault::wsse(
                        "FailedAuthentication",
                        "HTTP Digest authentication failed",
                    )
                    .with_http_status(401);
                    let mut resp = fault_response(fault, envelope.soap_version.clone());
                    if let Ok(val) = axum::http::HeaderValue::from_str(&www_auth) {
                        resp.headers_mut()
                            .insert(axum::http::header::WWW_AUTHENTICATE, val);
                    }
                    return resp;
                }
            }
        } else {
            let mut resp = fault_response(
                SoapFault::wsse(
                    "InvalidSecurity",
                    "WS-Security header required but not provided",
                ),
                envelope.soap_version.clone(),
            );
            if let Some(realm) = svc.http_digest_realm.as_deref() {
                let mut store = svc.digest_nonce_store.lock().await;
                let fresh_nonce = store.issue_nonce();
                let www_auth = www_authenticate_header(realm, &fresh_nonce, false);
                if let Ok(val) = axum::http::HeaderValue::from_str(&www_auth) {
                    resp.headers_mut()
                        .insert(axum::http::header::WWW_AUTHENTICATE, val);
                }
            }
            return resp;
        }
    } else if let Some(sec) = security_block {
        // Even on auth-bypassed operations, if a targeted <wsse:Security> header is present
        // and auth is configured (or mustUnderstand is set), validate any <wsu:Timestamp>
        // and mark it understood when auth is enabled.
        if svc.auth_fn.is_some() {
            let now = Utc::now();
            if let Err(fault) =
                validate_security_timestamp(&sec.raw, now, svc.timestamp_tolerance_secs)
            {
                return fault_response(fault, envelope.soap_version.clone());
            }
            wsse_understood = true;
        }
    }

    // Step 5b: Per-operation authorization (e.g. ONVIF Access Classes).
    if let (Some(ref username), Some(ref authz_fn)) = (authenticated_user, &svc.authz_fn) {
        if let Err(fault) = authz_fn(username, &entry.operation_name) {
            return fault_response(fault, envelope.soap_version.clone());
        }
    }

    // Step 6: Enforce SOAP mustUnderstand on all targeted header blocks
    // (SOAP 1.1 §4.2.3, SOAP 1.2 Part 1 §5.2.3 & §5.4.8).
    let mut not_understood: Vec<NotUnderstoodHeader> = Vec::new();
    for block in &envelope.header_blocks {
        if !block.must_understand
            || block.is_role_none()
            || !block.targets_ultimate_receiver(&envelope.soap_version)
        {
            continue;
        }
        let is_wsse = block.local_name == "Security" && block.namespace.as_deref() == Some(WSSE_NS);
        if is_wsse && wsse_understood {
            continue;
        }
        if svc
            .understood_headers
            .contains(&(block.namespace.clone(), block.local_name.clone()))
        {
            continue;
        }
        not_understood.push(NotUnderstoodHeader {
            namespace: block.namespace.clone(),
            local: block.local_name.clone(),
        });
    }
    if !not_understood.is_empty() {
        return fault_response(
            SoapFault::must_understand_headers(not_understood),
            envelope.soap_version.clone(),
        );
    }

    // Step 7: XSD structural validation.
    if let Err(fault) = dispatch::validate_request(
        &envelope.body_element,
        &svc.type_registry,
        entry.validation_type.as_ref(),
    ) {
        return fault_response(fault, envelope.soap_version.clone());
    }

    // Step 8: Invoke handler (pass header fragments for WS-Addressing/WS-Security use).
    let response_body = match entry
        .handler
        .handle_with_headers(envelope.body_element, &envelope.header_children)
        .await
    {
        Ok(bytes) => bytes,
        Err(fault) => return fault_response(fault, envelope.soap_version.clone()),
    };

    // Step 9: One-way operations return HTTP 202 Accepted with empty body (SOAP 1.2 Part 2 Table 20).
    if entry.is_one_way {
        return (StatusCode::ACCEPTED, Bytes::new()).into_response();
    }

    // Step 10: Serialize into SOAP envelope.
    let response_version = envelope.soap_version.clone();
    let envelope_bytes = serialize_envelope(response_body, response_version.clone());
    let content_type_value = response_content_type(&response_version);

    (
        StatusCode::OK,
        [("Content-Type", content_type_value)],
        envelope_bytes,
    )
        .into_response()
}

// ── axum handler: POST /soap ──────────────────────────────────────────────────

async fn soap_post_handler(
    State(svc): State<Arc<SoapService>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_soap_post(&svc, &svc.dispatch_table, headers, body).await
}

// ── axum handler: POST per-service route (multi-service mode) ─────────────────

async fn soap_post_handler_for_route(
    State(route_state): State<SoapServiceRoute>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_soap_post(&route_state.svc, &route_state.table, headers, body).await
}

// ── axum handler: GET /soap?wsdl ──────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct WsdlQuery {
    wsdl: Option<String>,
}

async fn wsdl_get_handler(
    matched_path: Option<MatchedPath>,
    State(svc): State<Arc<SoapService>>,
    Query(params): Query<WsdlQuery>,
    headers: HeaderMap,
) -> Response {
    // Only respond when ?wsdl query parameter is present.
    if params.wsdl.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }

    // Build the server URL from Host header (or X-Forwarded-Host).
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get("host"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");

    // Use the matched route path (per-service in multi-service mode, mount_path in single-service).
    // MatchedPath is always present when registered via router.route() — use Option as fallback.
    let path = matched_path
        .as_ref()
        .map(|mp| mp.as_str())
        .unwrap_or(&svc.mount_path);

    let server_url = format!("http://{host}{path}");

    let rewritten = rewrite_wsdl_address(&svc.wsdl_raw, &server_url);

    (
        StatusCode::OK,
        [("Content-Type", "text/xml; charset=utf-8")],
        rewritten,
    )
        .into_response()
}

// ── axum handler: GET /soap?wsdl (per-service route in multi-service mode) ───

async fn wsdl_get_handler_for_route(
    matched_path: Option<MatchedPath>,
    State(route_state): State<SoapServiceRoute>,
    Query(params): Query<WsdlQuery>,
    headers: HeaderMap,
) -> Response {
    // Only respond when ?wsdl query parameter is present.
    if params.wsdl.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }

    let svc = &route_state.svc;

    // Build the server URL from Host header (or X-Forwarded-Host).
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get("host"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");

    let path = matched_path
        .as_ref()
        .map(|mp| mp.as_str())
        .unwrap_or(&svc.mount_path);

    let server_url = format!("http://{host}{path}");

    // In multi-service mode, rewrite ONLY the address for the matched service/port.
    // Other services' addresses are preserved so that generated clients bind each service
    // to its own endpoint rather than all to the current request path.
    let rewritten =
        rewrite_wsdl_address_for_service(&svc.wsdl_raw, &server_url, &route_state.service_name);

    (
        StatusCode::OK,
        [("Content-Type", "text/xml; charset=utf-8")],
        rewritten,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fault::SoapFault;
    use crate::handler::FnHandler;
    use bytes::Bytes;

    const MINIMAL_WSDL: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<wsdl:definitions
    xmlns:wsdl="http://schemas.xmlsoap.org/wsdl/"
    xmlns:soap="http://schemas.xmlsoap.org/wsdl/soap12/"
    xmlns:xs="http://www.w3.org/2001/XMLSchema"
    xmlns:tns="http://example.com/test"
    targetNamespace="http://example.com/test">
    <wsdl:types>
        <xs:schema targetNamespace="http://example.com/test" elementFormDefault="qualified">
            <xs:element name="Ping">
                <xs:complexType><xs:sequence/></xs:complexType>
            </xs:element>
            <xs:element name="PingResponse">
                <xs:complexType><xs:sequence/></xs:complexType>
            </xs:element>
        </xs:schema>
    </wsdl:types>
    <wsdl:message name="PingRequest">
        <wsdl:part name="parameters" element="tns:Ping"/>
    </wsdl:message>
    <wsdl:message name="PingResponse">
        <wsdl:part name="parameters" element="tns:PingResponse"/>
    </wsdl:message>
    <wsdl:portType name="TestPortType">
        <wsdl:operation name="Ping">
            <wsdl:input message="tns:PingRequest"/>
            <wsdl:output message="tns:PingResponse"/>
        </wsdl:operation>
    </wsdl:portType>
    <wsdl:binding name="TestBinding" type="tns:TestPortType">
        <soap:binding style="document" transport="http://schemas.xmlsoap.org/soap/http"/>
        <wsdl:operation name="Ping">
            <soap:operation soapAction="http://example.com/test/Ping"/>
            <wsdl:input><soap:body use="literal"/></wsdl:input>
            <wsdl:output><soap:body use="literal"/></wsdl:output>
        </wsdl:operation>
    </wsdl:binding>
    <wsdl:service name="TestService">
        <wsdl:port name="TestPort" binding="tns:TestBinding">
            <soap:address location="http://localhost/soap"/>
        </wsdl:port>
    </wsdl:service>
</wsdl:definitions>"#;

    #[test]
    fn server_builder_builds_without_panic() {
        let svc = ServerBuilder::from_wsdl_bytes(MINIMAL_WSDL)
            .handler(
                "Ping",
                FnHandler::new(|_body: Bytes| async move {
                    Ok::<Bytes, SoapFault>(Bytes::from_static(b"<PingResponse/>"))
                }),
            )
            .auth_bypass(["Ping"])
            .build();
        assert!(svc.is_ok(), "build should succeed: {:?}", svc.err());
    }

    #[test]
    fn server_builder_into_router_returns_router() {
        let svc = ServerBuilder::from_wsdl_bytes(MINIMAL_WSDL)
            .handler(
                "Ping",
                FnHandler::new(|_body: Bytes| async move {
                    Ok::<Bytes, SoapFault>(Bytes::from_static(b"<PingResponse/>"))
                }),
            )
            .auth_bypass(["Ping"])
            .build()
            .unwrap();
        // into_router() must not panic
        let _router = svc.into_router();
    }

    #[test]
    fn server_builder_fails_with_unregistered_operation() {
        // WSDL has Ping but no handler is provided.
        let result = ServerBuilder::from_wsdl_bytes(MINIMAL_WSDL).build();
        assert!(result.is_err());
        match result.unwrap_err() {
            BuildError::UnregisteredOperation(op) => assert_eq!(op, "Ping"),
            other => panic!("Expected UnregisteredOperation, got: {other:?}"),
        }
    }

    #[test]
    fn server_builder_fails_with_unknown_handler_name() {
        let result = ServerBuilder::from_wsdl_bytes(MINIMAL_WSDL)
            .handler(
                "Ping",
                FnHandler::new(|_body: Bytes| async move {
                    Ok::<Bytes, SoapFault>(Bytes::from_static(b"<PingResponse/>"))
                }),
            )
            .handler(
                "NonExistentOp",
                FnHandler::new(|_body: Bytes| async move {
                    Ok::<Bytes, SoapFault>(Bytes::from_static(b"<resp/>"))
                }),
            )
            .auth_bypass(["Ping"])
            .build();
        assert!(result.is_err());
        match result.unwrap_err() {
            BuildError::UnknownOperation(op) => assert_eq!(op, "NonExistentOp"),
            other => panic!("Expected UnknownOperation, got: {other:?}"),
        }
    }

    #[test]
    fn fault_response_soap12_content_type() {
        use crate::wsdl::definitions::SoapVersion;
        let fault = SoapFault::sender("test");
        let response = fault_response(fault, SoapVersion::Soap12);
        let ct = response.headers().get("content-type").unwrap();
        assert_eq!(ct.to_str().unwrap(), "application/soap+xml; charset=utf-8");
    }

    #[test]
    fn fault_response_soap11_content_type() {
        use crate::wsdl::definitions::SoapVersion;
        let fault = SoapFault::sender("test");
        let response = fault_response(fault, SoapVersion::Soap11);
        let ct = response.headers().get("content-type").unwrap();
        assert_eq!(ct.to_str().unwrap(), "text/xml; charset=utf-8");
    }

    #[test]
    fn extract_body_qname_parses_namespaced_element() {
        let bytes = b"<tns:Ping xmlns:tns=\"http://example.com/test\"/>";
        let qname = extract_body_qname_opt(bytes).unwrap().unwrap();
        assert_eq!(qname.local_name, "Ping");
        assert_eq!(qname.namespace.as_deref(), Some("http://example.com/test"));
    }

    #[test]
    fn extract_body_qname_parses_unnamespaced_element() {
        let bytes = b"<Ping/>";
        let qname = extract_body_qname_opt(bytes).unwrap().unwrap();
        assert_eq!(qname.local_name, "Ping");
        assert_eq!(qname.namespace, None);
    }

    // ── select_security_header QName & role tests ────────────────────────────

    fn make_block(ns: Option<&str>, local: &str, raw: &'static [u8]) -> HeaderBlock {
        HeaderBlock {
            namespace: ns.map(String::from),
            local_name: local.to_string(),
            must_understand: false,
            role_or_actor: None,
            raw: Bytes::from_static(raw),
        }
    }

    #[test]
    fn find_security_header_matches_wsse_namespace() {
        let raw: &'static [u8] =
            br#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd"><wsse:UsernameToken/></wsse:Security>"#;
        let blocks = [make_block(Some(WSSE_NS), "Security", raw)];
        let result = select_security_header(&blocks, &SoapVersion::Soap12).unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().raw.as_ref(), raw);
    }

    #[test]
    fn find_security_header_ignores_non_wsse_security_element() {
        let raw: &'static [u8] =
            br#"<ns:Security xmlns:ns="http://example.com/other">some content</ns:Security>"#;
        let blocks = [make_block(
            Some("http://example.com/other"),
            "Security",
            raw,
        )];
        let result = select_security_header(&blocks, &SoapVersion::Soap12).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn find_security_header_ignores_element_containing_security_substring() {
        let raw: &'static [u8] =
            br#"<ns:Header xmlns:ns="http://example.com/other">Security policy here</ns:Header>"#;
        let blocks = [make_block(Some("http://example.com/other"), "Header", raw)];
        let result = select_security_header(&blocks, &SoapVersion::Soap12).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn find_security_header_returns_first_valid_wsse_header() {
        let fake_raw: &'static [u8] =
            br#"<ns:Security xmlns:ns="http://example.com/other">content</ns:Security>"#;
        let real_raw: &'static [u8] =
            br#"<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd"/>"#;
        let blocks = [
            make_block(Some("http://example.com/other"), "Security", fake_raw),
            make_block(Some(WSSE_NS), "Security", real_raw),
        ];
        let result = select_security_header(&blocks, &SoapVersion::Soap12).unwrap();
        assert!(result.is_some());
        assert_eq!(result.unwrap().raw.as_ref(), real_raw);
    }

    // ── max_body_bytes builder option (Finding #10) ───────────────────────────

    #[test]
    fn server_builder_max_body_bytes_sets_field() {
        // Building with a custom max_body_bytes should succeed and produce a router.
        let svc = ServerBuilder::from_wsdl_bytes(MINIMAL_WSDL)
            .handler(
                "Ping",
                FnHandler::new(|_body: Bytes| async move {
                    Ok::<Bytes, SoapFault>(Bytes::from_static(b"<PingResponse/>"))
                }),
            )
            .auth_bypass(["Ping"])
            .max_body_bytes(512 * 1024) // 512 KiB
            .build()
            .expect("build should succeed");
        // Verify the field is stored correctly.
        assert_eq!(svc.max_body_bytes, 512 * 1024);
        // Router construction must not panic.
        let _router = svc.into_router();
    }

    #[test]
    fn server_builder_default_max_body_bytes_is_2mib() {
        let svc = ServerBuilder::from_wsdl_bytes(MINIMAL_WSDL)
            .handler(
                "Ping",
                FnHandler::new(|_body: Bytes| async move {
                    Ok::<Bytes, SoapFault>(Bytes::from_static(b"<PingResponse/>"))
                }),
            )
            .auth_bypass(["Ping"])
            .build()
            .expect("build should succeed");
        assert_eq!(svc.max_body_bytes, 2 * 1024 * 1024);
    }
}
