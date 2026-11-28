//! `API` 工具的 action 注册表。
//!
//! 这里只有数据：action 名、参数 schema、执行者、影响范围、门禁属性与示例。执行逻辑在
//! `tools/api.rs`；拆开是为了让 action 表与门禁/发送逻辑各自可读。
//!
//! `napcat.*`、`native.*`、`agent.*`、`api.*` 是分层命名空间。`executor` 声明谁来执行，
//! `reach` 区分本机操作、外部读取和对外写入；例如下载从外部读取，但由本进程执行。
//!
//! `specs()` 是内置动作的事实来源：注册表视图、发送范围校验与 owner 保护从这张表推导。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// action 类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Message,
    Query,
    Request,
    Admin,
    File,
    Profile,
    Agent,
    Media,
    Meta,
    Adapter,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Query => "query",
            Self::Request => "request",
            Self::Admin => "admin",
            Self::File => "file",
            Self::Profile => "profile",
            Self::Agent => "agent",
            Self::Media => "media",
            Self::Meta => "meta",
            Self::Adapter => "adapter",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "message" => Self::Message,
            "query" => Self::Query,
            "request" => Self::Request,
            "admin" => Self::Admin,
            "file" => Self::File,
            "profile" => Self::Profile,
            "agent" => Self::Agent,
            "media" => Self::Media,
            "meta" => Self::Meta,
            "adapter" => Self::Adapter,
            _ => return None,
        })
    }

    /// 是否会产生对外影响。
    pub fn is_outbound(self) -> bool {
        matches!(
            self,
            Self::Message | Self::Request | Self::Admin | Self::File | Self::Profile
        )
    }
}

/// 谁来执行这个动作。动作名只是命名空间，策略不从名字推断执行者。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Executor {
    /// 交给一个渠道执行；`wire` 是渠道那一侧的动作名（NapCat 的 OneBot 动作名）。
    Channel {
        channel: &'static str,
        wire: &'static str,
    },
    /// 本进程内置的实现。
    Builtin(Builtin),
    /// 交给宿主机配置的动作进程；`wire` 不带适配器命名空间。
    Adapter { adapter: String, wire: String },
}

/// 本进程内置动作的实现分组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// `api.list` / `api.help`：对注册表本身的查询。
    Meta,
    /// 主代理对自己上下文与 hold 的操作；任何子代理都不能调用。
    AgentState,
    /// 图片处理（读写 VFS 与本机字体）。
    Image,
    /// 下载外部 URL 到 VFS。
    Download,
}

/// 这个动作会不会离开本机、让别人看见。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// 只读写本机或 agent 自己的状态。
    Internal,
    /// 从外部读取（查询 QQ、下载）。
    ExternalRead,
    /// 对外产生后果（发消息、群管理、上传、改资料）。
    ExternalWrite,
}

impl Reach {
    /// 动作影响范围的 JSON 字段值。
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::ExternalRead => "external_read",
            Self::ExternalWrite => "external_write",
        }
    }
}

/// 一个 action 的元数据。
#[derive(Debug, Clone, PartialEq)]
pub struct ActionSpec<Text = &'static str> {
    /// 完整名，例如 `napcat.send_group_msg`。
    pub action: Text,
    pub category: Category,
    pub executor: Executor,
    pub reach: Reach,
    pub summary: Text,
    /// 参数 JSON Schema。
    pub params: Value,
    /// 返回字段说明。
    pub returns: Text,
    /// 是否需要 owner intent（发送、请求处理、破坏性操作）。
    pub requires_owner_intent: bool,
    /// 作用域字段（用于 send_scopes 与 chat 解析）。
    pub scope_field: Option<Text>,
    /// 目标 QQ 字段（用于 owner/master 保护）；与 scope_field 不同。
    pub target_field: Option<Text>,
    /// 是否属于破坏性动作；只有渠道动作的 QQ 目标参与 owner/master 保护。
    pub destructive: bool,
    pub examples: Vec<Text>,
}

impl ActionSpec {
    /// 顶层命名空间（第一段）；只用于按名查询，不代表执行者或影响范围。
    pub fn namespace(&self) -> &'static str {
        self.action.split_once('.').map(|(ns, _)| ns).unwrap_or("")
    }

    /// `hold` 期间是否可用。
    pub fn hold_allowed(&self) -> bool {
        !matches!(self.executor, Executor::Channel { .. })
    }
}

