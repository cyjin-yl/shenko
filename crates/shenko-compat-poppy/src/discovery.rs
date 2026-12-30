//! Read-only Poppy company discovery and optional UCP profile observation.
//!
//! All returned capabilities and metadata remain external declarations. A report
//! is neither an authenticated session nor evidence of protocol negotiation.

pub(crate) mod http;

use std::{collections::BTreeMap, future::Future, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use http::{Fetched, HttpFetcher};

use crate::ucp::VERSION as UCP_VERSION;

const POPPY_PATH: &str = "/.well-known/poppy.json";
const UCP_PATH: &str = "/.well-known/ucp";

/// Network exceptions require explicit configuration by the caller. They are
/// never inferred from untrusted company metadata.
#[derive(Clone, Copy, Debug, Default)]
pub struct DiscoveryOptions {
    pub allow_non_default_ports: bool,
    pub allow_private_networks: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryState {
    Discovered,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscoverySource {
    pub requested_url: String,
    pub url: String,
    pub redirects: Vec<String>,
    pub http_status: u16,
    pub fetched_at_unix_ms: u64,
    /// Hash of the retained document body; absent for a 404 whose body is not read.
    pub body_sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscoveredDocument {
    pub source: DiscoverySource,
    /// Untrusted external declarations, retained for inspection.
    pub metadata: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentProtocol {
    pub protocol_type: String,
    pub endpoint: String,
    pub description: Option<String>,
    pub access: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiDeclaration {
    pub api_type: String,
    pub url: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeclaredCapabilities {
    pub agent: Vec<AgentProtocol>,
    pub apis: Vec<ApiDeclaration>,
    /// An empty object is meaningful: ordinary signed-out browsing is offered.
    pub web: Option<Value>,
    pub tasks_endpoint: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OAuthDiscovery {
    pub protected_resource_source: DiscoverySource,
    pub protected_resource_metadata: Option<Value>,
    pub authorization_server: Option<DiscoveredDocument>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub state: DiscoveryState,
    /// The initial well-known observation, including permitted redirects.
    pub discovery_source: DiscoverySource,
    /// The selected document, which may come from `supported_versions`.
    pub source: DiscoverySource,
    pub company_origin: String,
    pub company_identifier: String,
    pub issuer: Option<String>,
    /// Version actually present in the selected Poppy document.
    pub protocol_version: String,
    /// Implemented version to use in a future Poppy request; no request is made.
    pub request_protocol_version: String,
    pub metadata: Value,
    pub capabilities: DeclaredCapabilities,
    pub oauth: OAuthDiscovery,
    /// The initial well-known observation source, when `ucp` was selected from
    /// `supported_versions`. Connections persisted before this field omit it.
    #[serde(default)]
    pub ucp_discovery_source: Option<DiscoverySource>,
    /// The full initial well-known UCP document (source + raw declarations),
    /// retained alongside `ucp` when `ucp` was selected from `supported_versions`.
    /// Older persisted connections omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ucp_discovery_document: Option<DiscoveredDocument>,
    /// The selected profile, which may come from `supported_versions`. A fetched
    /// profile is discovered only, never negotiated or executed.
    pub ucp: Option<DiscoveredDocument>,
}

/// Validate an origin before a runtime arms an external observation. DNS is
/// checked again, and pinned, immediately before each actual HTTP connection.
pub fn validate_origin(origin: &str) -> Result<Url> {
    origin_with_options(origin, &DiscoveryOptions::default())
}

pub async fn discover(origin: &str) -> Result<DiscoveryReport> {
    discover_with_options(origin, DiscoveryOptions::default()).await
}

/// Performs only anonymous metadata GETs. No cookies, bearer tokens, Poppy
/// sessions, checkout calls, or UCP platform profile are sent.
pub async fn discover_with_options(
    origin: &str,
    options: DiscoveryOptions,
) -> Result<DiscoveryReport> {
    let origin = origin_with_options(origin, &options)?;
    tokio::time::timeout(
        Duration::from_secs(60),
        discover_using(&HttpFetcher { options }, origin, &options),
    )
    .await
    .context("Poppy discovery exceeded its total time limit")?
}

trait MetadataFetcher: Sync {
    fn get(&self, url: Url, follow_redirects: bool)
    -> impl Future<Output = Result<Fetched>> + Send;
}

async fn discover_using(
    fetcher: &impl MetadataFetcher,
    origin: Url,
    options: &DiscoveryOptions,
) -> Result<DiscoveryReport> {
    let initial = fetcher.get(origin.join(POPPY_PATH)?, true).await?;
    http::validate_url(&initial.url, options)?;
    ensure!(
        initial.url.path() == POPPY_PATH && initial.url.query().is_none(),
        "final Poppy discovery URL must be {POPPY_PATH} without a query"
    );
    let initial_metadata = http::parse_json(&initial)?;
    let discovery_source = source(&initial);
    let initial_version = document_version(&initial_metadata)?;
    let initial_issuer = declared_issuer(&initial_metadata)?.map(str::to_owned);
    validate_company_domain(&initial_metadata, &initial.url, initial_version, options)?;
    let candidates = supported_versions(&initial_metadata, &initial.url, options)?;
    let selected_version = select_version(initial_version, &candidates)
        .context("company offers no compatible Poppy version (supported: 1.x and 0.4)")?;
    let (selected, metadata) = if selected_version == initial_version {
        (initial, initial_metadata)
    } else {
        let candidate = candidates
            .get(&selected_version)
            .context("selected Poppy version has no document URL")?;
        let response = fetcher.get(candidate.clone(), false).await?;
        ensure!(
            response.url == *candidate && response.redirects.is_empty(),
            "versioned Poppy documents must not redirect"
        );
        let value = http::parse_json(&response)?;
        ensure!(
            document_version(&value)? == selected_version,
            "versioned Poppy document protocol_version does not match supported_versions key"
        );
        ensure!(
            value.get("supported_versions").is_none(),
            "versioned Poppy document must not contain supported_versions"
        );
        validate_company_domain(&value, &initial.url, selected_version, options)?;
        (response, value)
    };
    let company_url = origin_with_options(&initial_url_origin(&selected.url, &metadata)?, options)?;
    let company_origin = company_url.origin().ascii_serialization();
    let capabilities = validate_capabilities(&metadata, selected_version, options)?;
    validate_auth(&metadata, &capabilities, options)?;
    let (issuer, oauth) = discover_issuer(fetcher, &company_url, &metadata, options).await?;
    if selected_version != initial_version {
        let servers = authorization_servers(
            oauth.protected_resource_metadata.as_ref(),
            &company_origin,
            options,
        )?;
        ensure!(
            select_issuer(initial_issuer.as_deref(), &servers)? == issuer,
            "Poppy company issuer changed between protocol versions"
        );
    }
    let (ucp_discovery_source, ucp_discovery_document, ucp) = if advertises_ucp(&metadata)? {
        let well_known = company_url.join(UCP_PATH)?;
        let response = fetcher.get(well_known.clone(), false).await?;
        ensure!(
            response.redirects.is_empty() && response.url == well_known,
            "UCP discovery must not redirect"
        );
        let profile = http::parse_json(&response)?;
        let version = string_field(object_field(&profile, "ucp")?, "version")?;
        match ucp_version_url(&profile, version, &company_url, options)? {
            // The well-known profile already declares the implemented version.
            // Preserve the profile and capability versions verbatim. This does
            // not claim a mutual capability intersection or follow advertised
            // services.
            None => (
                None,
                None,
                Some(DiscoveredDocument {
                    source: source(&response),
                    metadata: profile,
                }),
            ),
            Some(candidate) => {
                let selected = fetcher.get(candidate.clone(), false).await?;
                ensure!(
                    selected.url == candidate && selected.redirects.is_empty(),
                    "versioned UCP profile must not redirect"
                );
                let value = http::parse_json(&selected)?;
                let selected_ucp = object_field(&value, "ucp")?;
                ensure!(
                    string_field(selected_ucp, "version")? == UCP_VERSION,
                    "versioned UCP profile version does not match its supported_versions key"
                );
                ensure!(
                    selected_ucp.get("supported_versions").is_none(),
                    "versioned UCP profile must not contain supported_versions"
                );
                let initial_source = source(&response);
                (
                    Some(initial_source.clone()),
                    Some(DiscoveredDocument {
                        source: initial_source,
                        metadata: profile,
                    }),
                    Some(DiscoveredDocument {
                        source: source(&selected),
                        metadata: value,
                    }),
                )
            }
        }
    } else {
        (None, None, None)
    };
    // `selected` may be a version URL. Its company origin was checked against
    // the final main well-known domain before selection.
    let selected_source = source(&selected);
    Ok(DiscoveryReport {
        state: DiscoveryState::Discovered,
        discovery_source,
        source: selected_source,
        company_identifier: issuer.clone().unwrap_or_else(|| company_origin.clone()),
        company_origin,
        issuer,
        protocol_version: selected_version.to_string(),
        request_protocol_version: if selected_version.0 == 1 {
            "1.0"
        } else {
            "0.4"
        }
        .to_owned(),
        metadata,
        capabilities,
        oauth,
        ucp_discovery_source,
        ucp_discovery_document,
        ucp,
    })
}

/// UCP version selection: the implemented version is served either by the
/// well-known profile itself or by a complete leaf profile it names. An
/// unknown version is never treated as compatible.
fn ucp_version_url(
    profile: &Value,
    version: &str,
    company: &Url,
    options: &DiscoveryOptions,
) -> Result<Option<Url>> {
    if version == UCP_VERSION {
        return Ok(None);
    }
    let Some(versions) = object_field(profile, "ucp")?.get("supported_versions") else {
        return Ok(None);
    };
    let versions = versions
        .as_object()
        .context("UCP supported_versions must be an object")?;
    let Some(value) = versions.get(UCP_VERSION) else {
        return Ok(None);
    };
    let url = checked_url(value, "UCP supported_versions URL", options)?;
    ensure!(
        url.origin() == company.origin(),
        "versioned UCP profile must have the company origin"
    );
    Ok(Some(url))
}

fn origin_with_options(origin: &str, options: &DiscoveryOptions) -> Result<Url> {
    ensure!(
        origin.trim() == origin,
        "origin must not contain surrounding whitespace"
    );
    let url = Url::parse(origin).context("invalid company origin")?;
    http::validate_url(&url, options)?;
    ensure!(
        url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
        "company origin must not contain a path, query, or fragment"
    );
    Ok(url)
}

fn initial_url_origin(selected_url: &Url, metadata: &Value) -> Result<String> {
    // Version URLs have the same host and port as the final company document.
    let domain = string_field(object_field(metadata, "organization")?, "domain")?;
    let origin = format!("https://{domain}");
    ensure!(
        Url::parse(&origin)?.origin() == selected_url.origin(),
        "company origin changed during discovery"
    );
    Ok(origin)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u32, u32);

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.0, self.1)
    }
}

fn parse_version(value: &str) -> Result<Version> {
    let (major, minor) = value
        .split_once('.')
        .context("Poppy version must have major.minor form")?;
    ensure!(
        !major.is_empty()
            && !minor.is_empty()
            && major.bytes().all(|c| c.is_ascii_digit())
            && minor.bytes().all(|c| c.is_ascii_digit()),
        "Poppy version must have major.minor form"
    );
    let version = Version(major.parse()?, minor.parse()?);
    ensure!(
        version.to_string() == value,
        "Poppy version must use canonical major.minor form"
    );
    Ok(version)
}

fn document_version(metadata: &Value) -> Result<Version> {
    parse_version(string_field(metadata, "protocol_version")?)
}

fn compatible(version: Version) -> bool {
    version.0 == 1 || version == Version(0, 4)
}

fn select_version(initial: Version, candidates: &BTreeMap<Version, Url>) -> Option<Version> {
    std::iter::once(initial)
        .chain(candidates.keys().copied())
        .filter(|v| compatible(*v))
        .max()
}

fn validate_company_domain(
    metadata: &Value,
    final_url: &Url,
    version: Version,
    options: &DiscoveryOptions,
) -> Result<()> {
    let organization = object_field(metadata, "organization")?;
    string_field(organization, "name")?;
    let domain = string_field(organization, "domain")?;
    let expected = match final_url.port() {
        Some(port) => format!(
            "{}:{port}",
            final_url.host_str().context("company URL has no host")?
        ),
        None => final_url
            .host_str()
            .context("company URL has no host")?
            .to_owned(),
    };
    ensure!(
        domain.eq_ignore_ascii_case(&expected),
        "organization.domain does not match the final Poppy host"
    );
    if version.0 == 0 {
        ensure!(
            final_url.port_or_known_default() == Some(443),
            "Poppy 0.x discovery requires the default HTTPS port"
        );
    }
    if let Some(logo) = organization.get("logo_uri") {
        checked_url(logo, "organization.logo_uri", options)?;
    }
    Ok(())
}

fn supported_versions(
    metadata: &Value,
    final_url: &Url,
    options: &DiscoveryOptions,
) -> Result<BTreeMap<Version, Url>> {
    let mut result = BTreeMap::new();
    if let Some(versions) = metadata.get("supported_versions") {
        for (key, value) in versions
            .as_object()
            .context("supported_versions must be an object")?
        {
            let version = parse_version(key)?;
            let url = checked_url(value, "supported_versions URL", options)?;
            ensure!(
                url.origin() == final_url.origin(),
                "supported_versions URL must have the final company origin"
            );
            result.insert(version, url);
        }
    }
    Ok(result)
}

fn validate_capabilities(
    metadata: &Value,
    version: Version,
    options: &DiscoveryOptions,
) -> Result<DeclaredCapabilities> {
    ensure!(
        metadata.get("agent").is_some()
            || metadata.get("apis").is_some()
            || metadata.get("web").is_some(),
        "Poppy metadata requires at least one of agent, apis, or web"
    );
    let mut capabilities = DeclaredCapabilities {
        agent: Vec::new(),
        apis: Vec::new(),
        web: None,
        tasks_endpoint: None,
    };
    if let Some(agent) = metadata.get("agent") {
        ensure!(agent.is_object(), "agent must be an object");
        for protocol in agent
            .get("protocols")
            .and_then(Value::as_array)
            .context("agent.protocols must be an array")?
        {
            let description = optional_string(protocol, "description")?.map(str::to_owned);
            ensure!(
                version == Version(0, 4) || description.is_some(),
                "agent protocol description is required in Poppy 1.x"
            );
            let endpoint = checked_url(
                protocol
                    .get("endpoint")
                    .context("agent protocol endpoint is missing")?,
                "agent.endpoint",
                options,
            )?;
            capabilities.agent.push(AgentProtocol {
                protocol_type: string_field(protocol, "type")?.to_owned(),
                endpoint: endpoint.to_string(),
                description,
                access: protocol.get("access").cloned(),
            });
        }
    }
    if let Some(apis) = metadata.get("apis") {
        for api in apis.as_array().context("apis must be an array")? {
            let description = optional_string(api, "description")?.map(str::to_owned);
            ensure!(description.is_some(), "API description is required");
            let url = checked_url(
                api.get("url").context("API URL is missing")?,
                "api.url",
                options,
            )?;
            capabilities.apis.push(ApiDeclaration {
                api_type: string_field(api, "type")?.to_owned(),
                url: url.to_string(),
                description,
            });
        }
    }
    if let Some(web) = metadata.get("web") {
        ensure!(web.is_object(), "web must be an object");
        if let Some(endpoint) = web.get("browser_session_endpoint") {
            checked_url(endpoint, "web.browser_session_endpoint", options)?;
        }
        optional_bool(web, "disabled")?;
        optional_bool(web, "unscoped")?;
        capabilities.web = Some(web.clone());
    }
    if let Some(tasks) = metadata.get("tasks") {
        capabilities.tasks_endpoint = Some(
            checked_url(
                tasks.get("endpoint").context("tasks.endpoint is missing")?,
                "tasks.endpoint",
                options,
            )?
            .to_string(),
        );
    }
    Ok(capabilities)
}

fn validate_auth(
    metadata: &Value,
    capabilities: &DeclaredCapabilities,
    options: &DiscoveryOptions,
) -> Result<()> {
    if let Some(auth) = metadata.get("auth") {
        ensure!(auth.is_object(), "auth must be an object");
        if let Some(issuer) = auth.get("issuer") {
            issuer_url(
                issuer.as_str().context("auth.issuer must be a string")?,
                options,
            )?;
        }
        if optional_bool(auth, "disabled")? == Some(true) {
            ensure!(
                !capabilities
                    .agent
                    .iter()
                    .any(|protocol| protocol.protocol_type == "poppy"
                        && protocol.access.as_ref().is_some_and(has_signed_in_access)),
                "auth.disabled cannot advertise signed-in agent access"
            );
            ensure!(
                metadata
                    .get("extensions")
                    .and_then(|v| v.get("mediated-sign-in"))
                    .is_none(),
                "auth.disabled cannot advertise mediated sign-in"
            );
        }
    }
    Ok(())
}

fn has_signed_in_access(value: &Value) -> bool {
    // The specification requires unknown hints to be treated as absent.
    value.as_str() == Some("signed_in")
}

fn advertises_ucp(metadata: &Value) -> Result<bool> {
    let Some(extensions) = metadata.get("extensions") else {
        return Ok(false);
    };
    ensure!(extensions.is_object(), "extensions must be an object");
    let Some(ucp) = extensions.get("ucp") else {
        return Ok(false);
    };
    let entries = ucp.as_array().context("extensions.ucp must be an array")?;
    Ok(entries
        .iter()
        .any(|entry| entry.get("version").and_then(Value::as_str) == Some("1")))
}

async fn discover_issuer(
    fetcher: &impl MetadataFetcher,
    company: &Url,
    metadata: &Value,
    options: &DiscoveryOptions,
) -> Result<(Option<String>, OAuthDiscovery)> {
    let resource_url = company.join("/.well-known/oauth-protected-resource")?;
    let response = fetcher.get(resource_url.clone(), false).await?;
    ensure!(
        response.url == resource_url && response.redirects.is_empty(),
        "protected-resource metadata must not redirect"
    );
    let protected_resource_source = source(&response);
    let resource_metadata = if response.status == 404 {
        None
    } else {
        Some(http::parse_json(&response)?)
    };
    let company_origin = company.origin().ascii_serialization();
    let servers = authorization_servers(resource_metadata.as_ref(), &company_origin, options)?;
    let chosen = select_issuer(declared_issuer(metadata)?, &servers)?;
    if chosen.is_none() {
        ensure!(
            !offers_sign_in(metadata),
            "company advertises sign-in without a discovered authorization server"
        );
    }
    let authorization_server = if let Some(issuer) = &chosen {
        let url = authorization_metadata_url(issuer, options)?;
        let response = fetcher.get(url.clone(), false).await?;
        ensure!(
            response.url == url && response.redirects.is_empty(),
            "authorization-server metadata must not redirect"
        );
        let value = http::parse_json(&response)?;
        ensure!(
            string_field(&value, "issuer")? == issuer,
            "authorization-server metadata issuer does not exactly match the selected issuer"
        );
        let resources = value
            .get("protected_resources")
            .and_then(Value::as_array)
            .context("authorization-server metadata must list protected_resources")?;
        ensure!(
            resources.iter().all(Value::is_string),
            "protected_resources must contain only strings"
        );
        ensure!(
            resources
                .iter()
                .filter_map(Value::as_str)
                .any(|resource| same_company_origin(resource, &company_origin)),
            "authorization-server metadata does not recognize the company origin"
        );
        Some(DiscoveredDocument {
            source: source(&response),
            metadata: value,
        })
    } else {
        None
    };
    Ok((
        chosen,
        OAuthDiscovery {
            protected_resource_source,
            protected_resource_metadata: resource_metadata,
            authorization_server,
        },
    ))
}

fn select_issuer(declared: Option<&str>, servers: &[String]) -> Result<Option<String>> {
    Ok(match servers {
        [] => {
            ensure!(
                declared.is_none(),
                "auth.issuer is advertised but protected-resource metadata has no authorization server"
            );
            None
        }
        [only] => {
            ensure!(
                declared.is_none_or(|issuer| issuer == only),
                "auth.issuer does not match the protected-resource authorization server"
            );
            Some(only.clone())
        }
        _ => {
            let issuer = declared.context("multiple authorization servers require auth.issuer")?;
            ensure!(
                servers.iter().any(|server| server == issuer),
                "auth.issuer is not listed by protected-resource metadata"
            );
            Some(issuer.to_owned())
        }
    })
}

fn authorization_servers(
    metadata: Option<&Value>,
    company_origin: &str,
    options: &DiscoveryOptions,
) -> Result<Vec<String>> {
    let Some(metadata) = metadata else {
        return Ok(Vec::new());
    };
    ensure!(
        same_company_origin(string_field(metadata, "resource")?, company_origin),
        "protected-resource resource does not match the company origin"
    );
    let Some(servers) = metadata.get("authorization_servers") else {
        return Ok(Vec::new());
    };
    servers
        .as_array()
        .context("authorization_servers must be an array")?
        .iter()
        .map(|server| {
            let issuer = server
                .as_str()
                .context("authorization server must be a string")?;
            issuer_url(issuer, options)?;
            Ok(issuer.to_owned())
        })
        .collect()
}

fn same_company_origin(value: &str, expected: &str) -> bool {
    // Host casing is insignificant; a trailing slash, path, query, credentials,
    // or non-canonical default port is not silently erased during comparison.
    value
        .strip_prefix("https://")
        .zip(expected.strip_prefix("https://"))
        .is_some_and(|(actual, expected)| actual.eq_ignore_ascii_case(expected))
}

fn offers_sign_in(metadata: &Value) -> bool {
    if metadata
        .get("auth")
        .and_then(|auth| auth.get("disabled"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return false;
    }
    metadata
        .get("agent")
        .and_then(|agent| agent.get("protocols"))
        .and_then(Value::as_array)
        .is_some_and(|protocols| {
            protocols.iter().any(|protocol| {
                protocol.get("type").and_then(Value::as_str) == Some("poppy")
                    && protocol.get("access").is_some_and(has_signed_in_access)
            })
        })
        || metadata
            .get("extensions")
            .and_then(|extensions| extensions.get("mediated-sign-in"))
            .is_some()
}

fn declared_issuer(metadata: &Value) -> Result<Option<&str>> {
    match metadata.get("auth") {
        Some(auth) => {
            ensure!(auth.is_object(), "auth must be an object");
            optional_string(auth, "issuer")
        }
        None => Ok(None),
    }
}

fn issuer_url(issuer: &str, options: &DiscoveryOptions) -> Result<Url> {
    let url = Url::parse(issuer).context("invalid OAuth issuer URL")?;
    http::validate_url(&url, options)?;
    ensure!(
        url.query().is_none(),
        "OAuth issuer must not contain a query"
    );
    Ok(url)
}

fn authorization_metadata_url(issuer: &str, options: &DiscoveryOptions) -> Result<Url> {
    let mut url = issuer_url(issuer, options)?;
    // RFC 8414 inserts the well-known component before the issuer path.
    let suffix = url.path().trim_end_matches('/');
    let path = format!("/.well-known/oauth-authorization-server{suffix}");
    url.set_path(&path);
    Ok(url)
}

fn checked_url(value: &Value, field: &str, options: &DiscoveryOptions) -> Result<Url> {
    let url = Url::parse(
        value
            .as_str()
            .with_context(|| format!("{field} must be a URL string"))?,
    )
    .with_context(|| format!("invalid {field}"))?;
    http::validate_url(&url, options).with_context(|| format!("invalid {field}"))?;
    Ok(url)
}

fn string_field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    let result = value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("{key} must be a string"))?;
    ensure!(!result.is_empty(), "{key} must not be empty");
    Ok(result)
}

fn optional_string<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>> {
    value.get(key).map(|_| string_field(value, key)).transpose()
}

fn object_field<'a>(value: &'a Value, key: &str) -> Result<&'a Value> {
    let result = value
        .get(key)
        .with_context(|| format!("{key} is missing"))?;
    ensure!(result.is_object(), "{key} must be an object");
    Ok(result)
}

fn optional_bool(value: &Value, key: &str) -> Result<Option<bool>> {
    value
        .get(key)
        .map(|value| {
            value
                .as_bool()
                .with_context(|| format!("{key} must be a boolean"))
        })
        .transpose()
}

fn source(response: &Fetched) -> DiscoverySource {
    DiscoverySource {
        requested_url: response.requested_url.to_string(),
        url: response.url.to_string(),
        redirects: response.redirects.clone(),
        http_status: response.status,
        fetched_at_unix_ms: response.fetched_at_unix_ms,
        body_sha256: (response.status == 200)
            .then(|| format!("{:x}", Sha256::digest(&response.body))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{collections::VecDeque, sync::Mutex};

    struct FixtureFetcher(Mutex<VecDeque<(bool, Fetched)>>);

    impl MetadataFetcher for FixtureFetcher {
        async fn get(&self, url: Url, follow_redirects: bool) -> Result<Fetched> {
            let (redirects, response) = self
                .0
                .lock()
                .map_err(|_| anyhow::anyhow!("fixture queue was poisoned"))?
                .pop_front()
                .context("unexpected metadata request")?;
            ensure!(
                url == response.requested_url,
                "unexpected metadata URL: {url}"
            );
            ensure!(follow_redirects == redirects, "unexpected redirect policy");
            Ok(response)
        }
    }

    fn fixture(
        url: &str,
        redirects: bool,
        status: u16,
        metadata: Value,
    ) -> Result<(bool, Fetched)> {
        let url = Url::parse(url)?;
        Ok((
            redirects,
            Fetched {
                requested_url: url.clone(),
                url,
                redirects: Vec::new(),
                status,
                body: serde_json::to_vec(&metadata)?,
                fetched_at_unix_ms: 1,
            },
        ))
    }

    #[test]
    fn discovers_a_newer_compatible_document_and_read_only_ucp_profile() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let fetcher = FixtureFetcher(Mutex::new(VecDeque::from([
            fixture(
                "https://shop.example/.well-known/poppy.json",
                true,
                200,
                json!({
                    "protocol_version": "0.4",
                    "organization": {"name": "Shop", "domain": "shop.example"},
                    "supported_versions": {"1.1": "https://shop.example/poppy/1.1.json"},
                    "agent": {"protocols": [{"type": "ucp", "endpoint": "https://shop.example/.well-known/ucp"}]},
                    "web": {}
                }),
            )?,
            fixture(
                "https://shop.example/poppy/1.1.json",
                false,
                200,
                json!({
                    "protocol_version": "1.1",
                    "organization": {"name": "Shop", "domain": "shop.example"},
                "auth": {"issuer": "https://identity.example/tenant/shop"},
                    "agent": {"protocols": [{"type": "ucp", "endpoint": "https://shop.example/.well-known/ucp", "description": "Shopping profile"}]},
                    "web": {}, "extensions": {"ucp": [{"version": "1"}]}
                }),
            )?,
            fixture(
                "https://shop.example/.well-known/oauth-protected-resource",
                false,
                200,
                json!({
                    "resource": "https://shop.example", "authorization_servers": ["https://identity.example/tenant/shop"]
                }),
            )?,
            fixture(
                "https://identity.example/.well-known/oauth-authorization-server/tenant/shop",
                false,
                200,
                json!({
                    "issuer": "https://identity.example/tenant/shop", "protected_resources": ["https://shop.example"]
                }),
            )?,
            fixture(
                "https://shop.example/.well-known/ucp",
                false,
                200,
                json!({
                    "ucp": {"version": "2026-08-25", "capabilities": {"dev.ucp.shopping.checkout": [{"version": "2026-08-25"}]}}
                }),
            )?,
        ])));
        let report = discover_using(
            &fetcher,
            validate_origin("https://shop.example")?,
            &DiscoveryOptions::default(),
        )
        .await?;
        assert_eq!(report.state, DiscoveryState::Discovered);
        assert_eq!(report.protocol_version, "1.1");
        assert_eq!(report.request_protocol_version, "1.0");
        assert_eq!(
            report.company_identifier,
            "https://identity.example/tenant/shop"
        );
        assert_eq!(
            report.discovery_source.url,
            "https://shop.example/.well-known/poppy.json"
        );
        assert_eq!(report.source.url, "https://shop.example/poppy/1.1.json");
        assert_eq!(report.capabilities.web, Some(json!({})));
        assert_eq!(
            report.ucp.context("missing UCP profile")?.metadata["ucp"]["capabilities"]["dev.ucp.shopping.checkout"][0]["version"],
            "2026-08-25"
        );
        ensure!(fetcher.0.lock().map_err(|_| anyhow::anyhow!("fixture queue was poisoned"))?.is_empty(), "unconsumed fixture response");
        Ok(())
        })
    }

    #[test]
    fn rejects_issuer_confusion_without_an_issuerless_downgrade() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let fetcher = FixtureFetcher(Mutex::new(VecDeque::from([
            fixture(
                "https://shop.example/.well-known/poppy.json",
                true,
                200,
                json!({
                    "protocol_version": "1.0", "organization": {"name": "Shop", "domain": "shop.example"}, "web": {}
                }),
            )?,
            fixture(
                "https://shop.example/.well-known/oauth-protected-resource",
                false,
                200,
                json!({
                    "resource": "https://shop.example", "authorization_servers": ["https://identity.example/tenant/shop"]
                }),
            )?,
            fixture(
                "https://identity.example/.well-known/oauth-authorization-server/tenant/shop",
                false,
                200,
                json!({
                    "issuer": "https://identity.example/tenant/other", "protected_resources": ["https://shop.example"]
                }),
            )?,
        ])));
        let error = discover_using(
            &fetcher,
            validate_origin("https://shop.example")?,
            &DiscoveryOptions::default(),
        )
        .await
        .err().context("issuer confusion was accepted")?;
        assert!(error.to_string().contains("issuer does not exactly match"));
        ensure!(fetcher.0.lock().map_err(|_| anyhow::anyhow!("fixture queue was poisoned"))?.is_empty(), "unconsumed fixture response");
        Ok(())
        })
    }

    #[test]
    fn discovers_captured_allbirds_metadata_without_following_services() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        // Public metadata captured through the workspace HTTPS proxy on
        // 2026-11-15. This is an offline protocol-flow regression, not an
        // end-to-end test of the production DNS/TLS/HTTP transport. The snapshot
        // retains original response body_sha256 values and observation times;
        // fixture() reserializes the JSON body and uses a synthetic clock, so
        // the resulting report hashes describe those fixture bytes instead.
        let snapshot: Value =
            serde_json::from_str(include_str!("../tests/fixtures/allbirds-2026-11-15.json"))?;
        let observations = snapshot["observations"].as_array().context("missing observations")?;
        // The strict fetch queue permits exactly these four metadata reads.
        // Any request to an advertised UCP service, version, cart, or checkout
        // endpoint is an unexpected request and fails the discovery flow.
        let responses = [
            ("https://www.allbirds.com/.well-known/poppy.json", true),
            (
                "https://www.allbirds.com/.well-known/oauth-protected-resource",
                false,
            ),
            (
                "https://shopify.com/.well-known/oauth-authorization-server/authentication/11044168",
                false,
            ),
            ("https://www.allbirds.com/.well-known/ucp", false),
        ]
        .into_iter()
        .map(|(url, redirects)| {
            let observation = observations
                .iter()
                .find(|observation| observation["url"] == url)
                .context("missing recorded URL")?;
            assert_eq!(observation["final_url"], url);
            fixture(
                url,
                redirects,
                observation["status"].as_u64().context("invalid HTTP status")?.try_into()?,
                observation["body"].clone(),
            )
        })
        .collect::<Result<VecDeque<_>>>()?;
        let fetcher = FixtureFetcher(Mutex::new(responses));
        let report = discover_using(
            &fetcher,
            validate_origin("https://www.allbirds.com")?,
            &DiscoveryOptions::default(),
        )
        .await?;
        assert_eq!(report.state, DiscoveryState::Discovered);
        assert_eq!(report.protocol_version, "0.4");
        assert_eq!(report.request_protocol_version, "0.4");
        assert_eq!(
            report.issuer.as_deref(),
            Some("https://shopify.com/authentication/11044168")
        );
        assert_eq!(
            report.company_identifier,
            "https://shopify.com/authentication/11044168"
        );
        assert_eq!(report.capabilities.agent[0].description, None);
        assert_eq!(report.ucp.context("missing UCP profile")?.metadata["ucp"]["version"], "2026-08-25");
        ensure!(fetcher.0.lock().map_err(|_| anyhow::anyhow!("fixture queue was poisoned"))?.is_empty(), "unconsumed fixture response");
        Ok(())
        })
    }

    #[test]
    fn refuses_private_redirect_before_any_http_connection() -> Result<()> {
        let current = Url::parse("https://shop.example/.well-known/poppy.json")?;
        let error = http::redirect_target(
            &current,
            Some("https://127.0.0.1/.well-known/poppy.json"),
            &DiscoveryOptions::default(),
        )
        .err()
        .context("private redirect was accepted")?;
        assert!(error.to_string().contains("non-public address"));
        Ok(())
    }

    const WELL_KNOWN_UCP: &str = "https://shop.example/.well-known/ucp";
    const VERSIONED_UCP: &str = "https://shop.example/.well-known/ucp/2026-08-25";

    /// A signed-out 1.0 company that advertises UCP and publishes no issuer.
    fn company_documents() -> Result<VecDeque<(bool, Fetched)>> {
        Ok(VecDeque::from([
            fixture(
                "https://shop.example/.well-known/poppy.json",
                true,
                200,
                json!({
                    "protocol_version": "1.0",
                    "organization": {"name": "Shop", "domain": "shop.example"},
                    "web": {}, "extensions": {"ucp": [{"version": "1"}]}
                }),
            )?,
            fixture(
                "https://shop.example/.well-known/oauth-protected-resource",
                false,
                404,
                Value::Null,
            )?,
        ]))
    }

    fn newer_profile(versioned: &str) -> Value {
        json!({"ucp": {"version": "2026-12-01", "supported_versions": {UCP_VERSION: versioned},
            "services": {}, "payment_handlers": {}}})
    }

    async fn discover_queue(fetcher: &FixtureFetcher) -> Result<DiscoveryReport> {
        discover_using(
            fetcher,
            validate_origin("https://shop.example")?,
            &DiscoveryOptions::default(),
        )
        .await
    }

    #[test]
    fn selects_the_implemented_ucp_version_from_supported_versions() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let initial_schema = "https://shop.example/ucp/schemas/initial-only.json";
            let selected_schema = "https://shop.example/ucp/schemas/selected-only.json";
            let initial_body = json!({"ucp": {
                "version": "2026-12-01",
                "supported_versions": {UCP_VERSION: VERSIONED_UCP},
                "services": {crate::ucp::SHOPPING_SERVICE: [{"version": "2026-12-01", "transport": "rest",
                    "endpoint": "https://shop.example/ucp/v2", "schema": initial_schema}]},
                "capabilities": {"dev.ucp.shopping.checkout": [{"version": "2026-12-01"}]},
                "payment_handlers": {}
            }});
            let selected_body = json!({"ucp": {
                "version": UCP_VERSION,
                "services": {crate::ucp::SHOPPING_SERVICE: [{"version": UCP_VERSION, "transport": "mcp",
                    "endpoint": "https://shop.example/ucp/mcp", "schema": selected_schema}]},
                "capabilities": {"dev.ucp.shopping.checkout": [{"version": UCP_VERSION}]},
                "payment_handlers": {}
            }});
            let mut queue = company_documents()?;
            queue.push_back(fixture(WELL_KNOWN_UCP, false, 200, initial_body)?);
            queue.push_back(fixture(VERSIONED_UCP, false, 200, selected_body)?);
            let fetcher = FixtureFetcher(Mutex::new(queue));
            let report = discover_queue(&fetcher).await?;
            // Both initial well-known and selected leaf documents survive JSON round-trip.
            let encoded = serde_json::to_string(&report)?;
            let roundtrip: DiscoveryReport = serde_json::from_str(&encoded)?;
            let selected = roundtrip.ucp.as_ref().context("missing selected UCP profile")?;
            assert_eq!(selected.source.url, VERSIONED_UCP);
            assert_eq!(selected.metadata["ucp"]["version"], UCP_VERSION);
            assert_eq!(
                selected.metadata["ucp"]["capabilities"]["dev.ucp.shopping.checkout"][0]["version"],
                UCP_VERSION
            );
            let initial_doc = roundtrip
                .ucp_discovery_document
                .as_ref()
                .context("missing retained well-known UCP document")?;
            assert_eq!(initial_doc.source.url, WELL_KNOWN_UCP);
            assert!(initial_doc.source.body_sha256.is_some());
            assert_eq!(initial_doc.metadata["ucp"]["version"], "2026-12-01");
            assert_eq!(
                initial_doc.metadata["ucp"]["supported_versions"][UCP_VERSION],
                VERSIONED_UCP
            );
            assert_eq!(
                initial_doc.metadata["ucp"]["services"][crate::ucp::SHOPPING_SERVICE][0]["schema"],
                initial_schema
            );
            let initial_src = roundtrip
                .ucp_discovery_source
                .as_ref()
                .context("missing well-known UCP source")?;
            assert_eq!(initial_src.url, WELL_KNOWN_UCP);
            assert_eq!(initial_src.body_sha256, initial_doc.source.body_sha256);

            // Both profile URLs and each document's unique schema URL are excluded from
            // non-browser website GETs while ordinary pages remain accessible.
            let check_web = |rep: &DiscoveryReport, url_str: &str| -> Result<()> {
                let binding = crate::transport::EndpointBinding::website_page(
                    rep,
                    url_str,
                    DiscoveryOptions::default(),
                )?;
                let parsed = Url::parse(url_str)?;
                binding.validate("GET", &parsed)
            };
            for blocked in [WELL_KNOWN_UCP, VERSIONED_UCP, initial_schema, selected_schema] {
                assert!(
                    check_web(&roundtrip, blocked).is_err(),
                    "expected UCP URL to be excluded from website_page: {blocked}"
                );
            }
            assert!(
                check_web(&roundtrip, "https://shop.example/products/shoe").is_ok(),
                "ordinary merchant web page must remain accessible"
            );

            // Older persisted connections omitting ucp_discovery_document deserialize cleanly
            // and still exclude the retained ucp_discovery_source URL.
            let mut legacy_json: Value = serde_json::from_str(&encoded)?;
            legacy_json.as_object_mut().unwrap().remove("ucp_discovery_document");
            let legacy: DiscoveryReport = serde_json::from_value(legacy_json)?;
            assert!(legacy.ucp_discovery_document.is_none());
            assert!(check_web(&legacy, WELL_KNOWN_UCP).is_err());
            assert!(check_web(&legacy, selected_schema).is_err());
            assert!(check_web(&legacy, "https://shop.example/products/shoe").is_ok());

            ensure!(fetcher.0.lock().map_err(|_| anyhow::anyhow!("fixture queue was poisoned"))?.is_empty(), "unconsumed fixture response");
            Ok(())
        })
    }

    #[test]
    fn refuses_a_versioned_ucp_profile_that_is_not_the_implemented_leaf() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            // A version URL on another host is not fetched at all.
            let mut queue = company_documents()?;
            queue.push_back(fixture(
                WELL_KNOWN_UCP,
                false,
                200,
                newer_profile("https://cdn.example/ucp/2026-08-25"),
            )?);
            let error = discover_queue(&FixtureFetcher(Mutex::new(queue)))
                .await
                .err()
                .context("cross-origin version URL was accepted")?;
            assert!(error.to_string().contains("company origin"));

            // A fetched profile must declare the version it is listed under.
            let mut queue = company_documents()?;
            queue.push_back(fixture(WELL_KNOWN_UCP, false, 200, newer_profile(VERSIONED_UCP))?);
            queue.push_back(fixture(
                VERSIONED_UCP,
                false,
                200,
                json!({"ucp": {"version": "2026-12-01", "services": {}, "payment_handlers": {}}}),
            )?);
            let error = discover_queue(&FixtureFetcher(Mutex::new(queue)))
                .await
                .err()
                .context("mismatched version was accepted")?;
            assert!(error.to_string().contains("does not match its supported_versions key"));

            // A version-specific profile describes exactly one version.
            let mut queue = company_documents()?;
            queue.push_back(fixture(WELL_KNOWN_UCP, false, 200, newer_profile(VERSIONED_UCP))?);
            queue.push_back(fixture(
                VERSIONED_UCP,
                false,
                200,
                json!({"ucp": {"version": UCP_VERSION, "services": {}, "payment_handlers": {},
                    "supported_versions": {"2026-04-08": VERSIONED_UCP}}}),
            )?);
            let error = discover_queue(&FixtureFetcher(Mutex::new(queue)))
                .await
                .err()
                .context("non-leaf version profile was accepted")?;
            assert!(error.to_string().contains("must not contain supported_versions"));
            Ok(())
        })
    }

    #[test]
    fn keeps_an_unsupported_ucp_version_as_an_observation_only() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let mut queue = company_documents()?;
            queue.push_back(fixture(
                WELL_KNOWN_UCP,
                false,
                200,
                json!({"ucp": {"version": "2026-12-01", "services": {}, "payment_handlers": {}}}),
            )?);
            let fetcher = FixtureFetcher(Mutex::new(queue));
            let report = discover_queue(&fetcher).await?;
            let observed = report.ucp.context("missing UCP profile")?;
            assert_eq!(observed.source.url, WELL_KNOWN_UCP);
            assert_eq!(observed.metadata["ucp"]["version"], "2026-12-01");
            assert!(report.ucp_discovery_source.is_none());
            assert!(report.ucp_discovery_document.is_none());
            let error = crate::ucp::NegotiatedProfile::from_business(
                &observed.metadata,
                &crate::ucp::PlatformProfile::new(
                    "https://agent.example/.well-known/ucp",
                    &json!({"keys": [{"kty": "EC", "crv": "P-256", "kid": "k", "x": "x", "y": "y"}]}),
                )?,
            )
            .err()
            .context("an unsupported UCP version was negotiated")?;
            assert!(error.to_string().contains("unsupported UCP profile version"));
            ensure!(fetcher.0.lock().map_err(|_| anyhow::anyhow!("fixture queue was poisoned"))?.is_empty(), "unconsumed fixture response");
            Ok(())
        })
    }
}
