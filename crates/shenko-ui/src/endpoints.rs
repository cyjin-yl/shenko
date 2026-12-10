//! 节点端点的公开配置走 ConfigService，凭据存放在当前节点的私有文件中。
use std::{collections::HashSet, fs, io::{Read, Write}, path::{Path, PathBuf}, sync::Arc};
use anyhow::{Context, Result, ensure};
use parking_lot::{Mutex, RwLock};
use shenko_types::object::ObjectRef;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use shenko_broker::{Broker, BrokerHandle, ProviderRegistry, ProviderRuntime, model_catalog::{CatalogAuth, EndpointConnection}};
use shenko_store::{Store, config::{ConfigAdoption, ConfigChange}};
use shenko_types::{ids::EntityId, object::{Digest, SchemaRef}};
use crate::config_service::{ConfigApplication, ConfigApplyOutcome, ConfigApplyRefusal, ConfigKeySchema, ConfigNamespace, ConfigNamespaceHandler, builtin_contract};

pub const NAMESPACE: &str = "shenko.inference";
pub const KEY: &str = "endpoints";
const CONSUMER: &str = "shenko-broker.endpoint-catalog";
const DOMAIN: &str = "default.unclassified";
const CONTRACT: &[u8] = b"node-scoped endpoint catalog v1: install shared-domain provider runtimes, select startup binding, retain original request identities";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedEndpoint {
    pub id: EntityId,
    pub name: String,
    pub connection: EndpointConnection,
    pub model: String,
    pub credential: Option<EntityId>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointSettings {
    pub endpoints: Vec<SavedEndpoint>,
    pub selected: Option<EntityId>,
}

impl EndpointSettings {
    pub fn selected(&self) -> Option<&SavedEndpoint> { self.endpoints.iter().find(|row| Some(row.id) == self.selected) }
    fn validate(&self) -> Result<()> {
        let mut ids = HashSet::new();
        ensure!(self.endpoints.len() <= 128, "保存的端点数超过上限");
        for row in &self.endpoints {
            ensure!(ids.insert(row.id) && row.id != EntityId::nil(), "端点标识重复或为空");
            ensure!(!row.name.trim().is_empty() && row.name.len() <= 180 && !row.name.chars().any(char::is_control), "端点名称无效");
            ensure!(row.connection.url.len() <= 2048, "端点 URL 过长");
            // 这里只验证公开绑定的形状。真正的密钥从节点读取并检查其原始绑定。
            row.connection.profile("endpoint", &row.model, row.credential.map(|_| "reference"), DOMAIN)?;
        }
        ensure!(self.selected.is_none() || self.selected().is_some(), "选择的端点不在保存的列表中");
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateKey { connection: EndpointConnection, key: String }

pub struct Endpoints {
    key_dir: PathBuf,
    /// Credentials written by earlier releases remain readable until the node
    /// explicitly saves them again under its private data directory.
    legacy_key_dir: Option<PathBuf>,
    saves: Mutex<()>,
    installation: EntityId,
    current: RwLock<(u64, EndpointSettings)>,
    registry: RwLock<Option<Arc<ProviderRegistry>>>,
    startup: RwLock<Option<String>>,
}

impl Endpoints {
    pub fn open(store: Arc<Store>, installation: EntityId, data_dir: &Path) -> Result<Arc<Self>> {
        // 密钥属于当前安装节点，不依赖调用进程是否设置 HOME/XDG_CONFIG_HOME。
        // 与 owner claim 一样放在安装私有根下；data_dir 由启动路径以 0700 创建。
        let key_dir = data_dir.join("bootstrap").join("endpoint-keys");
        let legacy_key_dir = legacy_key_dir(installation);
        let mut current = (0, EndpointSettings::default());
        if let Some(adoption) = store.config_adoptions(NAMESPACE, KEY)?.into_iter().find(|a|a.consumer_id==format!("{CONSUMER}/{installation}")) {
            let change=store.config_change_at_revision(NAMESPACE,KEY,adoption.adopted_revision)?.context("端点采用记录缺少原变更")?;
            ensure!(change.adopted.iter().any(|a| a.adopted_revision==adoption.adopted_revision && a.consumer_id==adoption.consumer_id && a.adopted_at_commit==adoption.adopted_at_commit),"端点采用记录与原变更不符");
            let object=change.desired_patch_ref.context("端点变更缺少封存值")?;
            current=(adoption.adopted_revision,read_settings(&store,&object)?);
            current.1.validate()?;
        }
        Ok(Arc::new(Self{key_dir,legacy_key_dir,saves: Mutex::new(()),installation,current:RwLock::new(current),registry:RwLock::default(),startup:RwLock::default()}))
    }

    fn key(&self, connection: &EndpointConnection, id: EntityId) -> Result<String> {
        match read_key(&self.key_dir, connection, id) {
            Ok(key) => Ok(key),
            Err(error) => {
                if let Some(legacy) = &self.legacy_key_dir
                    && error.chain().any(|cause| cause.downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)) {
                    return read_key(legacy, connection, id);
                }
                Err(error)
            }
        }
    }

    fn store_key(&self, id: EntityId, connection: &EndpointConnection, key: String) -> Result<EntityId> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        connection.profile("endpoint", "directory", Some(&key), DOMAIN)?;
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.key_dir)?;
        let meta=fs::symlink_metadata(&self.key_dir)?;
        ensure!(meta.is_dir() && meta.permissions().mode() & 0o077 == 0,"端点密钥目录需要节点用户专属权限");
        let target=self.key_dir.join(id.to_string());
        if target.try_exists()? {
            ensure!(self.key(connection,id)? == key, "此保存请求已绑定另一份凭据");
            return Ok(id);
        }
        // 先完成私有文件再链接到永久身份，进程中断不会留下半份可见密钥。
        let temporary=self.key_dir.join(format!("pending-{}",EntityId::new()));
        let mut file=private_file(&temporary, true)?;
        serde_json::to_writer(&mut file,&PrivateKey{connection:connection.clone(),key:key.clone()})?;
        file.flush()?; file.sync_all()?;
        match fs::hard_link(&temporary,&target) {
            Ok(()) => (),
            Err(error) if error.kind()==std::io::ErrorKind::AlreadyExists => {
                ensure!(self.key(connection,id)? == key, "此保存请求已绑定另一份凭据");
            }
            Err(error) => return Err(error.into()),
        }
        // 只撤销此次发布的暂存名，永久身份已经指向完整且已同步的 inode。
        fs::remove_file(&temporary)?;
        fs::File::open(&self.key_dir)?.sync_all()?;
        Ok(id)
    }

    pub fn probe_key(&self, connection: &EndpointConnection, endpoint: Option<EntityId>, key: Option<String>) -> Result<Option<String>> {
        if key.is_some() || connection.auth==CatalogAuth::None { return Ok(key); }
        let current=self.current.read();
        let saved=current.1.endpoints.iter().find(|e| Some(e.id)==endpoint).context("请提供端点密钥")?;
        Ok(Some(self.key(connection,saved.credential.context("该端点没有保存凭据")?)?))
    }

    pub fn settings(&self) -> EndpointSettings { self.current.read().1.clone() }
    pub fn running_model(&self) -> Option<String> { self.startup.read().clone() }
    fn runtime(&self, entry: &SavedEndpoint) -> Result<Arc<dyn ProviderRuntime>> {
        let key = entry.credential.map(|id| self.key(&entry.connection,id)).transpose()?;
        let fingerprint=Digest::blake3(&serde_json::to_vec(&(&entry.connection,&entry.model,entry.credential))?);
        entry.connection.runtime(&format!("endpoint.{}.{}",entry.id,fingerprint.hex()), &entry.model,key,DOMAIN)
    }

    pub fn broker(&self) -> Result<(Broker,BrokerHandle)> {
        let current=self.current.read();
        let mut runtimes=current.1.endpoints.iter().map(|row|Ok((row.id,self.runtime(row)?))).collect::<Result<Vec<_>>>()?;
        let selected=current.1.selected.and_then(|id|runtimes.iter().position(|(i,_)|*i==id)).map(|i|runtimes.remove(i).1);
        let (broker,handle)=Broker::configured_runtime(selected)?;
        for (_,runtime) in runtimes { broker.registry().install(runtime); }
        Ok((broker,handle))
    }

    pub fn attach(&self, broker: &Broker, handle: &BrokerHandle) {
        *self.registry.write()=Some(Arc::clone(broker.registry()));
        *self.startup.write()=Some(handle.binding().model().into());
    }

    fn consumer(&self) -> String { format!("{CONSUMER}/{}",self.installation) }
}

