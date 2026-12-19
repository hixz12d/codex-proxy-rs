//! 逻辑会话账号绑定与线程传输隔离键的单向派生

use std::time::Duration;

use gateway_core::operation::{ProtocolPayload, RawJsonPayload};
use gateway_core::policy::ClientApiKeyId;
use gateway_core::provider_ports::{ProviderSessionAffinityKey, ProviderSessionAlias};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::request_identity::{account_session_with_headers, follows_session_with_headers};
use crate::transport::protocol::responses::CodexResponsesRequest;
use crate::transport::request::{derive_conversation_anchor, message_text_parts};

// 绑定失败会阻止发送，预算容纳短暂调度抖动；可丢失的策略排除记录保持独立预算
pub(crate) const SESSION_AFFINITY_TIMEOUT: Duration = Duration::from_millis(500);

const PREFERENCE_HEADERS: [&str; 2] = ["x-session-id", "x-conversation-id"];
const CLIENT_CACHE_PREFERENCE: &str = "client-cache-preference";
const CONTENT_PREFERENCE: &str = "content-preference";
const AFFINITY_KEY_HASH_LENGTH: usize = 12;

/// 一次请求派生出的账号亲和键及其结构化日志上下文
pub(crate) struct CodexSessionAffinity {
    key: ProviderSessionAffinityKey,
    turn_alias: Option<(ProviderSessionAffinityKey, ProviderSessionAlias)>,
    key_hash: String,
    anchor_source: &'static str,
    session_id: Option<String>,
    follow_only: bool,
    carries_history: bool,
    portable_history_tail: Option<String>,
}

impl CodexSessionAffinity {
    pub(crate) fn from_turn_alias(
        turn: ProviderSessionAffinityKey,
        alias: ProviderSessionAlias,
    ) -> Self {
        // 旧轮次可能登记在线程绑定下，统一还原为会话身份并保留原记录用于续期
        let root = alias.root_session_key.as_ref();
        let key = root.unwrap_or(&alias.session_key).clone();
        Self {
            key_hash: short_key_hash(&key),
            key,
            anchor_source: "turn-session",
            session_id: None,
            follow_only: root.is_some() || alias.follow_only,
            carries_history: false,
            portable_history_tail: None,
            turn_alias: Some((turn, alias)),
        }
    }

    pub(crate) fn turn_alias(&self) -> Option<&ProviderSessionAffinityKey> {
        self.turn_alias.as_ref().map(|(key, _)| key)
    }

    pub(crate) fn alias_record(&self) -> ProviderSessionAlias {
        // 当前请求可加严跟随约束，续期仍保留轮次最初登记的身份，不能改写关联
        self.turn_alias
            .as_ref()
            .map(|(_, alias)| alias.clone())
            .unwrap_or_else(|| ProviderSessionAlias {
                session_key: self.key.clone(),
                follow_only: self.follow_only,
                root_session_key: None,
            })
    }

    pub(crate) const fn follow_only(&self) -> bool {
        self.follow_only
    }

    pub(crate) fn with_follow_only(mut self, follow_only: bool) -> Self {
        self.follow_only |= follow_only;
        self
    }

    /// 请求历史里带有主账号生成的不透明内容；strict 下只有这类请求不能落到会话主账号以外的账号
    pub(crate) const fn carries_history(&self) -> bool {
        self.carries_history
    }

    /// 历史里最后一段主账号加密内容的指纹；历史含压缩项或服务端条目引用时为 None，
    /// 这类内容剥离后会丢失记忆，不能靠剥离换号
    pub(crate) fn portable_history_tail(&self) -> Option<&str> {
        self.portable_history_tail.as_deref()
    }

    #[must_use]
    pub(crate) const fn key(&self) -> &ProviderSessionAffinityKey {
        &self.key
    }

    #[must_use]
    pub(crate) fn key_hash(&self) -> &str {
        &self.key_hash
    }

    /// 返回可持久化的客户端作用域不透明会话关联值
    #[must_use]
    pub(crate) fn persistence_hash(&self) -> &str {
        self.key.expose_to_store()
    }

