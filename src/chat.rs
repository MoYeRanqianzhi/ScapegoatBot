//! 跨渠道的会话标识。QQ 的文本、归档和比较规则仍以原有数字会话为准。

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error, ser::SerializeStruct};

const QQ_NAME: &str = "qq";

/// 渠道名：1–32 个小写 ASCII 字母、数字或下划线。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelName(Option<Arc<str>>);

impl ChannelName {
    /// 内置 QQ 渠道。`None` 表示 QQ：不需为同一个名字分配字符串，排序也先于其他渠道。
    pub const QQ: Self = Self(None);

    pub fn new(name: &str) -> Option<Self> {
        if !(1..=32).contains(&name.len())
            || !name
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_'))
        {
            return None;
        }
        Some(if name == QQ_NAME {
            Self::QQ
        } else {
            Self(Some(Arc::from(name)))
        })
    }

    pub fn as_str(&self) -> &str {
        self.0.as_deref().unwrap_or(QQ_NAME)
    }
}

/// 会话类型，群先于私聊排序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    Group,
    Private,
}

impl ChatKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Private => "private",
        }
    }
}

/// 会话标识：渠道、类型和渠道自己的 id。克隆只共享字符串，不复制内容。
#[derive(Clone, PartialEq, Eq)]
pub struct ChatId {
    channel: ChannelName,
    kind: ChatKind,
    id: Arc<str>,
}

impl ChatId {
    pub fn qq_group(id: u64) -> Self {
        Self::qq(ChatKind::Group, id)
    }

    pub fn qq_private(id: u64) -> Self {
        Self::qq(ChatKind::Private, id)
    }

    fn qq(kind: ChatKind, id: u64) -> Self {
        Self {
            channel: ChannelName::QQ,
            kind,
            id: Arc::from(id.to_string()),
        }
    }

    /// 从文本 id 构造会话。QQ 文本遵守旧解析规则（拒绝零），不同于数值构造和归档读取。
    pub fn new(channel: ChannelName, kind: ChatKind, id: &str) -> Option<Self> {
        if channel == ChannelName::QQ {
            let number: u64 = id.parse().ok()?;
            return (number != 0).then(|| Self::qq(kind, number));
        }
        if id.is_empty() || id.contains(|c: char| c.is_whitespace() || matches!(c, '/' | ':')) {
            return None;
        }
        Some(Self {
            channel,
            kind,
            id: Arc::from(id),
        })
    }

    pub fn channel(&self) -> &ChannelName {
        &self.channel
    }

    pub fn kind(&self) -> ChatKind {
        self.kind
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_group(&self) -> bool {
        self.kind == ChatKind::Group
    }

    /// QQ 专用边界取出原数值；其他渠道即便用数字作 id，也不是 QQ。
    pub fn qq_id(&self) -> Option<u64> {
        if self.channel == ChannelName::QQ {
            self.id.parse().ok()
        } else {
            None
        }
    }

    /// 解析 `group:<n>` / `private:<n>`，或带 `<channel>/` 的形式。调用边界另判渠道是否可用。
    pub fn parse(raw: &str) -> Option<Self> {
        let (channel, rest) = match raw.split_once('/') {
            Some((channel, rest)) => (ChannelName::new(channel)?, rest),
            None => (ChannelName::QQ, raw),
        };
        let (kind, id) = rest.split_once(':')?;
        let kind = match kind {
            "group" => ChatKind::Group,
            "private" => ChatKind::Private,
            _ => return None,
        };
        Self::new(channel, kind, id)
    }
}

impl fmt::Display for ChatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.channel != ChannelName::QQ {
            write!(f, "{}/", self.channel.as_str())?;
        }
        write!(f, "{}:{}", self.kind.as_str(), self.id)
    }
}

impl fmt::Debug for ChatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // QQ 的结构化日志原来使用枚举的 Debug 形式，而不是 Display。
        if let Some(id) = self.qq_id() {
            let variant = if self.is_group() { "Group" } else { "Private" };
            f.debug_tuple(variant).field(&id).finish()
        } else {
            fmt::Display::fmt(self, f)
        }
    }
}