fn legacy_key_dir(installation: EntityId) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from).filter(|path| path.is_absolute()).map(|path| path.join(".config")))?;
    Some(base.join("shenko").join(installation.to_string()).join("endpoint-keys"))
}

fn read_key(key_dir: &Path, connection: &EndpointConnection, id: EntityId) -> Result<String> {
    let mut file = private_file(&key_dir.join(id.to_string()), false)?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file).take(16_385).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 16_384, "端点密钥记录超过上限");
    let saved: PrivateKey = serde_json::from_slice(&bytes).context("端点密钥记录无法读取")?;
    ensure!(&saved.connection == connection, "更改 URL、协议或认证方式后，请重新提供该端点的密钥");
    Ok(saved.key)
}

fn read_settings(store: &Store, object: &ObjectRef) -> Result<EndpointSettings> {
    let bytes=store.cas.read_object(&object.digest)?;
    ensure!(bytes.len() as u64 == object.bytes && Digest::blake3(&bytes)==object.digest,"端点配置摘要不符");
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(unix)]
fn private_file(path: &Path, create: bool) -> Result<fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file=fs::OpenOptions::new().read(!create).write(create).create_new(create).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).context("无法打开节点端点密钥文件")?;
    let metadata=file.metadata()?;
    ensure!(metadata.is_file() && metadata.permissions().mode() & 0o077 == 0,"密钥必须是节点用户私有的普通文件");
    Ok(file)
}