    #[must_use]
    pub(crate) const fn anchor_source(&self) -> &'static str {
        self.anchor_source
    }

    #[must_use]
    pub(crate) fn is_cache_preference(&self) -> bool {
        PREFERENCE_HEADERS.contains(&self.anchor_source)
            || matches!(
                self.anchor_source,
                CLIENT_CACHE_PREFERENCE | CONTENT_PREFERENCE
            )
    }

    #[must_use]
    pub(crate) fn anchor(&self) -> &str {
        if self.is_cache_preference() {
            return self.key_hash();
        }
        self.session_id.as_deref().unwrap_or_default()
    }

    #[must_use]
    pub(crate) fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    #[must_use]
    pub(crate) const fn session_id_present(&self) -> bool {
        self.session_id.is_some()
    }

    #[must_use]
    pub(crate) fn into_key(self) -> ProviderSessionAffinityKey {
        self.key
    }
}

pub(crate) fn derive_codex_session_affinity(
    request: &CodexResponsesRequest,
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    root_session_affinity(
        request.client_account_session_id.as_deref(),
        client_api_key_id,
    )
    .map(|affinity| {
        let mut affinity = affinity.with_follow_only(request.client_account_follow_only);
        affinity.carries_history = carries_conversation_history(request.body());
        affinity.portable_history_tail = affinity
            .carries_history
            .then(|| portable_history_tail(request.body()))
            .flatten();
        affinity
    })
}

pub(crate) fn root_session_affinity(
    session_id: Option<&str>,
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let session_id = non_empty(session_id)?;
    session_affinity(
        "root-session",
        session_id,
        Some(session_id),
        client_api_key_id,
    )
}

fn encrypted_content(value: &Value) -> Option<&str> {
    value
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|content| !content.is_empty())
}

fn content_fingerprint(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"codex-bound-history-v1\0");
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

/// 条目自身及其消息片段里的全部加密内容，按出现顺序
fn item_encrypted_contents(item: &Value) -> impl Iterator<Item = &str> {
    encrypted_content(item).into_iter().chain(
        item.get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(encrypted_content),
    )
}

fn portable_history_tail(body: &Map<String, Value>) -> Option<String> {
    let items = body.get("input")?.as_array()?;
    if items.iter().any(|item| {
        matches!(
            item.get("type").and_then(Value::as_str),
            Some("compaction" | "compaction_summary" | "item_reference")
        )
    }) {
        return None;
    }
    items
        .iter()
        .flat_map(item_encrypted_contents)
        .last()
        .map(content_fingerprint)
}

/// 删除迁移分界点（含）之前旧账号生成的加密内容：加密推理条目整条删除，
/// 消息里的加密片段单独删除，分界内条目的上游 id 一并去掉；明文消息和工具调用保留。
/// 找不到分界点（如之后已在新账号压缩）时不改动，返回删除的加密内容数
pub(crate) fn strip_bound_history_through(body: &mut Map<String, Value>, through: &str) -> usize {
    let Some(Value::Array(items)) = body.get_mut("input") else {
        return 0;
    };
    let Some(boundary) = items.iter().rposition(|item| {
        item_encrypted_contents(item).any(|content| content_fingerprint(content) == through)
    }) else {
        return 0;
    };
    let mut stripped = 0;
    let mut kept = Vec::with_capacity(items.len());
    for (index, mut item) in std::mem::take(items).into_iter().enumerate() {
        if index > boundary {
            kept.push(item);
            continue;
        }
        if encrypted_content(&item).is_some() {
            stripped += 1;
            continue;
        }
        if let Some(object) = item.as_object_mut() {
            object.remove("id");
            if let Some(Value::Array(parts)) = object.get_mut("content") {
                let before = parts.len();
                parts.retain(|part| encrypted_content(part).is_none());
                if parts.len() != before {
                    stripped += before - parts.len();
                    if parts.is_empty() {
                        continue;
                    }
                }
            }
        }
        kept.push(item);
    }
    *items = kept;
    stripped
}

