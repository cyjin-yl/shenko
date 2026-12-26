//! 腾讯 OpenAPI v2 操作表。每项的 HTTP 方法和路径同时约束 schema、寻址和实际请求。
//! 路径只来自静态声明。路径参数从请求体移除，其余 GET 参数按查询串编码。
//! 来源 https://bot.q.qq.com/wiki/develop/api-v2/ 和腾讯 botpy/api.py。
//!
//! - `interaction_ack` → `PUT /interactions/{interaction_id}`
//! - `generate_url_link` → `POST /v2/generate_url_link`
//! - `menu_get` → `GET /v2/menu`
//! - `menu_set` → `PUT /v2/menu`
//! - `panels_list` → `GET /v2/panels`
//! - `panel_create` → `POST /v2/panels`
//! - `panel_get` → `GET /v2/panels/{panel_id}`
//! - `panel_update` → `PUT /v2/panels/{panel_id}`
//! - `panel_delete` → `DELETE /v2/panels/{panel_id}`
//! - `panel_target_update` → `PUT /v2/panels/{panel_id}/target`
//! - `bot_me` → `GET /users/@me`
//! - `guilds_list` → `GET /users/@me/guilds`
//! - `guild_info` → `GET /guilds/{guild_id}`
//! - `guild_channels` → `GET /guilds/{guild_id}/channels`
//! - `channel_info` → `GET /channels/{channel_id}`
//! - `channel_update` → `PATCH /channels/{channel_id}`
//! - `channel_create` → `POST /guilds/{guild_id}/channels`
//! - `channel_delete` → `DELETE /channels/{channel_id}`
//! - `guild_members` → `GET /guilds/{guild_id}/members`
//! - `guild_member` → `GET /guilds/{guild_id}/members/{user_id}`
//! - `guild_member_remove` → `DELETE /guilds/{guild_id}/members/{user_id}`
//! - `guild_roles` → `GET /guilds/{guild_id}/roles`
//! - `guild_role_create` → `POST /guilds/{guild_id}/roles`
//! - `guild_role_update` → `PATCH /guilds/{guild_id}/roles/{role_id}`
//! - `guild_role_delete` → `DELETE /guilds/{guild_id}/roles/{role_id}`
//! - `guild_role_members` → `GET /guilds/{guild_id}/roles/{role_id}/members`
//! - `guild_role_add` → `PUT /guilds/{guild_id}/members/{user_id}/roles/{role_id}`
//! - `guild_role_remove` → `DELETE /guilds/{guild_id}/members/{user_id}/roles/{role_id}`
//! - `guild_mute` → `PATCH /guilds/{guild_id}/mute` 或 `PATCH /guilds/{guild_id}/members/{user_id}/mute`
//! - `guild_message_setting` → `GET /guilds/{guild_id}/message/setting`
//! - `guild_permissions` → `GET /guilds/{guild_id}/api_permission`
//! - `guild_permission_demand` → `POST /guilds/{guild_id}/api_permission/demand`
//! - `channel_member_permissions` → `GET /channels/{channel_id}/members/{user_id}/permissions`
//! - `channel_member_permissions_set` → `PUT /channels/{channel_id}/members/{user_id}/permissions`
//! - `channel_role_permissions` → `GET /channels/{channel_id}/roles/{role_id}/permissions`
//! - `channel_role_permissions_set` → `PUT /channels/{channel_id}/roles/{role_id}/permissions`
//! - `channel_online` → `GET /channels/{channel_id}/online_nums`
//! - `channel_message_get` → `GET /channels/{channel_id}/messages/{message_id}`
//! - `reaction_add` → `PUT /channels/{channel_id}/messages/{message_id}/reactions/{type}/{id}`
//! - `reaction_remove` → `DELETE /channels/{channel_id}/messages/{message_id}/reactions/{type}/{id}`
//! - `reaction_users` → `GET /channels/{channel_id}/messages/{message_id}/reactions/{type}/{id}`
//! - `channel_pins_list` → `GET /channels/{channel_id}/pins`
//! - `channel_pin_add` → `PUT /channels/{channel_id}/pins/{message_id}`
//! - `channel_pin_remove` → `DELETE /channels/{channel_id}/pins/{message_id}`
//! - `channel_schedules_list` → `GET /channels/{channel_id}/schedules`
//! - `channel_schedule_create` → `POST /channels/{channel_id}/schedules`
//! - `channel_schedule_delete` → `DELETE /channels/{channel_id}/schedules/{schedule_id}`
//! - `channel_threads_list` → `GET /channels/{channel_id}/threads`
//! - `channel_thread_get` → `GET /channels/{channel_id}/threads/{thread_id}`
//! - `channel_thread_create` → `PUT /channels/{channel_id}/threads`
//! - `channel_thread_delete` → `DELETE /channels/{channel_id}/threads/{thread_id}`
//! - `channel_audio` → `POST /channels/{channel_id}/audio`
//! - `channel_mic_on` → `PUT /channels/{channel_id}/mic`
//! - `channel_mic_off` → `DELETE /channels/{channel_id}/mic`
//! - `dms_create` → `POST /users/@me/dms`
//! - `dms_send` → `POST /dms/{guild_id}/messages`
//! - `dms_retract` → `DELETE /dms/{guild_id}/messages/{message_id}`
//! - `media_images_list` → `GET /v2/media-images`
//! - `media_image_delete` → `DELETE /v2/media-images/{image_id}/delete`