impl ConfigNamespaceHandler for Endpoints {
    fn descriptor(&self) -> ConfigNamespace {
        let contract=builtin_contract(NAMESPACE,CONTRACT);
        let description="已登记的推理端点和节点密钥引用。新的默认模型在服务启动时采用。";
        ConfigNamespace {namespace:NAMESPACE.into(),schema_ref:SchemaRef{name:"inference-endpoints".into(),major:1,digest:Digest::blake3(CONTRACT)},
            owner_plugin:contract.clone(), read_contract_ref:contract.clone(),apply_contract_ref:contract.clone(),effect_contract_ref:contract,
            capability_refs:vec![],application:ConfigApplication::RestartService,logical_keys:vec![KEY.into()],description:description.into(),
            category:"inference".into(),title:"推理端点".into(),keys:vec![ConfigKeySchema{key:KEY.into(),title:"推理端点".into(),description:description.into(),
                value_schema:json!({"type":"object"}),control:"inference_endpoints".into(),default_value:json!(EndpointSettings::default()),unit:None,options:vec![],application:None,read_only:false,subject_writable:false}] }
    }
    fn read(&self) -> Result<Value> { Ok(serde_json::to_value(self.settings())?) }
    fn consumers(&self) -> Vec<String> { vec![self.consumer()] }
    fn validate_desired(&self, _: &str, desired: &Value) -> Result<()> {
        serde_json::from_value::<EndpointSettings>(desired.clone())?.validate()
    }
    fn apply(&self, change: &ConfigChange, desired: &Value) -> Result<ConfigApplyOutcome> {
        let next:EndpointSettings=serde_json::from_value(desired.clone())?;
        let mut current=self.current.write();
        ensure!(change.desired_revision>current.0,"旧端点配置已被更新版本取代");
        let runtimes=next.endpoints.iter().map(|e|self.runtime(e)).collect::<Result<Vec<_>>>().map_err(ConfigApplyRefusal::new)?;
        if let Some(registry)=self.registry.read().as_ref() {
            for runtime in runtimes { let profile=runtime.profile(); if registry.get(&profile.profile_id).is_none() { registry.install(runtime); } }
        }
        *current=(change.desired_revision,next);
        let detail="端点目录已采用，默认模型在下次启动时读取。".to_owned();
        Ok(ConfigApplyOutcome{adopted:vec![ConfigAdoption{consumer_id:self.consumer(),adopted_revision:change.desired_revision,
            adopted_at_commit:change.updated_commit,detail:detail.clone()}],observation_refs:vec![],detail})
    }
}

use axum::{Json, extract::State, http::{HeaderMap, StatusCode}};
use crate::{api::ApiState, config_service::{ConfigActor,ConfigApplyRequest}};