/// 已剥离迁移会话的分界点存放键：按会话和迁入账号区分，旧账号换回时不会读到其他账号的分界点
pub(crate) fn bound_history_marker_key(
    session: &ProviderSessionAffinityKey,
    account_id: &str,
) -> Option<ProviderSessionAffinityKey> {
    opaque_affinity_key(
        "bound-history-marker",
        &format!("{}\0{account_id}", session.expose_to_store()),
    )
}

/// 分界点指纹本身就是小写十六进制，可直接存成别名目标键
pub(crate) fn bound_history_marker_alias(tail: &str) -> Option<ProviderSessionAlias> {
    Some(ProviderSessionAlias {
        session_key: ProviderSessionAffinityKey::try_new(tail).ok()?,
        root_session_key: None,
        follow_only: false,
    })
}

/// turn-state 签发账号的存放键：只存令牌哈希，不落令牌原文
pub(crate) fn turn_state_owner_key(turn_state: &str) -> Option<ProviderSessionAffinityKey> {
    opaque_affinity_key("turn-state-owner", turn_state)
}

/// 签发账号以哈希形式作为别名目标，满足亲和键字符约束且只用于相等比较
pub(crate) fn turn_state_owner_alias(account_id: &str) -> Option<ProviderSessionAlias> {
    Some(ProviderSessionAlias {
        session_key: opaque_affinity_key("turn-state-account", account_id)?,
        root_session_key: None,
        follow_only: false,
    })
}

/// 只有上游账号生成的不透明内容会把历史绑在主账号上：加密推理、压缩项、服务端条目引用，
/// 以及消息里的加密片段。助手文本、工具调用及其结果换号重放不会关联账号，
/// Chat Completions 等转换来的历史只有这类明文条目，不算
fn carries_conversation_history(body: &Map<String, Value>) -> bool {
    let has_encrypted = |value: &Value| {
        value
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|content| !content.is_empty())
    };
    body.get("input")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| match item.get("type").and_then(Value::as_str) {
                    Some("compaction" | "compaction_summary" | "item_reference") => true,
                    _ => {
                        has_encrypted(item)
                            || item
                                .get("content")
                                .and_then(Value::as_array)
                                .is_some_and(|parts| parts.iter().any(has_encrypted))
                    }
                })
        })
}

/// Messages 的会话只参与账号绑定，不解释为 OpenAI 轮次或原生续接身份
pub(crate) fn derive_messages_session_affinity(
    payload: &ProtocolPayload,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    if payload.protocol() != gateway_protocol::anthropic::ANTHROPIC_PROTOCOL {
        return None;
    }
    let passthrough = crate::transport::request::decode_passthrough_headers(payload.context());
    let header = headers
        .iter()
        .find(|header| {
            header
                .name()
                .eq_ignore_ascii_case("x-claude-code-session-id")
        })
        .map(|header| std::str::from_utf8(header.value()).ok())
        .unwrap_or_else(|| {
            passthrough
                .get("x-claude-code-session-id")
                .and_then(|value| value.to_str().ok())
        });
    let session = gateway_protocol::anthropic::claude_session_id(payload.body(), header)?;
    session_affinity(
        "claude-session",
        &session,
        Some(&session),
        client_api_key_id,
    )
}

/// Chat 在协议转换前选号，只读取入站会话头和选号提示
pub(crate) fn derive_chat_session_affinity(
    context: &Map<String, Value>,
    client_key: &ClientApiKeyId,
    allow_preference: bool,
) -> Option<CodexSessionAffinity> {
    let session = session_affinity_with_headers(&Map::new(), context, &[], client_key);
    if session.is_some() || !allow_preference {
        return session;
    }
    let headers = crate::transport::request::decode_passthrough_headers(context);
    derive_header_preference(&headers, client_key)
}

