//! 端点返回的授权目录与公开参考资料。目录探测只读模型元数据。
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ApiProtocol, AuthMethod, BackendFamily, ProviderProfile, ProviderRuntime};
use crate::pi_ai_bridge::{auth_for, PiAiBridgeProvider};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CatalogAuth { None, Bearer, ApiKeyHeader, GoogleApiKey }

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EndpointConnection {
    pub url: String,
    pub protocol: ApiProtocol,
    pub auth: CatalogAuth,
}

impl EndpointConnection {
    pub fn profile(&self, id: &str, model: &str, key: Option<&str>, domain: &str) -> Result<ProviderProfile> {
        ensure!(key.is_some() == (self.auth != CatalogAuth::None), "认证方式和提供的端点密钥不一致");
        if let Some(key) = key {
            ensure!(!key.is_empty() && key.len() <= 8192 && reqwest::header::HeaderValue::from_str(key).is_ok(), "端点密钥无效");
        }
        let (method, header) = match self.auth {
            CatalogAuth::None => (AuthMethod::None, ""),
            CatalogAuth::Bearer => (AuthMethod::Bearer, "authorization"),
            CatalogAuth::ApiKeyHeader => (AuthMethod::ApiKeyHeader, "x-api-key"),
            CatalogAuth::GoogleApiKey => (AuthMethod::ApiKeyHeader, "x-goog-api-key"),
        };
        let anthropic = self.protocol == ApiProtocol::AnthropicMessages;
        let family = if anthropic { BackendFamily::Anthropic } else { BackendFamily::OpenAiCompatible };
        let url = self.url.trim().trim_end_matches('/');
        let version = if self.protocol == ApiProtocol::GoogleGenerativeAi { "/v1beta" } else { "/v1" };
        let root = url.strip_suffix(version).unwrap_or(url);
        let profile = PiAiBridgeProvider::http_profile(id, root.into(), model.into(), family,
            Some(self.protocol), auth_for(method, key, header), domain);
        profile.validate()?;
        Ok(profile)
    }

    pub fn runtime(&self, id: &str, model: &str, key: Option<String>, domain: &str) -> Result<Arc<dyn ProviderRuntime>> {
        let profile = self.profile(id, model, key.as_deref(), domain)?;
        if let Ok(script) = std::env::var("SHENKO_PI_AI_BRIDGE_SCRIPT") && !script.trim().is_empty() {
            return Ok(Arc::new(PiAiBridgeProvider::configured(profile, key, script)?));
        }
        // 编译进二进制的协议适配器也支持这四种协议，准确记录实际使用的 transport。
        let mut profile = profile;
        profile.sdk = None;
        profile.transport = crate::TransportKind::HttpSse;
        Ok(Arc::new(crate::NativeBackendProvider::new(profile, key)?))
    }
}

const MAX_DIRECTORY_BYTES: usize = 16 * 1024 * 1024;
pub(crate) async fn directory_json(response: reqwest::Response, limit: usize) -> Result<Value> {
    let mut response = response.error_for_status().map_err(|e| anyhow::anyhow!("模型目录 HTTP {}", e.status().map_or(0, |s| s.as_u16())))?;
    ensure!(response.content_length().unwrap_or(0) <= limit as u64, "模型目录超过读取上限");
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= limit - body.len(), "模型目录超过读取上限");
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).context("模型目录不是有效 JSON")
}

pub(crate) fn models_path(protocol: ApiProtocol) -> &'static str {
    if protocol == ApiProtocol::GoogleGenerativeAi { "/v1beta/models" } else { "/v1/models" }
}

