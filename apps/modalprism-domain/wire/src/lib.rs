//! 写请求约定（协作方案第 11 节，阶段 01 冻结）。
//!
//! 服务端校验与自有调用方必须使用同一份规则：写请求携带 `Idempotency-Key`
//! （8 至 200 个字符）与 `X-Request-Id`，跨机再带 `Authorization: Bearer`
//! 服务令牌。规则写在这里，调用方不再各自拼一份，避免服务端收紧后内部链路
//! 仍在发不合规的请求。
//!
//! 令牌生成只保证「不同一次调用不会撞键」，不承担业务幂等：同一次下达的重放
//! 必须复用同一个键，那由调用方的任务编号决定，不由这里生成。

/// 幂等键请求头。
pub const IDEMPOTENCY_KEY: &str = "idempotency-key";
/// 请求编号请求头。
pub const REQUEST_ID: &str = "x-request-id";
/// 项目标识请求头。
pub const PROJECT_ID: &str = "x-project-id";
/// 服务令牌请求头。
pub const AUTHORIZATION: &str = "authorization";

/// 幂等键长度下限（含）。
pub const IDEMPOTENCY_MIN: usize = 8;
/// 幂等键长度上限（含）。
pub const IDEMPOTENCY_MAX: usize = 200;

/// 幂等键不合规的原因。`None` 表示合规。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRejection {
    /// 缺失或全空白。
    Missing,
    /// 长度不在 [`IDEMPOTENCY_MIN`] 到 [`IDEMPOTENCY_MAX`] 之间。
    Length,
}

/// 校验幂等键。按字符数计长，与请求头按 UTF-8 文本处理的语义一致。
pub fn check_idempotency_key(key: &str) -> Result<(), KeyRejection> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(KeyRejection::Missing);
    }
    let len = trimmed.chars().count();
    if !(IDEMPOTENCY_MIN..=IDEMPOTENCY_MAX).contains(&len) {
        return Err(KeyRejection::Length);
    }
    Ok(())
}

/// 校验请求编号：非空白即可。方案未规定其格式，只要求能追踪单次调用。
pub fn check_request_id(request_id: &str) -> Result<(), KeyRejection> {
    if request_id.trim().is_empty() {
        return Err(KeyRejection::Missing);
    }
    Ok(())
}

/// 新的一次调用的幂等键。前缀便于在日志里认出是哪个入口生成的。
pub fn new_idempotency_key(prefix: &str) -> String {
    let id = ulid::Ulid::new().to_string().to_lowercase();
    match prefix.trim() {
        "" => id,
        prefix => format!("{prefix}-{id}"),
    }
}

/// 新的一次调用的请求编号。
pub fn new_request_id(prefix: &str) -> String {
    let id = ulid::Ulid::new().to_string().to_lowercase();
    match prefix.trim() {
        "" => format!("req_{id}"),
        prefix => format!("{prefix}_{id}"),
    }
}

/// 服务令牌的环境变量名。跨机部署时两侧都从这里取同一份令牌。
pub const SERVICE_TOKEN_ENV: &str = "MODALPRISM_SERVICE_TOKEN";

/// 写请求的来访判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Visit {
    /// 放行。
    Allow,
    /// 拒绝：需要有效的服务令牌。
    Unauthorized,
    /// 拒绝：服务对外可写但未配置令牌，配置本身不完整。
    TokenNotConfigured,
}

/// 判定一次写入是否需要并提供了正确的服务令牌（阶段 01 运行边界）。
///
/// - 只监听本机：本机互访，不要求令牌
/// - 只读请求：不写入，不要求令牌
/// - 对外监听但未配置令牌：拒绝，而不是放行（放行等于把写入接口对外开放）
/// - 对外监听且配置了令牌：请求必须带上同一个 `Bearer` 令牌
///
/// 判定只看监听地址与请求头，不看调用方身份：接收送达结果用服务令牌，
/// 不用操作者登录凭证。
pub fn judge_visit(
    loopback_only: bool,
    is_write: bool,
    configured_token: Option<&str>,
    authorization: Option<&str>,
) -> Visit {
    if loopback_only || !is_write {
        return Visit::Allow;
    }
    let Some(expected) = configured_token
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Visit::TokenNotConfigured;
    };
    let provided = authorization
        .map(str::trim)
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);
    match provided {
        Some(value) if value == expected => Visit::Allow,
        _ => Visit::Unauthorized,
    }
}