/// 按头名隔离选号提示，避免相同的值与其他来源或原生 Codex 会话共用绑定
fn derive_header_preference(
    headers: &reqwest::header::HeaderMap,
    client_key: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    PREFERENCE_HEADERS.into_iter().find_map(|name| {
        let id = headers
            .get_all(name)
            .iter()
            .find_map(|value| non_empty(value.to_str().ok()))?;
        session_affinity(name, id, None, client_key)
    })
}

/// 选号提示不参与原生会话、轮次关联或传输身份的派生
pub(crate) fn derive_cache_preference(
    request: &CodexResponsesRequest,
    client_key: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    if request.client_account_follow_only || request.previous_response_id().is_some() {
        return None;
    }
    if let Some(preference) = derive_header_preference(&request.passthrough_headers, client_key) {
        return Some(preference);
    }
    if request.explicit_prompt_cache_key
        && let Some(key) = non_empty(request.prompt_cache_key())
    {
        return session_affinity(CLIENT_CACHE_PREFERENCE, key, None, client_key);
    }
    let mut hash = Sha256::new();
    hash_text_field(&mut hash, std::iter::once(request.model()));
    hash_text_field(&mut hash, std::iter::once(request.instructions()));
    let mut items = request.input().iter().peekable();
    while let Some(item) =
        items.next_if(|item| matches!(item["role"].as_str(), Some("system" | "developer")))
    {
        hash_text_field(&mut hash, message_text_parts(item));
    }
    let first_user = items.next().filter(|item| item["role"] == "user")?;
    if !hash_text_field(&mut hash, message_text_parts(first_user)) {
        return None;
    }
    session_affinity(
        CONTENT_PREFERENCE,
        &hex::encode(hash.finalize()),
        None,
        client_key,
    )
}

/// 长度前缀区分消息边界；同一消息的文本块按顺序流式计算，避免复制长提示词。
fn hash_text_field<'a>(hash: &mut Sha256, parts: impl Iterator<Item = &'a str> + Clone) -> bool {
    if !parts.clone().any(|part| !part.trim().is_empty()) {
        return false;
    }
    let length: usize = parts.clone().map(str::len).sum();
    hash.update((length as u64).to_be_bytes());
    for part in parts {
        hash.update(part.as_bytes());
    }
    true
}

/// 原生 JSON 端点与 Responses 共用绑定命名空间，Search id 是逻辑会话身份
pub(crate) fn derive_codex_endpoint_session_affinity(
    payload: &RawJsonPayload,
    client_api_key_id: &ClientApiKeyId,
    body_session_field: &str,
) -> Option<CodexSessionAffinity> {
    derive_endpoint_affinity_with_headers(payload, client_api_key_id, body_session_field, &[])
}

pub(crate) fn derive_endpoint_affinity_with_headers(
    payload: &RawJsonPayload,
    client_api_key_id: &ClientApiKeyId,
    body_session_field: &str,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
) -> Option<CodexSessionAffinity> {
    let mut body = serde_json::from_slice::<Map<String, Value>>(payload.body()).unwrap_or_default();
    if let Some(session) = body.get(body_session_field).cloned() {
        body.entry("session_id").or_insert(session);
    }
    session_affinity_with_headers(&body, payload.context(), headers, client_api_key_id)
}

pub(crate) fn derive_live_session_affinity(
    request: &gateway_core::operation::ProviderHttpRequest,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let mut effective = headers.to_vec();
    effective.extend(
        request
            .headers()
            .iter()
            .filter(|h| {
                !headers
                    .iter()
                    .any(|override_header| override_header.name().eq_ignore_ascii_case(h.name()))
            })
            .map(|h| {
                gateway_core::engine::middleware::MiddlewareHeader::new(h.name(), h.value().clone())
            }),
    );
    // x-session-id 是实时通话身份，不代表根对话；只消费官方发送的 session-id
    session_affinity_with_headers(&Map::new(), &Map::new(), &effective, client_api_key_id)
}

