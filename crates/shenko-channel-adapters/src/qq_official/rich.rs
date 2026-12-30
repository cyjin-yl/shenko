//! 富消息的操作参数和 QQ 请求体。普通消息和富消息共用发送、回执和撤回缓存。
//! 群、单聊分别使用 `POST /v2/groups/{group_openid}/messages`、
//! `POST /v2/users/{user_openid}/messages`，子频道使用 `POST /channels/{channel_id}/messages`。

use serde_json::{Value, json};
use shenko_types::channel::ChannelOperation;

use super::operations::{AUDIENCE, id, object};

pub(super) fn operations() -> Vec<ChannelOperation> {
    let keyboard = json!({"type":"object", "oneOf":[
        {"required":["id"],"properties":{"id":id()},"additionalProperties":false},
        {"required":["content"],"additionalProperties":false,"properties":{"content":{
            "type":"object","required":["rows"],"properties":{"rows":{
                "type":"array","minItems":1,"maxItems":5,"items":{"type":"object","required":["buttons"],
                "properties":{"buttons":{"type":"array","minItems":1,"maxItems":5,"items":{
                    "type":"object","required":["render_data","action"],"properties":{
                        "render_data":{"type":"object","required":["label"],"properties":{"label":id()}},
                        "action":{"type":"object","required":["type"],"properties":{"type":{"type":"integer"}}}
                    }}}}}
            }}}}
        }
    ]});
    let markdown = json!({"type":"object","oneOf":[
        {"required":["content"],"properties":{"content":{"type":"string","pattern":"\\S"},"force_verify_image_resource":{"type":"boolean"}},"additionalProperties":false},
        {"required":["custom_template_id","params"],"properties":{"custom_template_id":id(),"params":{
            "type":"array","items":{"type":"object","required":["key","values"],"properties":{
                "key":id(),"values":{"type":"array","items":{"type":"string"},"minItems":1}
            },"additionalProperties":false}}},"additionalProperties":false}
    ]});
    let ark = object(
        json!({"template_id":{"type":"integer"},"kv":{"type":"array","minItems":1,"items":{
            "type":"object","required":["key"],"anyOf":[{"required":["value"]},{"required":["obj"]}],
            "properties":{"key":id(),"value":{"type":"string"},"obj":{"type":"array","items":{"type":"object"}}}
        }}}),
        &["template_id", "kv"],
    );
    let embed = object(
        json!({"title":id(),"prompt":{"type":"string"},"thumbnail":object(json!({"url":id()}), &["url"]),
        "fields":{"type":"array","items":object(json!({"name":id()}), &["name"])}}),
        &["title"],
    );
    let link = json!({"type":"string","pattern":"^https://","maxLength":1024});
    let card = object(
        json!({"type":{"const":"tuwen"},"content":object(json!({
        "title":{"type":"string","minLength":1,"maxLength":50},"description":{"type":"string","minLength":1,"maxLength":200},
        "url":link,"pic_url":link}), &["title","description","url","pic_url"])}),
        &["type", "content"],
    );
    let suggest = json!({"type":"array","minItems":1,"maxItems":3,"items":object(json!({"text":{"type":"string","pattern":"\\S","maxLength":20}}), &["text"])});
    let mut ops = Vec::new();
    for (name, field, payload, description) in [
        (
            "send_text",
            "content",
            id(),
            "发送结构化文本，可附键盘。单聊可带建议，is_wakeup 发送互动召回并消耗额度。",
        ),
        (
            "send_markdown",
            "markdown",
            markdown,
            "发送原生 content 或 custom_template_id + params 模板 Markdown，可附键盘。支持 <qqbot-at-user id=\"...\" />、<qqbot-at-everyone />、链接和图片。",
        ),
        (
            "send_ark",
            "ark",
            ark,
            "发送 Ark 模板卡片，kv 可含 value 或嵌套 obj。需要平台授权。",
        ),
        (
            "send_embed",
            "embed",
            embed,
            "向文字子频道发送 Embed。频道私信请用 dms_send。",
        ),
        ("send_card", "card", card, "发送群或单聊图文卡片（tuwen）。"),
        (
            "send_media",
            "source",
            json!({"type":"string","pattern":"^(https://|/home/|blake3:|/objects/)"}),
            "向群或单聊发送图片、视频、语音或文件。source 取 /home/ 文件、blake3: 对象或公网 HTTPS。",
        ),
    ] {
        let mut props = json!({"target_id":id(),"scope":{"type":"string","enum":["private","group","channel"]},
            (field):payload,"msg_id":id(),"event_id":id(),"msg_seq":{"type":"integer","minimum":1},
            "message_reference":{"type":"object","required":["message_id"],"properties":{"message_id":id()}}});
        let mut required = vec!["scope", "target_id", field];
        if matches!(name, "send_card" | "send_media") {
            props["scope"]["enum"] = json!(["private", "group"]);
        } else {
            props["keyboard"] = keyboard.clone();
        }
        if name == "send_embed" {
            props["scope"]["enum"] = json!(["channel"]);
        } else {
            props["is_wakeup"] = json!({"type":"boolean"});
        }
        if matches!(name, "send_text" | "send_markdown") {
            props["suggest_prompt"] = suggest.clone();
        }
        if name == "send_media" {
            props["media_type"] = json!({"type":"string","enum":["image","video","voice","file"]});
            required.push("media_type");
            props["file_name"] = json!({"type":"string","minLength":1,"maxLength":255,"pattern":"^[^/\\\\\\u0000-\\u001f]+$"});
            props["reply_to"] = id();
            props["caption"] = json!({"type":"string"});
            props["content"] = json!({"type":"string"});
        }
        let mut params = object(props, &required);
        params["not"] = json!({"anyOf":[{"required":["msg_id","event_id"]},{"required":["reply_to","event_id"]},
            {"required":["msg_id","reply_to"]},{"required":["caption","content"]}]});
        params["if"] =
            json!({"anyOf":[{"required":["is_wakeup"]},{"required":["suggest_prompt"]}]});
        params["then"] = json!({"properties":{"scope":{"const":"private"}},
            "if":{"required":["is_wakeup"],"properties":{"is_wakeup":{"const":true}}},
            "then":{"not":{"anyOf":[{"required":["msg_id"]},{"required":["event_id"]},{"required":["reply_to"]}]}}});
        ops.push(ChannelOperation {
            name,
            description,
            audience: AUDIENCE,
            id_param: "target_id",
            params,
        });
    }
    ops.push(ChannelOperation {
        name: "send_input_notify",
        audience: AUDIENCE,
        id_param: "user_openid",
        description: "单独发送单聊输入中状态，持续 1 至 60 秒，不替换最近可撤回消息。",
        params: object(json!({"user_openid":id(),"input_second":{"type":"integer","minimum":1,"maximum":60},"msg_id":id(),"msg_seq":{"type":"integer","minimum":1}}), &["user_openid","input_second"]),
    });
    let mut params = object(
        json!({"user_openid":id(),"content":{"type":"string"},"msg_type":{"type":"integer","enum":[0,2]},
            "msg_id":id(),"event_id":id(),"msg_seq":{"type":"integer","minimum":1},
            "input_mode":{"enum":["append","replace"]},"is_wakeup":{"type":"boolean"},
            "suggest_prompt":suggest,
            "stream":{"type":"object","required":["index","state"],"additionalProperties":false,
                "properties":{"state":{"enum":[1,10,11,20]},"index":{"type":"integer","minimum":0},"id":id()},
                "if":{"properties":{"index":{"minimum":1}}},"then":{"required":["id"]}}
        }),
        &["user_openid", "content", "msg_type", "stream"],
    );
    params["not"] = json!({"required":["msg_id","event_id"]});
    params["if"] = json!({"required":["suggest_prompt"]});
    params["then"] = json!({"properties":{"stream":{"properties":{"state":{"const":20}}}}});
    ops.push(ChannelOperation{name:"send_stream_message",audience:AUDIENCE,id_param:"user_openid",params,
        description:"单聊流式分片。msg_type 0 文本、2 Markdown。stream.index 从 0 递增，续片带上一片返回的 id，state 1 生成中、10 结束、11 建议中、20 完成。"});
    let mut retract_params = object(
        json!({
            "scope": {"type": "string", "enum": ["group", "private", "channel"]},
            "target_id": id(),
            "message_id": id(),
            "operation_id": id(),
            "intent_id": id(),
            "message_hash": id(),
            "hidetip": {"type": "boolean"}
        }),
        &[],
    );
    retract_params["oneOf"] = json!([
        {
            "required": ["scope", "target_id", "message_id"],
            "not": {"anyOf": [{"required": ["operation_id"]}, {"required": ["intent_id"]}, {"required": ["message_hash"]}]}
        },
        {
            "required": ["operation_id"],
            "not": {"anyOf": [{"required": ["message_id"]}, {"required": ["intent_id"]}, {"required": ["message_hash"]}]}
        },
        {
            "required": ["intent_id"],
            "not": {"anyOf": [{"required": ["message_id"]}, {"required": ["operation_id"]}, {"required": ["message_hash"]}]}
        },
        {
            "required": ["message_hash"],
            "not": {"anyOf": [{"required": ["message_id"]}, {"required": ["operation_id"]}, {"required": ["intent_id"]}]}
        }
    ]);
    ops.push(ChannelOperation {
        name: "retract_message",
        audience: AUDIENCE,
        id_param: "",
        description: "撤回群、单聊或子频道消息。撤回自己刚发的消息可直接传 operation_id（或 intent_id、message_hash，支持完整 UUID 或唯一前缀），运行时会自动从已确认回执补全真实平台消息 ID 与目标；也可显式传 scope + target_id + message_id（须为完整未截断的 provider_message_id）。hidetip 仅用于子频道。",
        params: retract_params,
    });
    ops.push(ChannelOperation {
        name: "media_image_upload",
        audience: AUDIENCE,
        id_param: "",
        description: "上传 /home 或 CAS 图片为 Markdown 素材，返回 qqbot-media 引用。",
        params: object(
            json!({"source":{"type":"string","pattern":"^(/home/|blake3:|/objects/)"}}),
            &["source"],
        ),
    });
    ops
}