impl Ord for ChatId {
    fn cmp(&self, other: &Self) -> Ordering {
        self.channel
            .cmp(&other.channel)
            .then_with(|| self.kind.cmp(&other.kind))
            .then_with(|| {
                // 规范十进制先比长度再比字典序即为数值顺序，无须每次重解析。
                if self.channel == ChannelName::QQ {
                    self.id
                        .len()
                        .cmp(&other.id.len())
                        .then_with(|| self.id.cmp(&other.id))
                } else {
                    self.id.cmp(&other.id)
                }
            })
    }
}

impl PartialOrd for ChatId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for ChatId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        if let Some(id) = self.qq_id() {
            // 保留原 QQ 枚举送进 Hasher 的判别值和值类型，而非新结构的字符串字节。
            let tag: isize = if self.is_group() { 0 } else { 1 };
            tag.hash(state);
            id.hash(state);
        } else {
            self.channel.hash(state);
            self.kind.hash(state);
            self.id.hash(state);
        }
    }
}

impl Serialize for ChatId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 不改旧 QQ 负载的键、顺序和数字类型，包括曾写入归档的零值。
        if let Some(id) = self.qq_id() {
            let mut value = serializer.serialize_struct("ChatId", 2)?;
            value.serialize_field("kind", &self.kind)?;
            value.serialize_field("id", &id)?;
            value.end()
        } else {
            let mut value = serializer.serialize_struct("ChatId", 3)?;
            value.serialize_field("channel", self.channel.as_str())?;
            value.serialize_field("kind", &self.kind)?;
            value.serialize_field("id", self.id())?;
            value.end()
        }
    }
}