pub(crate) fn session_affinity_with_headers(
    body: &Map<String, Value>,
    context: &Map<String, Value>,
    headers: &[gateway_core::engine::middleware::MiddlewareHeader],
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let session = account_session_with_headers(body, context, headers)?;
    root_session_affinity(Some(&session), client_api_key_id).map(|affinity| {
        affinity.with_follow_only(follows_session_with_headers(body, context, headers))
    })
}

/// HTTP 降级等传输状态仍按线程隔离，不能跟随整个对话的账号绑定扩大范围
pub(crate) fn derive_codex_transport_key(
    request: &CodexResponsesRequest,
    client_api_key_id: &ClientApiKeyId,
) -> Option<ProviderSessionAffinityKey> {
    let (source, anchor) = non_empty(request.client_thread_id.as_deref())
        .map(|thread| ("thread-transport", thread.to_owned()))
        .or_else(|| derive_conversation_anchor(request))?;
    session_affinity(source, &anchor, None, client_api_key_id).map(CodexSessionAffinity::into_key)
}

fn session_affinity(
    anchor_source: &'static str,
    anchor: &str,
    session_id: Option<&str>,
    client_api_key_id: &ClientApiKeyId,
) -> Option<CodexSessionAffinity> {
    let session_key = opaque_affinity_key(anchor_source, anchor)?;
    let key = opaque_affinity_key(
        "client-session",
        &format!(
            "{}\0{}",
            client_api_key_id.as_str(),
            session_key.expose_to_store()
        ),
    )?;
    let key_hash = short_key_hash(&key);
    Some(CodexSessionAffinity {
        key,
        turn_alias: None,
        key_hash,
        anchor_source,
        session_id: session_id.map(str::to_owned),
        follow_only: false,
        carries_history: false,
        portable_history_tail: None,
    })
}

fn short_key_hash(key: &ProviderSessionAffinityKey) -> String {
    // 亲和键本身已经是 SHA-256；日志沿用 WebSocket 诊断的 12 位短哈希长度
    key.expose_to_store()
        .chars()
        .take(AFFINITY_KEY_HASH_LENGTH)
        .collect()
}

pub(crate) fn opaque_affinity_key(domain: &str, value: &str) -> Option<ProviderSessionAffinityKey> {
    let mut hasher = Sha256::new();
    hasher.update(b"codex-session-affinity-v1\0");
    hasher.update(domain.as_bytes());
    hasher.update(b"\0");
    hasher.update(value.as_bytes());
    ProviderSessionAffinityKey::try_new(hex::encode(hasher.finalize())).ok()
}

/// 恢复旧版 `cyber_policy` 的会话隔离键
///
/// 它只接受显式 session/conversation 或客户端明确给出的 prompt cache key，避免将
/// 请求内容哈希误当成长会话；`previous_response_id` 续写不参与该策略
pub(crate) fn derive_codex_cyber_policy_session_key(
    request: &CodexResponsesRequest,
    client_api_key_id: &ClientApiKeyId,
) -> Option<ProviderSessionAffinityKey> {
    if request.previous_response_id().is_some() {
        return None;
    }
    let session_id = non_empty(request.client_session_id.as_deref())
        .or_else(|| non_empty(request.client_conversation_id.as_deref()))
        .or_else(|| {
            request
                .explicit_prompt_cache_key
                .then(|| request.prompt_cache_key())
                .flatten()
                .and_then(|value| non_empty(Some(value)))
        })?;
    let mut hasher = Sha256::new();
    hasher.update(b"cyber-policy-session\0");
    hasher.update(client_api_key_id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(session_id.as_bytes());
    ProviderSessionAffinityKey::try_new(hex::encode(hasher.finalize())).ok()
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// 官方 Images 的轮次 ID 与 Responses turn_id 对应，关联必须隔离客户端 API Key
pub(crate) fn derive_turn_alias(
    turn_id: &str,
    client: &ClientApiKeyId,
) -> Option<ProviderSessionAffinityKey> {
    let turn_id = non_empty(Some(turn_id))?;
    opaque_affinity_key("client-turn", &format!("{}\0{turn_id}", client.as_str()))
}