impl<Text: AsRef<str>> ActionSpec<Text> {
    /// 是否属于某个命名空间或其下层，例如 `native.media` 包含 `native.media.image.info`。
    pub fn in_namespace(&self, prefix: &str) -> bool {
        let prefix = prefix.trim_end_matches('.');
        self.action
            .as_ref()
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'))
    }
}

/// NapCat 表内的完整名由渠道命名空间和 OneBot 动作名拼成；只在构建表时拆开一次。
fn napcat_executor(action: &'static str) -> Executor {
    Executor::Channel {
        channel: "napcat",
        wire: action
            .strip_prefix("napcat.")
            .expect("NapCat registry entries must start with napcat."),
    }
}

fn send_spec(
    action: &'static str,
    summary: &'static str,
    scope_field: &'static str,
    params: Value,
    examples: &'static [&'static str],
) -> ActionSpec {
    ActionSpec {
        action,
        category: Category::Message,
        executor: napcat_executor(action),
        reach: Reach::ExternalWrite,
        summary,
        params,
        returns: "OneBot response; `data.message_id` for sends.",
        requires_owner_intent: true,
        scope_field: Some(scope_field),
        target_field: if scope_field == "user_id" {
            Some("user_id")
        } else {
            None
        },
        destructive: false,
        examples: examples.to_vec(),
    }
}

/// 全部内置 action。
pub fn specs() -> &'static [ActionSpec] {
    use std::sync::OnceLock;
    static SPECS: OnceLock<Vec<ActionSpec>> = OnceLock::new();
    SPECS.get_or_init(|| {
        let mut list = Vec::new();
        specs_napcat_message(&mut list);
        specs_napcat_query(&mut list);
        specs_napcat_request(&mut list);
        specs_napcat_admin_destructive(&mut list);
        specs_napcat_file(&mut list);
        specs_napcat_profile(&mut list);
        specs_agent(&mut list);
        specs_local_media_image(&mut list);
        specs_local_net(&mut list);
        specs_api(&mut list);
        list
    })
}