impl<'de> Deserialize<'de> for ChatId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum WireId {
            Number(u64),
            Text(String),
        }

        #[derive(Deserialize)]
        struct WireChat<'a> {
            #[serde(borrow, default = "legacy_channel")]
            channel: Cow<'a, str>,
            kind: ChatKind,
            id: WireId,
        }

        fn legacy_channel() -> Cow<'static, str> {
            Cow::Borrowed(QQ_NAME)
        }

        let WireChat { channel, kind, id } = WireChat::deserialize(deserializer)?;
        let channel =
            ChannelName::new(&channel).ok_or_else(|| D::Error::custom("invalid channel name"))?;
        if channel == ChannelName::QQ {
            let number = match id {
                WireId::Number(number) => number,
                WireId::Text(text) => text
                    .parse()
                    .map_err(|_| D::Error::custom("invalid QQ chat id"))?,
            };
            // 旧归档不经过文本解析。这里与数值构造一样，保留整个 u64 范围。
            return Ok(Self::qq(kind, number));
        }
        match id {
            WireId::Text(text) => {
                Self::new(channel, kind, &text).ok_or_else(|| D::Error::custom("invalid chat id"))
            }
            WireId::Number(_) => Err(D::Error::custom("non-QQ chat id must be a string")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashSet};

    #[test]
    fn channel_names_check_spelling_and_length() {
        assert_eq!(ChannelName::new("qq"), Some(ChannelName::QQ));
        assert!(ChannelName::new("x_2").is_some());
        assert!(ChannelName::new(&"a".repeat(32)).is_some());
        assert!(ChannelName::new(&"a".repeat(33)).is_none());
        for raw in ["", "QQ", "x-2", "x/2", "x:2", " x", "群"] {
            assert!(ChannelName::new(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn other_channels_roundtrip_as_text_and_json() {
        for (text, kind, id, json) in [
            (
                "x/group:abc",
                ChatKind::Group,
                "abc",
                r#"{"channel":"x","kind":"group","id":"abc"}"#,
            ),
            (
                "x/private:001",
                ChatKind::Private,
                "001",
                r#"{"channel":"x","kind":"private","id":"001"}"#,
            ),
        ] {
            let chat = ChatId::parse(text).unwrap();
            assert_eq!(chat.channel().as_str(), "x");
            assert_eq!(chat.kind(), kind);
            assert_eq!(chat.id(), id);
            assert_eq!(chat.qq_id(), None);
            assert_eq!(chat.to_string(), text);
            assert_eq!(serde_json::to_string(&chat).unwrap(), json);
            assert_eq!(serde_json::from_str::<ChatId>(json).unwrap(), chat);
        }
    }

    #[test]
    fn text_constructors_reject_invalid_ids() {
        let channel = ChannelName::new("x").unwrap();
        for id in ["", "a b", "a\tb", "a\u{3000}b", "a/b", "a:b"] {
            assert!(
                ChatId::new(channel.clone(), ChatKind::Group, id).is_none(),
                "{id:?}"
            );
            assert!(ChatId::parse(&format!("x/group:{id}")).is_none(), "{id:?}");
        }
        for id in [
            "",
            "0",
            "00",
            "+0",
            "-1",
            "18446744073709551616",
            " 1",
            "abc",
        ] {
            assert!(
                ChatId::new(ChannelName::QQ, ChatKind::Private, id).is_none(),
                "{id:?}"
            );
        }
        for id in ["+1", "01"] {
            assert_eq!(
                ChatId::new(ChannelName::QQ, ChatKind::Group, id),
                Some(ChatId::qq_group(1))
            );
        }
        assert_eq!(ChatId::parse("qq/group:+1"), Some(ChatId::qq_group(1)));
    }

    #[test]
    fn qq_json_accepts_decimal_strings_including_zero() {
        for (json, chat, id) in [
            (r#"{"kind":"group","id":"0"}"#, ChatId::qq_group(0), 0),
            (
                r#"{"channel":"qq","kind":"private","id":"0"}"#,
                ChatId::qq_private(0),
                0,
            ),
            (r#"{"kind":"private","id":"007"}"#, ChatId::qq_private(7), 7),
            (
                r#"{"kind":"group","id":18446744073709551615}"#,
                ChatId::qq_group(u64::MAX),
                u64::MAX,
            ),
        ] {
            let read = serde_json::from_str::<ChatId>(json).unwrap();
            assert_eq!(read.qq_id(), Some(id));
            assert_eq!(read, chat);
        }
    }

    #[test]
    fn invalid_chat_json_is_rejected() {
        for json in [
            r#"{"kind":"unknown","id":42}"#,
            r#"{"channel":"X","kind":"group","id":"abc"}"#,
            r#"{"channel":null,"kind":"group","id":42}"#,
            r#"{"channel":"x","kind":"group","id":42}"#,
            r#"{"channel":"x","kind":"group","id":"a/b"}"#,
            r#"{"kind":"group","id":""}"#,
            r#"{"kind":"private","id":-1}"#,
            r#"{"kind":"private","id":1.5}"#,
            r#"{"kind":"private","id":"18446744073709551616"}"#,
        ] {
            assert!(serde_json::from_str::<ChatId>(json).is_err(), "{json}");
        }
    }

    #[test]
    fn order_and_hash_distinguish_channels_and_canonicalize_qq() {
        let positions = [
            "x/group:9",
            "a/private:1",
            "x/private:1",
            "group:10",
            "private:7",
            "x/group:10",
            "group:9",
            "group:09",
        ];
        let chats = positions.map(|raw| ChatId::parse(raw).unwrap());
        let ordered = BTreeSet::from(chats.clone());
        let hashed = HashSet::from(chats);
        assert_eq!(hashed.len(), ordered.len());
        assert!(ordered.iter().all(|chat| hashed.contains(chat)));
        assert_eq!(
            ordered.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "group:9",
                "group:10",
                "private:7",
                "a/private:1",
                "x/group:10",
                "x/group:9",
                "x/private:1"
            ]
        );
    }
}