pub(super) fn scope(name: &str, p: &Value) -> Option<&'static str> {
    if matches!(name, "send_stream_message" | "send_input_notify") {
        return Some("private");
    }
    if !matches!(
        name,
        "send_text"
            | "send_markdown"
            | "send_ark"
            | "send_embed"
            | "send_card"
            | "send_media"
            | "retract_message"
    ) {
        return None;
    }
    match p["scope"].as_str()? {
        "private" => Some("private"),
        "group" => Some("group"),
        "channel" => Some("channel"),
        _ => None,
    }
}

/// `POST /v2/users/{user_openid}/stream_messages` 使用扁平字段，首片返回的 id 用于后续分片。
pub(super) fn body(name: &str, p: &Value) -> Value {
    let mut body = json!({});
    for key in [
        "msg_id",
        "event_id",
        "msg_seq",
        "keyboard",
        "message_reference",
        "input_mode",
        "is_wakeup",
        "suggest_prompt",
    ] {
        if let Some(value) = p.get(key) {
            body[key] = value.clone();
        }
    }
    if name == "send_input_notify" {
        body["msg_type"] = json!(6);
        body["input_notify"] = json!({"input_type":1,"input_second":p["input_second"]});
    } else if name == "send_stream_message" {
        body["content_raw"] = p["content"].clone();
        body["content_type"] = json!(if p["msg_type"] == 2 {
            "markdown"
        } else {
            "text"
        });
        body["index"] = p["stream"]["index"].clone();
        body["input_state"] = p["stream"]["state"].clone();
        if let Some(id) = p["stream"].get("id") {
            body["stream_msg_id"] = id.clone();
        }
    } else if name == "send_media" {
        body["msg_type"] = json!(7);
        if let Some(id) = p.get("reply_to") {
            body["msg_id"] = id.clone();
        }
        if let Some(caption) = p.get("caption").or_else(|| p.get("content")) {
            body["content"] = caption.clone();
        }
    } else {
        for (field, kind) in [
            ("content", 0),
            ("markdown", 2),
            ("ark", 3),
            ("embed", 4),
            ("card", 8),
        ] {
            if let Some(value) = p.get(field) {
                body[field] = value.clone();
                if p["scope"] != "channel" {
                    body["msg_type"] = json!(kind);
                }
            }
        }
    }
    body
}