/// 当前进程配置的服务令牌。未配置时返回 `None`，本机互访不需要它。
pub fn service_token() -> Option<String> {
    std::env::var(SERVICE_TOKEN_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 给写请求补齐双头与（跨机时的）服务令牌，并带上项目上下文。
///
/// `key` 与 `request_id` 由调用方给出：同一次下达的重放要复用同一个键，
/// 不能在这里每次生成，否则重放会被当成另一次独立写入。
pub fn stamp_write(
    request: reqwest::RequestBuilder,
    key: &str,
    request_id: &str,
    project: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut request = request
        .header(IDEMPOTENCY_KEY, key)
        .header(REQUEST_ID, request_id);
    if let Some(project) = project.map(str::trim).filter(|value| !value.is_empty()) {
        request = request.header(PROJECT_ID, project);
    }
    if let Some(token) = service_token() {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_length_window_is_inclusive() {
        assert_eq!(check_idempotency_key(""), Err(KeyRejection::Missing));
        assert_eq!(check_idempotency_key("   "), Err(KeyRejection::Missing));
        assert_eq!(check_idempotency_key("1234567"), Err(KeyRejection::Length));
        assert_eq!(check_idempotency_key("12345678"), Ok(()));
        assert_eq!(check_idempotency_key(&"a".repeat(200)), Ok(()));
        assert_eq!(
            check_idempotency_key(&"a".repeat(201)),
            Err(KeyRejection::Length)
        );
    }

    #[test]
    fn generated_key_and_request_id_are_accepted_by_the_same_rules() {
        let key = new_idempotency_key("cli");
        assert!(key.starts_with("cli-"), "{key}");
        assert_eq!(check_idempotency_key(&key), Ok(()));
        let request_id = new_request_id("req_cli");
        assert!(request_id.starts_with("req_cli_"), "{request_id}");
        assert_eq!(check_request_id(&request_id), Ok(()));
        assert_ne!(new_idempotency_key("cli"), new_idempotency_key("cli"));
    }

    #[test]
    fn request_id_only_needs_to_be_present() {
        assert_eq!(check_request_id("a"), Ok(()));
        assert_eq!(check_request_id(""), Err(KeyRejection::Missing));
    }

    /// 01-16 / 01-17：本机互访不要令牌；对外监听时写请求必须带对令牌。
    #[test]
    fn visit_rules_cover_loopback_and_cross_host() {
        // 本机互访：不要求令牌。
        assert_eq!(judge_visit(true, true, None, None), Visit::Allow);
        // 只读请求：不写入，也不要求令牌。
        assert_eq!(judge_visit(false, false, None, None), Visit::Allow);
        // 对外监听但未配置令牌：拒绝，而不是放行。
        assert_eq!(
            judge_visit(false, true, None, None),
            Visit::TokenNotConfigured
        );
        assert_eq!(
            judge_visit(false, true, Some("   "), None),
            Visit::TokenNotConfigured
        );
        // 对外监听且配置了令牌：缺令牌、错令牌都拒绝。
        assert_eq!(
            judge_visit(false, true, Some("s3cret"), None),
            Visit::Unauthorized
        );
        assert_eq!(
            judge_visit(false, true, Some("s3cret"), Some("Bearer wrong")),
            Visit::Unauthorized
        );
        // 裸令牌（缺 Bearer 前缀）同样拒绝：只认一种形态，避免两种写法都放行。
        assert_eq!(
            judge_visit(false, true, Some("s3cret"), Some("s3cret")),
            Visit::Unauthorized
        );
        assert_eq!(
            judge_visit(false, true, Some("s3cret"), Some("Bearer s3cret")),
            Visit::Allow
        );
    }
}