use serde_json::{Value, json};
use shenko_types::channel::ChannelOperation;
use std::sync::LazyLock;

pub(super) const AUDIENCE: &str = "qqo-platform";

// ChannelOperation 没有效果字段。将效果绑定到请求方法，在适配器内区分读取失败和写入结果未知。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    None,
    External,
}

pub fn effect(name: &str) -> Effect {
    if matches!(
        name,
        "user_info"
            | "group_info"
            | "bot_state"
            | "member_list"
            | "member_info"
            | "blacklist_list"
            | "join_requests"
            | "restrict_chat_status"
            | "announce_list"
            | "strategy_list"
    ) || endpoint(name).is_some_and(|e| e.method == Method::Get)
    {
        Effect::None
    } else {
        Effect::External
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

pub(super) struct Endpoint {
    pub operation: ChannelOperation,
    pub method: Method,
    path: &'static str,
}

pub(super) fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
pub(super) fn id() -> Value {
    json!({"type":"string","minLength":1,"pattern":"\\S"})
}

fn path_param(segment: &str) -> Option<&str> {
    segment.strip_prefix('{')?.strip_suffix('}')
}

impl Endpoint {
    pub fn request(&self, p: &Value) -> Result<(String, Value), String> {
        let mut body = p.clone();
        let mut path = String::new();
        for segment in self.path.split('/').skip(1) {
            path.push('/');
            if let Some(key) = path_param(segment) {
                let value = body
                    .as_object_mut()
                    .and_then(|o| o.remove(key))
                    .ok_or_else(|| format!("缺少 {key}"))?;
                let value = if let Some(s) = value.as_str() {
                    s.to_owned()
                } else if let Some(n) = value.as_u64() {
                    n.to_string()
                } else {
                    return Err(format!("无效的 {key}"));
                };
                if matches!(value.as_str(), "" | "." | "..") {
                    return Err(format!("无效的 {key}"));
                }
                path.push_str(&super::api::encode_segment(&value));
            } else {
                path.push_str(segment);
            }
        }
        if self.operation.name == "guild_mute"
            && let Some(user) = body.as_object_mut().and_then(|o| o.remove("user_id"))
        {
            let user = user
                .as_str()
                .filter(|s| !matches!(*s, "" | "." | ".."))
                .ok_or("无效的 user_id")?;
            path = format!(
                "/guilds/{}/members/{}/mute",
                super::api::encode_segment(p["guild_id"].as_str().ok_or("缺少 guild_id")?),
                super::api::encode_segment(user)
            );
        }
        if self.method == Method::Get || self.operation.name == "dms_retract" {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            for (key, value) in body.as_object().ok_or("参数应为对象")? {
                if let Some(text) = value.as_str() {
                    query.append_pair(key, text);
                } else {
                    query.append_pair(key, &value.to_string());
                }
            }
            let query = query.finish();
            if !query.is_empty() {
                path.push('?');
                path.push_str(&query);
            }
            body = Value::Null;
        }
        Ok((path, body))
    }
}

pub(super) fn endpoint(name: &str) -> Option<&'static Endpoint> {
    ENDPOINTS.iter().find(|e| e.operation.name == name)
}

pub(super) static ENDPOINTS: LazyLock<Vec<Endpoint>> = LazyLock::new(|| {
    use Method::*;
    let mut endpoints = vec![];
    let mut add = |name: &'static str,
                   method: Method,
                   path: &'static str,
                   description: &'static str,
                   mut fields: Value,
                   required: &[&str]| {
        let mut required = required.to_vec();
        let mut audience = "";
        for key in path.split('/').filter_map(path_param) {
            if audience.is_empty() {
                audience = key;
            }
            fields[key] = if key == "type" {
                json!({"type":"integer","minimum":1})
            } else {
                id()
            };
            required.push(key);
        }
        if name == "dms_create" {
            audience = "recipient_id";
        }
        let mut params = object(fields, &required);
        match name {
            "guild_mute" => {
                params["oneOf"] =
                    json!([{"required":["mute_seconds"]},{"required":["mute_end_timestamp"]}]);
                params["not"] = json!({"required":["user_id","user_ids"]});
            }
            "panel_target_update" => {
                params["oneOf"] =
                    json!([{"required":["user_openids"]},{"required":["group_openids"]}])
            }
            "dms_send" => {
                params["anyOf"] = json!([{"required":["content"]},{"required":["embed"]},{"required":["ark"]},{"required":["markdown"]},{"required":["image"]}])
            }
            "channel_update"
            | "guild_role_update"
            | "guild_role_create"
            | "channel_member_permissions_set"
            | "channel_role_permissions_set" => params["minProperties"] = json!(required.len() + 1),
            _ => {}
        }
        endpoints.push(Endpoint {
            operation: ChannelOperation {
                name,
                audience: AUDIENCE,
                id_param: audience,
                description,
                params,
            },
            method,
            path,
        });
    };
    let string = json!({"type":"string"});
    let int = json!({"type":"integer"});
    let obj = json!({"type":"object"});
    let ids = json!({"type":"array","items":id(),"minItems":1});
    let items = |max| json!({"type":"object","required":["items"],"properties":{"items":{"type":"array","items":obj,"maxItems":max}}});
    let limit = |max| json!({"type":"integer","minimum":1,"maximum":max});
    let scope = json!({"type":"string","enum":["c2c","group","channel","dm"]});
    let targets = json!({"type":"array","items":id(),"minItems":1,"maxItems":20});
    add(
        "interaction_ack",
        Put,
        "/interactions/{interaction_id}",
        "回应互动，仅回应一次。code 0 成功、1 失败、2 频繁、3 重复、4 无权限、5 仅管理员。",
        json!({"code":{"type":"integer","minimum":0,"maximum":5}}),
        &["code"],
    );
    add(
        "generate_url_link",
        Post,
        "/v2/generate_url_link",
        "生成机器人分享链接。",
        json!({"callback_data":{"type":"string","maxLength":32}}),
        &[],
    );
    add(
        "menu_get",
        Get,
        "/v2/menu",
        "读取全局单聊菜单。",
        json!({}),
        &[],
    );
    add(
        "menu_set",
        Put,
        "/v2/menu",
        "替换全局单聊菜单，menu.items 最多十项。",
        json!({"menu":items(10)}),
        &["menu"],
    );
    add(
        "panels_list",
        Get,
        "/v2/panels",
        "按场景查询指令面板。",
        json!({"scope":scope,"cursor":string,"limit":limit(50)}),
        &["scope"],
    );
    add(
        "panel_create",
        Post,
        "/v2/panels",
        "创建指令面板。",
        json!({"scope":scope,"target_type":{"enum":["all","specific"]},"group_openids":targets,"user_openids":targets,"panel":items(20)}),
        &["scope", "panel"],
    );
    add(
        "panel_get",
        Get,
        "/v2/panels/{panel_id}",
        "查询面板。",
        json!({}),
        &[],
    );
    add(
        "panel_update",
        Put,
        "/v2/panels/{panel_id}",
        "替换面板内容。",
        json!({"panel":items(20)}),
        &["panel"],
    );
    add(
        "panel_delete",
        Delete,
        "/v2/panels/{panel_id}",
        "删除面板。",
        json!({}),
        &[],
    );
    add(
        "panel_target_update",
        Put,
        "/v2/panels/{panel_id}/target",
        "增删面板关联用户或群。",
        json!({"op":{"enum":["add","del"]},"user_openids":targets,"group_openids":targets}),
        &["op"],
    );
    add(
        "bot_me",
        Get,
        "/users/@me",
        "读取机器人资料。",
        json!({}),
        &[],
    );
    add(
        "guilds_list",
        Get,
        "/users/@me/guilds",
        "查询机器人加入的频道。",
        json!({"before":id(),"after":id(),"limit":limit(100)}),
        &[],
    );
    add(
        "guild_info",
        Get,
        "/guilds/{guild_id}",
        "查询频道详情。",
        json!({}),
        &[],
    );
    add(
        "guild_channels",
        Get,
        "/guilds/{guild_id}/channels",
        "查询子频道列表。",
        json!({}),
        &[],
    );
    add(
        "channel_info",
        Get,
        "/channels/{channel_id}",
        "读取子频道信息。",
        json!({}),
        &[],
    );
    let mut channel = json!({"name":id(),"position":int,"parent_id":string,"private_type":int,"speak_permission":int});
    add(
        "channel_update",
        Patch,
        "/channels/{channel_id}",
        "修改子频道。",
        channel.clone(),
        &[],
    );
    channel["type"] = int.clone();
    channel["sub_type"] = int.clone();
    channel["private_user_ids"] = ids.clone();
    channel["application_id"] = id();
    add(
        "channel_create",
        Post,
        "/guilds/{guild_id}/channels",
        "创建子频道。",
        channel,
        &["name", "type"],
    );
    add(
        "channel_delete",
        Delete,
        "/channels/{channel_id}",
        "删除子频道。",
        json!({}),
        &[],
    );
    add(
        "guild_members",
        Get,
        "/guilds/{guild_id}/members",
        "分页查询频道成员。",
        json!({"after":id(),"limit":limit(400)}),
        &[],
    );
    add(
        "guild_member",
        Get,
        "/guilds/{guild_id}/members/{user_id}",
        "查询频道成员。",
        json!({}),
        &[],
    );
    add(
        "guild_member_remove",
        Delete,
        "/guilds/{guild_id}/members/{user_id}",
        "移除频道成员。",
        json!({"add_blacklist":{"type":"boolean"},"delete_history_msg_days":{"enum":[-1,0,3,7,15,30]}}),
        &[],
    );
    add(
        "guild_roles",
        Get,
        "/guilds/{guild_id}/roles",
        "查询频道身份组。",
        json!({}),
        &[],
    );
    let role = json!({"name":id(),"color":int,"hoist":{"enum":[0,1]}});
    add(
        "guild_role_create",
        Post,
        "/guilds/{guild_id}/roles",
        "创建身份组。",
        role.clone(),
        &[],
    );
    add(
        "guild_role_update",
        Patch,
        "/guilds/{guild_id}/roles/{role_id}",
        "修改身份组。",
        role,
        &[],
    );
    add(
        "guild_role_delete",
        Delete,
        "/guilds/{guild_id}/roles/{role_id}",
        "删除身份组。",
        json!({}),
        &[],
    );
    add(
        "guild_role_members",
        Get,
        "/guilds/{guild_id}/roles/{role_id}/members",
        "查询身份组成员。",
        json!({"start_index":id(),"limit":limit(400)}),
        &[],
    );
    let member = json!({"channel":object(json!({"id":id()}),&["id"])});
    add(
        "guild_role_add",
        Put,
        "/guilds/{guild_id}/members/{user_id}/roles/{role_id}",
        "添加身份组成员。",
        member.clone(),
        &[],
    );
    add(
        "guild_role_remove",
        Delete,
        "/guilds/{guild_id}/members/{user_id}/roles/{role_id}",
        "移除身份组成员。",
        member,
        &[],
    );
    let seconds = json!({"type":"string","pattern":"^[0-9]+$"});
    // 传 user_id 时使用 PATCH /guilds/{guild_id}/members/{user_id}/mute。
    add(
        "guild_mute",
        Patch,
        "/guilds/{guild_id}/mute",
        "禁言指定成员 user_id、批量 user_ids 或全频道。秒数为字符串，0 解除。",
        json!({"user_id":id(),"user_ids":ids,"mute_seconds":seconds,"mute_end_timestamp":seconds}),
        &[],
    );
    add(
        "guild_message_setting",
        Get,
        "/guilds/{guild_id}/message/setting",
        "读取消息频率设置。",
        json!({}),
        &[],
    );
    add(
        "guild_permissions",
        Get,
        "/guilds/{guild_id}/api_permission",
        "查询机器人权限。",
        json!({}),
        &[],
    );
    add(
        "guild_permission_demand",
        Post,
        "/guilds/{guild_id}/api_permission/demand",
        "发送接口授权链接。",
        json!({"channel_id":id(),"api_identify":obj,"desc":id()}),
        &["channel_id", "api_identify", "desc"],
    );
    let permissions = json!({"add":seconds,"remove":seconds});
    add(
        "channel_member_permissions",
        Get,
        "/channels/{channel_id}/members/{user_id}/permissions",
        "查询成员权限。",
        json!({}),
        &[],
    );
    add(
        "channel_member_permissions_set",
        Put,
        "/channels/{channel_id}/members/{user_id}/permissions",
        "修改成员权限。",
        permissions.clone(),
        &[],
    );
    add(
        "channel_role_permissions",
        Get,
        "/channels/{channel_id}/roles/{role_id}/permissions",
        "查询身份组权限。",
        json!({}),
        &[],
    );
    add(
        "channel_role_permissions_set",
        Put,
        "/channels/{channel_id}/roles/{role_id}/permissions",
        "修改身份组权限。",
        permissions,
        &[],
    );
    add(
        "channel_online",
        Get,
        "/channels/{channel_id}/online_nums",
        "查询在线人数。",
        json!({}),
        &[],
    );
    add(
        "channel_message_get",
        Get,
        "/channels/{channel_id}/messages/{message_id}",
        "读取子频道消息。",
        json!({}),
        &[],
    );
    let reaction = "/channels/{channel_id}/messages/{message_id}/reactions/{type}/{id}";
    add(
        "reaction_add",
        Put,
        reaction,
        "添加表情表态。",
        json!({}),
        &[],
    );
    add(
        "reaction_remove",
        Delete,
        reaction,
        "移除自身表态。",
        json!({}),
        &[],
    );
    add(
        "reaction_users",
        Get,
        reaction,
        "分页查询表态用户。",
        json!({"cookie":string,"limit":limit(50)}),
        &[],
    );
    add(
        "channel_pins_list",
        Get,
        "/channels/{channel_id}/pins",
        "读取子频道精华消息。",
        json!({}),
        &[],
    );
    add(
        "channel_pin_add",
        Put,
        "/channels/{channel_id}/pins/{message_id}",
        "添加子频道精华消息。",
        json!({}),
        &[],
    );
    add(
        "channel_pin_remove",
        Delete,
        "/channels/{channel_id}/pins/{message_id}",
        "删除子频道精华消息。",
        json!({}),
        &[],
    );
    add(
        "channel_schedules_list",
        Get,
        "/channels/{channel_id}/schedules",
        "查询日程（腾讯文档标为已下线）。",
        json!({"since":{"type":"integer","minimum":0}}),
        &[],
    );
    add(
        "channel_schedule_create",
        Post,
        "/channels/{channel_id}/schedules",
        "创建日程（腾讯文档标为已下线）。",
        json!({"schedule":obj}),
        &["schedule"],
    );
    add(
        "channel_schedule_delete",
        Delete,
        "/channels/{channel_id}/schedules/{schedule_id}",
        "删除日程（腾讯文档标为已下线）。",
        json!({}),
        &[],
    );
    add(
        "channel_threads_list",
        Get,
        "/channels/{channel_id}/threads",
        "查询帖子。",
        json!({}),
        &[],
    );
    add(
        "channel_thread_get",
        Get,
        "/channels/{channel_id}/threads/{thread_id}",
        "读取帖子。",
        json!({}),
        &[],
    );
    add(
        "channel_thread_create",
        Put,
        "/channels/{channel_id}/threads",
        "发表帖子。",
        json!({"title":id(),"content":id(),"format":int}),
        &["title", "content", "format"],
    );
    add(
        "channel_thread_delete",
        Delete,
        "/channels/{channel_id}/threads/{thread_id}",
        "删除帖子。",
        json!({}),
        &[],
    );
    add(
        "channel_audio",
        Post,
        "/channels/{channel_id}/audio",
        "控制音频。",
        json!({"audio_url":string,"text":string,"status":int}),
        &["status"],
    );
    add(
        "channel_mic_on",
        Put,
        "/channels/{channel_id}/mic",
        "机器人上麦。",
        json!({}),
        &[],
    );
    add(
        "channel_mic_off",
        Delete,
        "/channels/{channel_id}/mic",
        "机器人下麦。",
        json!({}),
        &[],
    );
    add(
        "dms_create",
        Post,
        "/users/@me/dms",
        "创建频道私信会话。",
        json!({"recipient_id":id(),"source_guild_id":id()}),
        &["recipient_id", "source_guild_id"],
    );
    add(
        "dms_send",
        Post,
        "/dms/{guild_id}/messages",
        "通过私信会话的 guild_id 发送消息。",
        json!({"content":id(),"image":id(),"embed":obj,"ark":obj,"markdown":obj,"keyboard":obj,"message_reference":obj,"msg_id":id(),"event_id":id()}),
        &[],
    );
    add(
        "dms_retract",
        Delete,
        "/dms/{guild_id}/messages/{message_id}",
        "撤回频道私信。",
        json!({"hidetip":{"type":"boolean"}}),
        &[],
    );
    add(
        "media_images_list",
        Get,
        "/v2/media-images",
        "分页查询 Markdown 图片素材。",
        json!({"cursor":string}),
        &[],
    );
    add(
        "media_image_delete",
        Delete,
        "/v2/media-images/{image_id}/delete",
        "删除 Markdown 图片素材。",
        json!({}),
        &[],
    );
    endpoints
});