fn specs_napcat_message(list: &mut Vec<ActionSpec>) {
    // ---- napcat: message ----
    list.push(send_spec(
        "napcat.send_group_msg",
        "Send a message to a group.",
        "group_id",
        json!({
            "group_id": {"type": "number"},
            "message": {"description": "Message segment array or plain string. Media segments (image/record/video/file) take `file`: a VFS path, a public http(s) URL, or base64:// data."}
        }),
        &[r#"{"group_id":123,"message":[{"type":"text","data":{"text":"hello"}}]}"#],
    ));
    list.push(send_spec(
        "napcat.send_private_msg",
        "Send a message to a friend.",
        "user_id",
        json!({
            "user_id": {"type": "number"},
            "message": {"description": "Message segment array or plain string. Media segments (image/record/video/file) take `file`: a VFS path, a public http(s) URL, or base64:// data."}
        }),
        &[r#"{"user_id":10001,"message":"hello"}"#],
    ));
    // `send_msg` 的目标由 `chat_of` 的专门分支解析（group_id 或 user_id 二选一）；
    // 这里的 `user_id` 只决定 owner/master 保护读取哪个字段。
    list.push(send_spec(
        "napcat.send_msg",
        "Send a message by message_type/chat target. Give exactly one of group_id \
         (message_type \"group\") or user_id (message_type \"private\").",
        "user_id",
        json!({
            "message_type": {"type": "string", "description": "\"group\" or \"private\"; may be omitted."},
            "user_id": {"type": "number"},
            "group_id": {"type": "number"},
            "message": {"description": "Message segment array or plain string. Media segments (image/record/video/file) take `file`: a VFS path, a public http(s) URL, or base64:// data."}
        }),
        &[r#"{"message_type":"group","group_id":123,"message":"hello"}"#],
    ));

    let action = "napcat.delete_msg";
    list.push(ActionSpec {
        action,
        category: Category::Message,
        executor: napcat_executor(action),
        reach: Reach::ExternalWrite,
        summary: "Recall a message by id.",
        params: json!({"message_id": {"type": "number"}}),
        returns: "OneBot response.",
        requires_owner_intent: false,
        scope_field: None,
        target_field: None,
        destructive: false,
        examples: vec![r#"{"message_id":55555}"#],
    });
    let action = "napcat.set_msg_emoji_like";
    list.push(ActionSpec {
        action,
        category: Category::Message,
        executor: napcat_executor(action),
        reach: Reach::ExternalWrite,
        summary: "React to a message with an emoji.",
        params: json!({"message_id": {"type": "number"}, "emoji_id": {"type": "string"}}),
        returns: "OneBot response.",
        requires_owner_intent: false,
        scope_field: None,
        target_field: None,
        destructive: false,
        examples: vec![r#"{"message_id":55555,"emoji_id":"128077"}"#],
    });
    let action = "napcat.send_poke";
    list.push(ActionSpec {
        action,
        category: Category::Message,
        executor: napcat_executor(action),
        reach: Reach::ExternalWrite,
        summary: "Poke someone.",
        params: json!({"user_id": {"type": "number"}, "group_id": {"type": "number"}}),
        returns: "OneBot response.",
        requires_owner_intent: false,
        scope_field: Some("user_id"),
        target_field: Some("user_id"),
        destructive: false,
        examples: vec![r#"{"user_id":10001,"group_id":123}"#],
    });
}

fn specs_napcat_query(list: &mut Vec<ActionSpec>) {
    // ---- napcat: query ----
    for (action, summary, params, example) in [
        (
            "napcat.get_friend_list",
            "List friends.",
            json!({}),
            r#"{}"#,
        ),
        (
            "napcat.get_group_list",
            "List joined groups.",
            json!({}),
            r#"{}"#,
        ),
        (
            "napcat.get_group_member_list",
            "List members of a group.",
            json!({"group_id": {"type": "number"}}),
            r#"{"group_id":123}"#,
        ),
        (
            "napcat.get_group_member_info",
            "Get one member's profile.",
            json!({"group_id": {"type": "number"}, "user_id": {"type": "number"}}),
            r#"{"group_id":123,"user_id":10001}"#,
        ),
        (
            "napcat.get_group_info",
            "Get group profile.",
            json!({"group_id": {"type": "number"}}),
            r#"{"group_id":123}"#,
        ),
        (
            "napcat.get_msg",
            "Get one message by id.",
            json!({"message_id": {"type": "number"}}),
            r#"{"message_id":55555}"#,
        ),
        (
            "napcat.get_group_msg_history",
            "Get group message history.",
            json!({"group_id": {"type": "number"}, "message_seq": {"type": "number"}, "count": {"type": "number"}}),
            r#"{"group_id":123,"count":50}"#,
        ),
        (
            "napcat.get_friend_msg_history",
            "Get private message history.",
            json!({"user_id": {"type": "number"}, "message_seq": {"type": "number"}, "count": {"type": "number"}}),
            r#"{"user_id":10001,"count":50}"#,
        ),
        (
            "napcat.get_stranger_info",
            "Get a stranger's profile.",
            json!({"user_id": {"type": "number"}}),
            r#"{"user_id":10001}"#,
        ),
        (
            "napcat.get_login_info",
            "Get the logged-in account.",
            json!({}),
            r#"{}"#,
        ),
        (
            "napcat.get_version_info",
            "Get the NapCat version.",
            json!({}),
            r#"{}"#,
        ),
        (
            "napcat.get_status",
            "Get online status.",
            json!({}),
            r#"{}"#,
        ),
    ] {
        list.push(ActionSpec {
            action,
            category: Category::Query,
            executor: napcat_executor(action),
            reach: Reach::ExternalRead,
            summary,
            params,
            returns: "OneBot response; see NapCat docs for data fields.",
            requires_owner_intent: false,
            scope_field: None,
            target_field: None,
            destructive: false,
            examples: vec![example],
        });
    }
}

fn specs_napcat_request(list: &mut Vec<ActionSpec>) {
    // ---- napcat: request ----
    for (action, summary, params, example) in [
        (
            "napcat.set_friend_add_request",
            "Approve or reject a friend request.",
            json!({"flag": {"type": "string"}, "approve": {"type": "boolean"}, "remark": {"type": "string"}}),
            r#"{"flag":"f1","approve":true}"#,
        ),
        (
            "napcat.set_group_add_request",
            "Approve or reject a group request.",
            json!({"flag": {"type": "string"}, "sub_type": {"type": "string"}, "approve": {"type": "boolean"}, "reason": {"type": "string"}}),
            r#"{"flag":"f1","sub_type":"add","approve":true}"#,
        ),
    ] {
        list.push(ActionSpec {
            action,
            category: Category::Request,
            executor: napcat_executor(action),
            reach: Reach::ExternalWrite,
            summary,
            params,
            returns: "OneBot response.",
            requires_owner_intent: true,
            scope_field: None,
            target_field: None,
            destructive: false,
            examples: vec![example],
        });
    }
}

fn specs_napcat_admin_destructive(list: &mut Vec<ActionSpec>) {
    // ---- napcat: admin / destructive ----
    for (action, summary, params, example) in [
        (
            "napcat.set_group_kick",
            "Kick a member from a group.",
            json!({"group_id": {"type": "number"}, "user_id": {"type": "number"}, "reject_add_request": {"type": "boolean"}}),
            r#"{"group_id":123,"user_id":10001}"#,
        ),
        (
            "napcat.set_group_ban",
            "Mute a member in a group.",
            json!({"group_id": {"type": "number"}, "user_id": {"type": "number"}, "duration": {"type": "number"}}),
            r#"{"group_id":123,"user_id":10001,"duration":600}"#,
        ),
        (
            "napcat.set_group_whole_ban",
            "Mute the whole group.",
            json!({"group_id": {"type": "number"}, "enable": {"type": "boolean"}}),
            r#"{"group_id":123,"enable":true}"#,
        ),
        (
            "napcat.set_group_leave",
            "Leave a group.",
            json!({"group_id": {"type": "number"}, "is_dismiss": {"type": "boolean"}}),
            r#"{"group_id":123}"#,
        ),
        (
            "napcat.set_group_dismiss",
            "Dismiss a group (owner only).",
            json!({"group_id": {"type": "number"}}),
            r#"{"group_id":123}"#,
        ),
        (
            "napcat.set_group_card",
            "Change a member's group card.",
            json!({"group_id": {"type": "number"}, "user_id": {"type": "number"}, "card": {"type": "string"}}),
            r#"{"group_id":123,"user_id":10001,"card":"new"}"#,
        ),
        (
            "napcat.set_group_name",
            "Change a group's name.",
            json!({"group_id": {"type": "number"}, "group_name": {"type": "string"}}),
            r#"{"group_id":123,"group_name":"new"}"#,
        ),
        (
            "napcat.set_group_admin",
            "Grant or revoke group admin.",
            json!({"group_id": {"type": "number"}, "user_id": {"type": "number"}, "enable": {"type": "boolean"}}),
            r#"{"group_id":123,"user_id":10001,"enable":true}"#,
        ),
        (
            "napcat.send_group_notice",
            "Publish a group notice.",
            json!({"group_id": {"type": "number"}, "content": {"type": "string"}}),
            r#"{"group_id":123,"content":"hello"}"#,
        ),
    ] {
        // 只有真正带 `user_id` 的动作才有“目标用户”；全员禁言/退群/解散群
        // 作用于整个群，不冒充成用户目标。
        let member_target = matches!(
            action,
            "napcat.set_group_kick"
                | "napcat.set_group_ban"
                | "napcat.set_group_card"
                | "napcat.set_group_admin"
        );
        // 收缩暴露面的踢人、禁言 agent 可自主执行；
        // 改名片、改群名、发公告、授予权限属于扩张，需要 owner intent。
        let expands = matches!(
            action,
            "napcat.set_group_card"
                | "napcat.set_group_name"
                | "napcat.set_group_admin"
                | "napcat.send_group_notice"
                // 全员禁言/退群/解散会直接改变主人所在群的可达性，
                // 同样要求 owner intent（没有用户目标可做硬保护）。
                | "napcat.set_group_whole_ban"
                | "napcat.set_group_leave"
                | "napcat.set_group_dismiss"
        );
        list.push(ActionSpec {
            action,
            category: Category::Admin,
            executor: napcat_executor(action),
            reach: Reach::ExternalWrite,
            summary,
            params,
            returns: "OneBot response.",
            requires_owner_intent: expands,
            scope_field: Some("group_id"),
            target_field: if member_target { Some("user_id") } else { None },
            destructive: true,
            examples: vec![example],
        });
    }
}

fn specs_napcat_file(list: &mut Vec<ActionSpec>) {
    // ---- napcat: file ----
    // 查询下载链接与空间只读，受 receive_scopes 约束，无需 approve 确认。
    // 上传需要 owner intent；只有私聊上传使用目标 QQ，删除则标为破坏性。
    for (
        action,
        summary,
        params,
        example,
        category,
        requires_owner_intent,
        scope_field,
        target_field,
        destructive,
    ) in [
        (
            "napcat.upload_group_file",
            "Upload a file to a group.",
            json!({"group_id": {"type": "number"}, "file": {"type": "string", "description": "A VFS path, a public http(s) URL, or base64:// data."}, "name": {"type": "string"}}),
            r#"{"group_id":123,"file":"/data/x.bin","name":"x.bin"}"#,
            Category::File,
            true,
            Some("group_id"),
            None,
            false,
        ),
        (
            "napcat.upload_private_file",
            "Upload a file to a friend.",
            json!({"user_id": {"type": "number"}, "file": {"type": "string", "description": "A VFS path, a public http(s) URL, or base64:// data."}, "name": {"type": "string"}}),
            r#"{"user_id":10001,"file":"/data/x.bin","name":"x.bin"}"#,
            Category::File,
            true,
            Some("user_id"),
            Some("user_id"),
            false,
        ),
        (
            "napcat.get_group_file_url",
            "Get a group file download URL.",
            json!({"group_id": {"type": "number"}, "file_id": {"type": "string"}}),
            r#"{"group_id":123,"file_id":"abc"}"#,
            Category::Query,
            false,
            Some("group_id"),
            None,
            false,
        ),
        (
            "napcat.get_group_file_system_info",
            "Get group file system info.",
            json!({"group_id": {"type": "number"}}),
            r#"{"group_id":123}"#,
            Category::Query,
            false,
            Some("group_id"),
            None,
            false,
        ),
        (
            "napcat.delete_group_file",
            "Delete a group file.",
            json!({"group_id": {"type": "number"}, "file_id": {"type": "string"}}),
            r#"{"group_id":123,"file_id":"abc"}"#,
            Category::File,
            false,
            Some("group_id"),
            None,
            true,
        ),
    ] {
        list.push(ActionSpec {
            action,
            category,
            executor: napcat_executor(action),
            reach: if category.is_outbound() {
                Reach::ExternalWrite
            } else {
                Reach::ExternalRead
            },
            summary,
            params,
            returns: "OneBot response.",
            requires_owner_intent,
            scope_field,
            target_field,
            destructive,
            examples: vec![example],
        });
    }
}

fn specs_napcat_profile(list: &mut Vec<ActionSpec>) {
    // ---- napcat: profile ----
    for (action, summary, params, example) in [
        (
            "napcat.set_qq_profile",
            "Update the account profile.",
            json!({"nickname": {"type": "string"}}),
            r#"{"nickname":"new"}"#,
        ),
        (
            "napcat.set_online_status",
            "Set online status.",
            json!({"status": {"type": "number"}, "ext_status": {"type": "number"}}),
            r#"{"status":10}"#,
        ),
        (
            "napcat.set_qq_avatar",
            "Change the avatar.",
            json!({"file": {"type": "string", "description": "A VFS path, a public http(s) URL, or base64:// data."}}),
            r#"{"file":"/data/a.png"}"#,
        ),
    ] {
        list.push(ActionSpec {
            action,
            category: Category::Profile,
            executor: napcat_executor(action),
            reach: Reach::ExternalWrite,
            summary,
            params,
            returns: "OneBot response.",
            requires_owner_intent: true,
            scope_field: None,
            target_field: None,
            destructive: false,
            examples: vec![example],
        });
    }
}

fn specs_agent(list: &mut Vec<ActionSpec>) {
    // ---- agent ----
    for (action, summary) in [
        (
            "agent.status",
            "Hold state and its reason, recent security events, model, scopes and VFS usage.",
        ),
        (
            "agent.resume",
            "Re-check your current context and lift the hold if it is clean. If it refuses, \
             quarantine the offending excerpt (or clear the context) and call it again.",
        ),
        (
            "agent.quarantine",
            "Copy a suspicious excerpt (`text`, verbatim) into /quarantine/ and replace it in \
             your context with a placeholder.",
        ),
        (
            "agent.compact",
            "Run compaction now: summarise older context into a new segment. There is one \
             transcript for every chat, so it takes no parameters.",
        ),
        (
            "agent.clear_context",
            "Discard the in-memory context and start a new segment.",
        ),
    ] {
        list.push(ActionSpec {
            action,
            category: Category::Agent,
            executor: Executor::Builtin(Builtin::AgentState),
            reach: Reach::Internal,
            summary,
            params: match action {
                "agent.quarantine" => json!({
                    "text": {"type": "string"},
                    "reason": {"type": "string"}
                }),
                _ => json!({}),
            },
            returns: "JSON object.",
            requires_owner_intent: false,
            scope_field: None,
            target_field: None,
            destructive: false,
            examples: vec![],
        });
    }
}

/// `native.media.image.*`：本地工具 → 媒体 → 图片。
fn specs_local_media_image(list: &mut Vec<ActionSpec>) {
    for (action, summary, params, example) in [
        (
            "native.media.image.info",
            "Inspect an image in the VFS (dimensions, format, bytes).",
            json!({"path": {"type": "string"}}),
            r#"{"path":"/tmp/a.png"}"#,
        ),
        (
            "native.media.image.transform",
            "Crop, rotate by any angle, and/or resize an image in one pass.",
            json!({
                "path": {"type": "string"},
                "out": {"type": "string"},
                "crop": {"type": "object", "properties": {
                    "x": {"type": "number"}, "y": {"type": "number"},
                    "width": {"type": "number"}, "height": {"type": "number"}
                }},
                "rotate": {"type": "number"},
                "width": {"type": "number"},
                "height": {"type": "number"},
                "max_width": {"type": "number"},
                "max_height": {"type": "number"},
                "quality": {"type": "number"}
            }),
            r#"{"path":"/tmp/a.jpg","out":"/tmp/a.png","crop":{"x":0,"y":0,"width":640,"height":640},"rotate":15,"max_width":800,"max_height":800}"#,
        ),
        (
            "native.media.image.convert",
            "Re-encode as PNG, JPEG or WebP based on the output extension; quality applies to JPEG.",
            json!({"path": {"type": "string"}, "out": {"type": "string"}, "quality": {"type": "number"}}),
            r#"{"path":"/tmp/a.png","out":"/tmp/a.jpg","quality":80}"#,
        ),
        (
            "native.media.image.text",
            "Draw one line of text on an image at any position with font, size, color and opacity. Without font, an installed font that can draw the whole text is picked; a font that lacks some of the characters is an error naming them.",
            json!({
                "path": {"type": "string"},
                "out": {"type": "string"},
                "text": {"type": "string"},
                "font": {"type": "string"},
                "x": {"type": "number"},
                "y": {"type": "number"},
                "size": {"type": "number"},
                "color": {"type": "string"},
                "opacity": {"type": "number"}
            }),
            r##"{"path":"/tmp/a.jpg","out":"/tmp/a-wm.jpg","text":"hello","font":"DejaVu Sans","x":24,"y":24,"size":48,"color":"#ffffff","opacity":0.8}"##,
        ),
        (
            "native.media.image.fonts",
            "List installed font families (paths included when available).",
            json!({"query": {"type": "string"}, "limit": {"type": "number"}}),
            r#"{"query":"sans","limit":20}"#,
        ),
    ] {
        list.push(ActionSpec {
            action,
            category: Category::Media,
            executor: Executor::Builtin(Builtin::Image),
            reach: Reach::Internal,
            summary,
            params,
            returns: "JSON with the source/output path and image metadata.",
            requires_owner_intent: false,
            scope_field: None,
            target_field: None,
            destructive: false,
            examples: vec![example],
        });
    }
}

fn specs_local_net(list: &mut Vec<ActionSpec>) {
    // ---- native.net ----
    // 类别是 `Media`：它和图片工具一样只在 VFS 里产生文件，不是会影响 QQ 的 `File`
    // （`File` 属于对外动作，会进门禁与发送范围检查）。
    list.push(ActionSpec {
        action: "native.net.download",
        category: Category::Media,
        executor: Executor::Builtin(Builtin::Download),
        reach: Reach::ExternalRead,
        summary: "Download an http(s) URL into the VFS. Public hosts only: private and loopback \
                  addresses are refused, redirects are re-checked, and the size is capped. \
                  Small UTF-8 text is stored as a text file, everything else as binary. It does \
                  not send anything; use a napcat.* send for that.",
        params: json!({
            "url": {"type": "string"},
            "path": {"type": "string", "description": "Absolute VFS path to write."},
            "max_bytes": {"type": "number", "description": "Optional lower size limit."}
        }),
        returns: "JSON with path, bytes, mime, kind and hash.",
        requires_owner_intent: false,
        scope_field: None,
        target_field: None,
        destructive: false,
        examples: vec![r#"{"url":"https://example.com/a.png","path":"/tmp/a.png"}"#],
    });
}

fn specs_api(list: &mut Vec<ActionSpec>) {
    // ---- api ----
    list.push(ActionSpec {
        action: "api.list",
        category: Category::Meta,
        executor: Executor::Builtin(Builtin::Meta),
        reach: Reach::Internal,
        summary: "List registered actions, optionally filtered and paginated.",
        params: json!({
            "namespace": {"type": "string"},
            "category": {"type": "string"},
            "query": {"type": "string"},
            "offset": {"type": "number"},
            "limit": {"type": "number"}
        }),
        returns: "{total, offset, items, next_offset, adapters}.",
        requires_owner_intent: false,
        scope_field: None,
        target_field: None,
        destructive: false,
        examples: vec![r#"{"namespace":"napcat","category":"admin"}"#],
    });
    list.push(ActionSpec {
        action: "api.help",
        category: Category::Meta,
        executor: Executor::Builtin(Builtin::Meta),
        reach: Reach::Internal,
        summary: "Show one action's schema, returns, gate attributes and examples.",
        params: json!({"action": {"type": "string"}}),
        returns: "JSON object.",
        requires_owner_intent: false,
        scope_field: None,
        target_field: None,
        destructive: false,
        examples: vec![r#"{"action":"napcat.set_group_ban"}"#],
    });
}

/// 把 QQ 号参数解析成整数：兼容数字与数字字符串。
pub(crate) fn qq_number(value: &serde_json::Value) -> Option<u64> {
    match value {
        serde_json::Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().and_then(|value| u64::try_from(value).ok())),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// 从 action 参数推导目标会话（发送范围、owner intent 与跨群规则用）。
///
/// 返回 `None` 表示没有目标或目标有歧义；有作用域字段的动作此时会被拒绝。
pub(crate) fn chat_of(
    spec: &ActionSpec,
    params: &serde_json::Value,
) -> Option<crate::chat::ChatId> {
    use crate::chat::ChatId;
    // 读取一个 id 字段；0 不是合法的群号或 QQ 号。
    let id = |field: &str| params.get(field).and_then(qq_number).filter(|id| *id != 0);
    match spec.action {
        // NapCat `SendMsg` 的 `createContext`：私聊模式下 user_id 查不到且带了
        // group_id 时会改发到群里；不指定 message_type 时 group_id 优先。
        // 这里只认“恰好一个目标字段”的写法，NapCat 的选择与本函数不可能不一致。
        "napcat.send_msg" => {
            let message_type = params
                .get("message_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            match (message_type, id("group_id"), id("user_id")) {
                ("group" | "", Some(group), None) => Some(ChatId::qq_group(group)),
                ("private" | "", None, Some(user)) => Some(ChatId::qq_private(user)),
                _ => None,
            }
        }
        // 带 group_id 的戳一戳发生在群里，作用于那个群。
        "napcat.send_poke" => id("group_id")
            .map(ChatId::qq_group)
            .or_else(|| id("user_id").map(ChatId::qq_private)),
        _ => match spec.scope_field {
            Some("group_id") => id("group_id").map(ChatId::qq_group),
            Some("user_id") => id("user_id").map(ChatId::qq_private),
            _ => None,
        },
    }
}

/// 该 action 是否携带 `message`（真正把内容发进 chat 的发送）。
///
/// 只有这类发送成功后才写一条 `self` 消息进归档；戳一戳、召回、表情回应不是消息。
pub(crate) fn carries_message(spec: &ActionSpec) -> bool {
    spec.params.get("message").is_some()
}

/// 发布动作里写给人看的正文字段：消息是 `message`，群公告是 `content`。
///
/// 发送前的内部标签剥离与 BeforeSend `rewrite` 只改这个字段；上传文件没有正文。
pub(crate) fn published_text_field(spec: &ActionSpec) -> Option<&'static str> {
    if carries_message(spec) {
        return Some("message");
    }
    match spec.action {
        "napcat.send_group_notice" => Some("content"),
        _ => None,
    }
}

/// 发布动作的统一视图：形如 `{"message": ...}`，供 `[gate]` 的发送规则与发送记录使用。
///
/// 发送规则（重复、群发、搬运、媒体来源、@全体、每 chat 上限）原本只认消息的
/// `message` 字段；群公告与上传文件同样把内容公开到 chat，这里把它们投影成
/// 同一形状——公告正文是一段文本，上传的文件是一个 `file` 段——规则因此不必
/// 为每种动作各写一份。不公开内容的动作（戳一戳、召回、群管理……）返回 `None`。
pub(crate) fn published_view<'a>(
    spec: &ActionSpec,
    params: &'a serde_json::Value,
) -> Option<std::borrow::Cow<'a, serde_json::Value>> {
    use std::borrow::Cow;
    // 字段缺失时投影成 null：规则看到的是“空内容”，与原始请求一致。
    let field = |name: &str| params.get(name).cloned().unwrap_or_default();
    if carries_message(spec) {
        return Some(Cow::Borrowed(params));
    }
    match spec.action {
        "napcat.send_group_notice" => Some(Cow::Owned(json!({"message": field("content")}))),
        "napcat.upload_group_file" | "napcat.upload_private_file" => Some(Cow::Owned(json!({
            "message": [{"type": "file", "data": {"file": field("file"), "name": field("name")}}]
        }))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_agree_with_the_old_prefix_rules() {
        for spec in specs() {
            let name = spec.action;
            let (namespace, rest) = name.split_once('.').unwrap();
            let expected_executor = match namespace {
                "napcat" => Executor::Channel {
                    channel: "napcat",
                    wire: rest,
                },
                "agent" => Executor::Builtin(Builtin::AgentState),
                "native" => match rest.split_once('.').map(|(segment, _)| segment) {
                    Some("media") => Executor::Builtin(Builtin::Image),
                    Some("net") => Executor::Builtin(Builtin::Download),
                    _ => panic!("no local dispatch for {name}"),
                },
                "api" => Executor::Builtin(Builtin::Meta),
                _ => panic!("no dispatch for {name}"),
            };
            assert_eq!(spec.executor, expected_executor, "{name}");
            let expected_reach = match expected_executor {
                Executor::Adapter { .. } => {
                    unreachable!("the built-in table contains only built-ins and channels")
                }
                Executor::Channel { .. } if spec.category.is_outbound() => Reach::ExternalWrite,
                Executor::Channel { .. } | Executor::Builtin(Builtin::Download) => {
                    Reach::ExternalRead
                }
                Executor::Builtin(_) => Reach::Internal,
            };
            assert_eq!(spec.reach, expected_reach, "{name}");
            if matches!(spec.executor, Executor::Channel { .. }) {
                assert_eq!(
                    spec.reach == Reach::ExternalRead,
                    spec.category == Category::Query,
                    "{name}"
                );
            }
            let hold_allowed = !name.starts_with("napcat.");
            assert_eq!(
                hold_allowed,
                !matches!(spec.executor, Executor::Channel { .. }),
                "{name}"
            );
            assert_eq!(spec.hold_allowed(), hold_allowed, "{name}");

            // 文件表里有不属于 File 类别的读操作，不能只按类别挑出要比较的条目。
            if matches!(
                name,
                "napcat.upload_group_file"
                    | "napcat.upload_private_file"
                    | "napcat.get_group_file_url"
                    | "napcat.get_group_file_system_info"
                    | "napcat.delete_group_file"
            ) {
                let category = if name.starts_with("napcat.get_") {
                    Category::Query
                } else {
                    Category::File
                };
                let (scope, target) = if name.contains("private") {
                    (Some("user_id"), Some("user_id"))
                } else {
                    (Some("group_id"), None)
                };
                assert_eq!(spec.category, category, "{name}");
                assert_eq!(
                    spec.requires_owner_intent,
                    name.starts_with("napcat.upload_"),
                    "{name}"
                );
                assert_eq!(
                    spec.destructive,
                    name.ends_with("delete_group_file"),
                    "{name}"
                );
                assert_eq!(spec.scope_field, scope, "{name}");
                assert_eq!(spec.target_field, target, "{name}");
            }
        }
    }
}