pub(crate) fn normalized_google_list(document: &Value) -> Result<Value> {
    let rows = document["models"].as_array().context("Google 目录缺少 models")?;
    let data = rows.iter().map(|row| {
        let mut row = row.clone();
        let id = row["name"].as_str().and_then(|name| name.strip_prefix("models/")).context("Google 模型缺少资源名")?.to_owned();
        row["id"] = id.into();
        if let Some(input) = row.get("inputTokenLimit").cloned() { row["max_input_tokens"] = input; }
        if let Some(output) = row.get("outputTokenLimit").cloned() { row["max_output_tokens"] = output; }
        Ok(row)
    }).collect::<Result<Vec<_>>>()?;
    Ok(serde_json::json!({"data":data,"has_more":document["nextPageToken"].as_str().is_some_and(|x| !x.is_empty())}))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogNumber { pub value: f64, pub source: String }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub name: String,
    pub context: Option<CatalogNumber>,
    pub max_input: Option<CatalogNumber>,
    pub max_output: Option<CatalogNumber>,
    /// USD / 百万 token。供应商实际计费留给独立的账单回执。
    pub input_usd: Option<CatalogNumber>,
    pub output_usd: Option<CatalogNumber>,
    pub cache_read_usd: Option<CatalogNumber>,
    pub icon_provider: Option<String>,
}

fn number(row: &Value, paths: &[&str], source: &str, scale: f64, integer: bool) -> Option<CatalogNumber> {
    let mut found: Option<f64> = None;
    for path in paths {
        let Some(raw) = row.pointer(path).filter(|v| !v.is_null()) else { continue };
        let n = raw.as_f64().or_else(|| raw.as_str()?.parse().ok())?;
        if !n.is_finite() || n < 0.0 || (integer && (n.fract() != 0.0 || n < 1.0 || n > u32::MAX as f64))
            || found.is_some_and(|old| old != n) { return None; }
        found = Some(n);
    }
    found.map(|value| CatalogNumber { value: value * scale, source: source.into() })
}

fn reference<'a>(catalog: &'a Value, id: &str) -> Option<(&'a str, &'a Value)> {
    let providers = catalog.as_object()?;
    if let Some((provider, model)) = id.split_once('/') && let Some((name, data)) = providers.get_key_value(provider)
        && let Some(row) = data["models"].get(model) { return Some((name, row)); }
    let mut found = providers.iter().filter_map(|(provider, data)| Some((provider.as_str(), data["models"].get(id)?)));
    let row = found.next()?;
    found.next().is_none().then_some(row)
}

fn describe(row: &Value, rows: &BTreeMap<String, Value>, public: Option<&Value>) -> CatalogModel {
    let id = row["id"].as_str().unwrap_or_default();
    let mut source_rows = vec![(id, row)];
    let mut target = row.get("canonical_model_id").and_then(Value::as_str);
    while let Some(alias) = target && let Some(next) = rows.get(alias) {
        if source_rows.iter().any(|(seen, _)| *seen == alias) { target = None; break; }
        source_rows.push((alias, next));
        target = next.get("canonical_model_id").and_then(Value::as_str);
    }
    let canonical = target.unwrap_or_else(|| source_rows.last().map_or(id, |(name, _)| *name));
    let reference = public.and_then(|d| reference(d, canonical));
    let limit = |fields: &[&str], public_field: &str| {
        for (name, source) in &source_rows {
            if fields.iter().any(|path| source.pointer(path).is_some_and(|v| !v.is_null())) {
                return number(source, fields, &format!("endpoint/{name}"), 1.0, true);
            }
        }
        let (provider, row) = reference?;
        number(row, &[public_field], &format!("models.dev/{provider}/{}",row["id"].as_str()?), 1.0, true)
    };
    let price = |field: &str, published: &str| {
        // 自动路由的实际单价只采纳该路由自己的声明。公开参考价保持其来源。
        if row.pointer(field).is_some_and(|v| !v.is_null()) {
            return number(row, &[field], &format!("endpoint/{id}"), 1_000_000.0, false);
        }
        let (provider, row) = reference?;
        number(row, &[published], &format!("models.dev/{provider}/{}",row["id"].as_str()?), 1.0, false)
    };
    CatalogModel { id: id.into(), name: row["display_name"].as_str().or(row["displayName"].as_str()).or(row["name"].as_str()).unwrap_or(id).into(),
        context:limit(&["/context_length","/context_window","/max_model_len","/max_context_tokens","/meta/n_ctx"],"/limit/context"),
        max_input:limit(&["/max_input_tokens"],"/limit/input"), max_output:limit(&["/max_output_tokens","/max_tokens"],"/limit/output"),
        input_usd:price("/pricing/prompt","/cost/input"), output_usd:price("/pricing/completion","/cost/output"),
        cache_read_usd:price("/pricing/input_cache_read","/cost/cache_read"), icon_provider:reference.map(|(provider,_)|provider.into()) }
}