type ApiReply = std::result::Result<Json<Value>, (StatusCode, Json<Value>)>;
fn failure(status: StatusCode, error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"error":error.to_string()})))
}
fn authorized<'a>(state: &'a ApiState, headers: &HeaderMap) -> Result<(&'a Endpoints, &'a crate::config_service::ConfigService, shenko_types::object::ObjectRef), (StatusCode, Json<Value>)> {
    let owner=state.owner.as_ref().ok_or_else(||failure(StatusCode::SERVICE_UNAVAILABLE,"安装所有者服务不可用"))?;
    let principal=owner.require_owner(headers).map_err(|_|failure(StatusCode::FORBIDDEN,"需要安装所有者凭据"))?;
    let endpoints=state.endpoints.as_deref().ok_or_else(||failure(StatusCode::SERVICE_UNAVAILABLE,"端点管理未安装"))?;
    let config=state.config.as_deref().ok_or_else(||failure(StatusCode::SERVICE_UNAVAILABLE,"配置服务未安装"))?;
    Ok((endpoints,config,principal))
}

pub(crate) async fn list(State(state): State<ApiState>, headers: HeaderMap) -> ApiReply {
    let (service, config, _) = authorized(&state,&headers)?;
    let view=config.read(NAMESPACE,KEY).map_err(|e|failure(StatusCode::INTERNAL_SERVER_ERROR,e))?;
    Ok(Json(json!({"settings":service.settings(),"revision":view.entry.map_or(0,|e|e.desired_revision),"running_model":service.running_model()})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Probe { connection: EndpointConnection, id: Option<EntityId>, key: Option<String> }
pub(crate) async fn probe(State(state): State<ApiState>,headers: HeaderMap,Json(request): Json<Probe>) -> ApiReply {
    let (service,_,_)=authorized(&state,&headers)?;
    let key=service.probe_key(&request.connection,request.id,request.key).map_err(|e|failure(StatusCode::BAD_REQUEST,e))?;
    let models=shenko_broker::model_catalog::discover(&request.connection,key.as_deref()).await.map_err(|e|failure(StatusCode::UNPROCESSABLE_ENTITY,e))?;
    Ok(Json(json!({"models":models,"observed_at":chrono::Utc::now()})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Save { id:EntityId, name:String, connection:EndpointConnection, model:String, key:Option<String>,
    select:bool, expected_revision:u64, origin:EntityId }

pub(crate) async fn save(State(state): State<ApiState>, headers:HeaderMap, Json(request):Json<Save>) -> ApiReply {
    let (service,config,principal)=authorized(&state,&headers)?;
    let _save=service.saves.lock();
    if request.origin == EntityId::nil() { return Err(failure(StatusCode::BAD_REQUEST,"保存请求需要有效身份")); }
    let origin=format!("owner.endpoint/{}/{}",service.installation,request.origin);
    let store=config.store();
    let previous=store.config_change_by_origin(&origin,KEY).map_err(|e|failure(StatusCode::INTERNAL_SERVER_ERROR,e))?;
    let view=config.read(NAMESPACE,KEY).map_err(|e|failure(StatusCode::INTERNAL_SERVER_ERROR,e))?;
    let revision=view.entry.as_ref().map_or(0,|entry|entry.desired_revision);
    if previous.as_ref().map_or(revision,|c|c.expected_base_revision)!=request.expected_revision {
        return Err(failure(StatusCode::CONFLICT,"端点修订已更新，请重新读取"));
    }
    // 重放必须从原请求看到的修订开始，包括随后被其他端点更改的列表与默认选择。
    let mut settings=match &previous {
        Some(change) => change.base_snapshot_ref.as_ref().map(|r|read_settings(store,r)).transpose()
            .map_err(|e|failure(StatusCode::INTERNAL_SERVER_ERROR,e))?.unwrap_or_default(),
        None => view.desired_value.map(serde_json::from_value::<EndpointSettings>).transpose()
            .map_err(|e|failure(StatusCode::INTERNAL_SERVER_ERROR,e))?.unwrap_or_default(),
    };
    let old=settings.endpoints.iter().find(|r|r.id==request.id);
    let credential=match &request.key {
        Some(_) => Some(EntityId::derived("shenko.endpoint-key.v1",origin.as_bytes())),
        None if request.connection.auth!=CatalogAuth::None => old.and_then(|row|row.credential),
        None => None,
    };
    let key=match (request.key.as_ref(),credential) {
        (Some(key),_) => Some(key.clone()),
        (None,Some(id)) => Some(service.key(&request.connection,id).map_err(|e|failure(StatusCode::BAD_REQUEST,e))?),
        (None,None) => None,
    };
    request.connection.profile("endpoint",&request.model,key.as_deref(),DOMAIN).map_err(|e|failure(StatusCode::BAD_REQUEST,e))?;
    let row=SavedEndpoint{id:request.id,name:request.name,connection:request.connection.clone(),model:request.model,credential};
    if let Some(existing)=settings.endpoints.iter_mut().find(|r|r.id==row.id) { *existing=row; } else { settings.endpoints.push(row); }
    if request.select { settings.selected=Some(request.id); } else if settings.selected==Some(request.id) { settings.selected=None; }
    settings.validate().map_err(|e|failure(StatusCode::BAD_REQUEST,e))?;
    if let (Some(key),Some(id))=(request.key,credential) {
        service.store_key(id,&request.connection,key).map_err(|e|failure(StatusCode::CONFLICT,e))?;
    }
    let result=config.apply(ConfigApplyRequest { namespace:NAMESPACE.into(),logical_key:KEY.into(), origin_identity:origin,
        actor:ConfigActor::Owner{principal_ref:principal},desired:json!(settings),expected_base_revision:Some(request.expected_revision),coordinating_task_id:None })
        .map_err(|e|failure(match e { crate::config_service::ConfigError::BaseConfigStale(_) | crate::config_service::ConfigError::LogicalKeyReused(_) => StatusCode::CONFLICT,_=>StatusCode::BAD_REQUEST },e))?;
    if result.effect_status()!=shenko_types::operation::EffectStatus::Complete {
        return Err(failure(StatusCode::CONFLICT,result.change.receipt.map(|r|r.detail).unwrap_or_else(||"保存结果待核对".into())));
    }
    let latest=config.read(NAMESPACE,KEY).map_err(|e|failure(StatusCode::INTERNAL_SERVER_ERROR,e))?;
    Ok(Json(json!({"settings":service.settings(),"revision":latest.entry.map_or(0,|e|e.desired_revision),"running_model":service.running_model(),
        "receipt_revision":result.change.desired_revision,"receipt":result.change.receipt.map(|r|r.receipt_id)})))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    #[test]
    fn endpoint_keys_remain_readable_from_the_legacy_private_dir() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-endpoint-legacy-{}", EntityId::new()));
        let legacy = dir.join("legacy");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&legacy)?;
        let installation = EntityId::new();
        let id = EntityId::new();
        let connection = EndpointConnection {
            url: "http://127.0.0.1:1234/v1".into(),
            protocol: shenko_broker::ApiProtocol::OpenAiCompletions,
            auth: CatalogAuth::Bearer,
        };
        let mut file = private_file(&legacy.join(id.to_string()), true)?;
        serde_json::to_writer(&mut file, &PrivateKey { connection: connection.clone(), key: "legacy-secret".into() })?;
        file.flush()?;
        file.sync_all()?;
        drop(file);

        let endpoints = Endpoints {
            key_dir: dir.join("new"),
            legacy_key_dir: Some(legacy),
            saves: Mutex::new(()),
            installation,
            current: RwLock::new((0, EndpointSettings::default())),
            registry: RwLock::new(None),
            startup: RwLock::new(None),
        };
        assert_eq!(endpoints.key(&connection, id)?, "legacy-secret");
        assert!(!endpoints.key_dir.exists());
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn endpoint_keys_use_the_private_data_dir_without_home_or_xdg() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-endpoint-keys-{}", EntityId::new()));
        fs::create_dir_all(&dir)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let installation = EntityId::new();
        let endpoints = Endpoints::open(store.clone(), installation, &dir)?;
        let connection = EndpointConnection {
            url: "http://127.0.0.1:1234/v1".into(),
            protocol: shenko_broker::ApiProtocol::OpenAiCompletions,
            auth: CatalogAuth::Bearer,
        };
        let id = EntityId::new();
        assert_eq!(endpoints.store_key(id, &connection, "fixture-secret".into())?, id);
        assert_eq!(endpoints.key(&connection, id)?, "fixture-secret");

        let key_dir = dir.join("bootstrap").join("endpoint-keys");
        let key_file = key_dir.join(id.to_string());
        assert_eq!(fs::metadata(&key_dir)?.permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&key_file)?.permissions().mode() & 0o777, 0o600);
        assert!(!dir.join(".config").exists());

        drop(endpoints);
        drop(store);
        let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let endpoints = Endpoints::open(reopened, installation, &dir)?;
        assert_eq!(endpoints.key(&connection, id)?, "fixture-secret");
        drop(endpoints);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