type ReferenceCache = tokio::sync::Mutex<Option<(Instant, Option<Arc<Value>>)>>;
static REFERENCE: LazyLock<ReferenceCache> = LazyLock::new(Default::default);
async fn public_reference(client: &reqwest::Client) -> Option<Arc<Value>> {
    let mut cache = REFERENCE.lock().await;
    if let Some((at, value)) = cache.as_ref() && at.elapsed() < Duration::from_secs(if value.is_some() { 3600 } else { 60 }) { return value.clone(); }
    let value = async {
        let response = client.get("https://models.dev/api.json").timeout(Duration::from_secs(5)).send().await.ok()?;
        Some(Arc::new(directory_json(response, MAX_DIRECTORY_BYTES).await.ok()?))
    }.await;
    *cache = Some((Instant::now(), value.clone()));
    value
}

pub async fn discover(connection: &EndpointConnection, key: Option<&str>) -> Result<Vec<CatalogModel>> {
    let profile = connection.profile("directory", "directory", key, "directory")?;
    let client = crate::compat::build_http_client(10_000, false)?;
    let url = format!("{}{}", profile.endpoint_origin, models_path(connection.protocol));
    let mut cursor = None::<String>;
    let mut visited = HashSet::new();
    let mut rows = BTreeMap::new();
    loop {
        let mut request = crate::compat::apply_profile_auth(client.get(&url), &profile, key);
        match connection.protocol {
            ApiProtocol::AnthropicMessages => { request=request.query(&[("limit","1000")]); if let Some(cursor)=&cursor { request=request.query(&[("after_id",cursor)]); } }
            ApiProtocol::GoogleGenerativeAi => { request=request.query(&[("pageSize","1000")]); if let Some(cursor)=&cursor { request=request.query(&[("pageToken",cursor)]); } }
            _ => {}
        }
        let doc = directory_json(request.send().await.map_err(|_| anyhow::anyhow!("无法连接模型目录"))?, 4*1024*1024).await?;
        let list = if connection.protocol == ApiProtocol::GoogleGenerativeAi { normalized_google_list(&doc)? } else { doc.clone() };
        for row in list["data"].as_array().context("模型目录缺少 data 列表")? {
            let id=row["id"].as_str().filter(|id| !id.is_empty() && id.len()<=512 && !id.chars().any(char::is_control)).context("目录中的模型 ID 无效")?;
            if let Some(previous)=rows.insert(id.to_string(),row.clone()) { ensure!(previous==*row,"模型目录中同一 ID 的记录冲突"); }
        }
        ensure!(rows.len()<=8192,"模型数量超过目录上限");
        if list["has_more"].as_bool() != Some(true) { break; }
        let token=match connection.protocol { ApiProtocol::AnthropicMessages=>doc["last_id"].as_str(),ApiProtocol::GoogleGenerativeAi=>doc["nextPageToken"].as_str(),_=>None };
        let token=token.filter(|s| !s.is_empty()&&s.len()<=2048).context("目录还有后续页面，但未提供可用游标")?;
        ensure!(visited.len()<64 && visited.insert(token.to_owned()),"目录分页游标重复或页数超过上限");
        cursor=Some(token.into());
    }
    let public=public_reference(&client).await;
    Ok(rows.values().map(|row|describe(row,&rows,public.as_deref())).collect())
}
