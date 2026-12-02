//! 加工结果的送达（协作方案第 9、11.5 节，阶段 08 冻结）。
//!
//! 把阶段 07 已标为已获取、且通过程序结构检查的结果送到使用方接收口。
//! 接收口由使用方实现（AIEPOCH 侧为 `POST /v1/ingest/prism/packages`），
//! ModalPrism 只负责送达与判定成败。
//!
//! 三条不可越界的约束：
//!
//! - 只送已获取的项。未通过加工检查的结果留在本地，不随本批送出，也不借送达
//!   把它们标成已获取。
//! - 成败只看接收口是否同步返回 2xx。重定向、3xx、4xx、5xx 一律按失败处理；
//!   接收改为异步时必须另行确认，未确认前「已接受但尚未确认」不算成功。
//! - 送达成功或失败都不改动采集位置与已获取标记。失败只影响「这次有没有送到」，
//!   不构成回退进度或取消已获取的理由。
//!
//! **接入状态**：本模块的判定与请求构造已完成并有测试固定，但尚无可调用的入口——
//! 采集执行完成后还没有代码去组包并调用 [`deliver`]。接上它需要加工链路先产出
//! 按使用方数据要求组织的结果项（阶段 07 的 AI 识别部分），见同阶段规格的说明。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delivery_package::DeliveryPackage;
use crate::processing::GateResult;

/// 一次送达的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum DeliveryOutcome {
    /// 接收口同步返回 2xx：使用方已接收并进入待审。
    ///
    /// 2xx 只表示「收到了」，不表示已入库或已发布。
    Accepted {
        status: u16,
        /// 本批实际送出的结果项编号。
        item_ids: Vec<String>,
    },
    /// 未返回 2xx，或没有可确认的成功响应。按失败处理：重试送达或按任务编号补取。
    Failed { status: Option<u16>, reason: String },
    /// 没有可送达的项：本批全部未通过加工检查。不发出请求。
    NothingToSend,
}

impl DeliveryOutcome {
    /// 本次是否已送达成功。
    pub fn accepted(&self) -> bool {
        matches!(self, DeliveryOutcome::Accepted { .. })
    }

    /// 是否需要重试：只有失败才重试；无可送内容不重试（重试也还是同一份空批）。
    pub fn should_retry(&self) -> bool {
        matches!(self, DeliveryOutcome::Failed { .. })
    }
}

/// 接收口配置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IngestEndpoint {
    /// 使用方接收口地址，例如 `http://127.0.0.1:8080/v1/ingest/prism/packages`。
    pub url: String,
    /// 跨机部署时的服务令牌。本机互访留空。
    ///
    /// 这是服务令牌，不是操作者登录凭证：接收侧用同一方式校验来访。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_token: Option<String>,
}

/// 送达请求头。与阶段 01 的写请求约定一致。
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryHeaders {
    pub idempotency_key: String,
    pub request_id: String,
    pub project: Option<String>,
}

impl DeliveryHeaders {
    /// 按一次送达生成请求头。
    ///
    /// 幂等键可由调用方指定：同一次送达的重试必须复用同一个键，否则接收侧会把
    /// 重试当成另一次写入。`None` 时生成新键（首次尝试）。
    pub fn for_attempt(project: Option<&str>, key: Option<&str>) -> Self {
        Self {
            idempotency_key: match key {
                Some(key) => key.to_string(),
                None => wire::new_idempotency_key("ingest"),
            },
            request_id: wire::new_request_id("req_ingest"),
            project: project
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        }
    }

    /// 拼成请求头列表。
    fn pairs(&self, token: Option<&str>) -> Vec<(String, String)> {
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            (
                wire::IDEMPOTENCY_KEY.to_string(),
                self.idempotency_key.clone(),
            ),
            (wire::REQUEST_ID.to_string(), self.request_id.clone()),
        ];
        if let Some(project) = &self.project {
            headers.push((wire::PROJECT_ID.to_string(), project.clone()));
        }
        // 跨机才带令牌；本机互访不带，避免接收侧把空值判成令牌错误。
        if let Some(token) = token.map(str::trim).filter(|value| !value.is_empty()) {
            headers.push((wire::AUTHORIZATION.to_string(), format!("Bearer {token}")));
        }
        headers
    }
}

/// 本批要送出的内容：只含通过资格判定的项。
///
/// 返回 `None` 表示本批没有任何可送达的项，不应发出请求。
pub fn deliverable_package(
    package: &DeliveryPackage,
    gate: &GateResult,
) -> Option<(DeliveryPackage, Vec<String>)> {
    let mut kept = Vec::new();
    let mut ids = Vec::new();
    for (index, item) in package.items.iter().enumerate() {
        let Some(verdict) = gate.items.get(index) else {
            continue;
        };
        if !verdict.deliverable() {
            continue;
        }
        kept.push(item.clone());
        ids.push(item.item_id.clone());
    }
    if kept.is_empty() {
        return None;
    }
    let mut out = package.clone();
    out.items = kept;
    // 剔除无效关联：它们指向本批不存在的项，送出去接收侧无从解释。
    // 同时剔除「指向已被筛掉的项」的关联——那些项没随本批送出，引用同样落空。
    let kept_ids: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let rejected: std::collections::HashSet<usize> = gate
        .bad_associations
        .iter()
        .map(|(index, _)| *index)
        .collect();
    out.associations = package
        .associations
        .iter()
        .enumerate()
        .filter(|(index, _)| !rejected.contains(index))
        .filter(|(_, association)| {
            association
                .items
                .iter()
                .all(|item| kept_ids.contains(item.as_str()))
        })
        .map(|(_, association)| association.clone())
        .collect();
    Some((out, ids))
}

/// 送达一次。
///
/// `proxy` 是出站代理设置（与其它出站共用同一条链路，不另建请求器）。
/// 只返回结果，不改动采集位置或已获取标记——那两件事不属于送达的职责。
pub async fn deliver(
    endpoint: &IngestEndpoint,
    headers: &DeliveryHeaders,
    package: &DeliveryPackage,
    gate: &GateResult,
    proxy: &egress::ProxySetting,
) -> DeliveryOutcome {
    let Some((body, item_ids)) = deliverable_package(package, gate) else {
        // 全部项都未通过加工检查：不发出请求，也不把这些项标成已获取。
        return DeliveryOutcome::NothingToSend;
    };
    let payload = match serde_json::to_string(&body) {
        Ok(text) => text,
        Err(error) => {
            return DeliveryOutcome::Failed {
                status: None,
                reason: format!("送达包序列化失败: {error}"),
            };
        }
    };
    let reply = workflow::http_request_with(
        "POST",
        &endpoint.url,
        &headers.pairs(endpoint.service_token.as_deref()),
        Some(payload),
        std::time::Duration::from_secs(30),
        proxy,
        // 接收口返回 3xx 就是「没接受」：跟随重定向会把它跟到别处的 2xx，
        // 从而把一次未接受误判成送达成功。
        workflow::Redirects::Stop,
    )
    .await;
    match reply {
        Ok(reply) if (200..300).contains(&reply.status) => DeliveryOutcome::Accepted {
            status: reply.status,
            item_ids,
        },
        Ok(reply) => DeliveryOutcome::Failed {
            status: Some(reply.status),
            reason: format!(
                "接收口返回 {}，按失败处理: {}",
                reply.status,
                truncate(&reply.body, 300)
            ),
        },
        Err(error) => DeliveryOutcome::Failed {
            status: None,
            reason: format!("送达请求失败: {error}"),
        },
    }
}

/// 截断响应正文，避免把整页错误内容写进记录。
fn truncate(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

/// 送达记录：留存每次尝试，供重试与补取核对。
///
/// 记录不改动采集位置与已获取；它的作用是让「这次有没有送到」可查，
/// 以及在重试时复用同一个幂等键。
pub fn record(outcome: &DeliveryOutcome, headers: &DeliveryHeaders, caller_task_id: &str) -> Value {
    let (status, item_ids, reason) = match outcome {
        DeliveryOutcome::Accepted { status, item_ids } => (Some(*status), item_ids.clone(), None),
        DeliveryOutcome::Failed { status, reason } => (*status, Vec::new(), Some(reason.clone())),
        DeliveryOutcome::NothingToSend => (None, Vec::new(), Some("没有可送达的项".into())),
    };
    serde_json::json!({
        "callerTaskId": caller_task_id,
        "idempotencyKey": headers.idempotency_key,
        "requestId": headers.request_id,
        "status": if outcome.accepted() { "accepted" } else if matches!(outcome, DeliveryOutcome::NothingToSend) { "skipped" } else { "failed" },
        "httpStatus": status,
        "itemIds": item_ids,
        "reason": reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery_package::{Confidence, ResultItem};
    use crate::processing::{ItemRequirement, gate};
    use serde_json::json;

    fn item(id: &str, data: Value, confidence: Option<Confidence>) -> ResultItem {
        ResultItem {
            item_id: id.into(),
            item_type: Some("article".into()),
            schema_version: Some("1".into()),
            data: Some(data),
            media: vec![],
            confidence,
        }
    }

    fn package(items: Vec<ResultItem>) -> DeliveryPackage {
        DeliveryPackage {
            caller_task_id: "task-08-001".into(),
            data_source_id: "ds-any".into(),
            source_id: "src-any".into(),
            source_url: "https://example.com/p".into(),
            resource_id: "res-1".into(),
            content_fingerprint: "sha256:abc".into(),
            snapshot_id: "snap-1".into(),
            delivered_at: "2026-11-30T10:00:00+08:00".into(),
            media: vec![],
            associations: vec![],
            items,
        }
    }

    fn requirement() -> ItemRequirement {
        ItemRequirement {
            item_type: "article".into(),
            schema_version: "1".into(),
            required_fields: vec!["title".into(), "body".into(), "publishedAt".into()],
        }
    }

    fn good_data() -> Value {
        json!({"title": "t", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"})
    }

    // 08-01：只有通过资格判定的项进入送达包。
    #[test]
    fn only_eligible_items_are_packaged() {
        let pkg = package(vec![
            item("ok", good_data(), Some(Confidence::High)),
            // 缺正文：加工检查未通过，不得进入送达包。
            item(
                "bad",
                json!({"title": "t", "publishedAt": "2026-11-01T00:00:00Z"}),
                None,
            ),
        ]);
        let gate = gate(&pkg, &[requirement()]);
        let (out, ids) = deliverable_package(&pkg, &gate).expect("应有一项可送达");
        assert_eq!(ids, vec!["ok".to_string()]);
        assert_eq!(out.items.len(), 1);
        assert_eq!(out.items[0].item_id, "ok");
        // 共用部分原样保留，便于接收侧按同一条结果理解。
        assert_eq!(out.caller_task_id, "task-08-001");
        assert_eq!(out.source_url, "https://example.com/p");
    }

    // 所有项都未通过时不应发出请求。
    #[test]
    fn nothing_to_send_when_no_item_passes() {
        let pkg = package(vec![item("bad", json!({"title": "t"}), None)]);
        let gate = gate(&pkg, &[requirement()]);
        assert!(deliverable_package(&pkg, &gate).is_none());
    }

    // 08-06：包内原样带回任务编号；请求头带幂等键与请求编号。
    #[test]
    fn headers_carry_contract_fields() {
        let headers = DeliveryHeaders::for_attempt(Some("proj_x"), None);
        assert!(headers.idempotency_key.len() >= 8 && headers.idempotency_key.len() <= 200);
        assert!(!headers.request_id.is_empty());
        let pairs = headers.pairs(None);
        let names: Vec<&str> = pairs.iter().map(|(name, _)| name.as_str()).collect();
        assert!(names.contains(&"idempotency-key"));
        assert!(names.contains(&"x-request-id"));
        assert!(names.contains(&"x-project-id"));

        // 重试复用同一键：由调用方传入。
        let retry = DeliveryHeaders::for_attempt(Some("proj_x"), Some(&headers.idempotency_key));
        assert_eq!(retry.idempotency_key, headers.idempotency_key);
    }

    // 08-08：跨机带服务令牌；本机不带，避免接收侧把空值判成令牌错误。
    #[test]
    fn service_token_only_when_configured() {
        let headers = DeliveryHeaders::for_attempt(None, None);
        let local = headers.pairs(None);
        assert!(
            !local.iter().any(|(name, _)| name == "authorization"),
            "本机互访不应带令牌"
        );
        let remote = headers.pairs(Some("s3cret"));
        let auth = remote
            .iter()
            .find(|(name, _)| name == "authorization")
            .map(|(_, value)| value.clone());
        assert_eq!(auth.as_deref(), Some("Bearer s3cret"));
    }

    // 08-07：媒体以引用传递，不在包内嵌入二进制。
    #[test]
    fn media_stays_a_reference() {
        let mut with_media = item("m", good_data(), Some(Confidence::High));
        with_media.media = vec![crate::delivery_package::MediaReference {
            uri: "https://example.com/cover.png".into(),
            kind: "image".into(),
        }];
        let pkg = package(vec![with_media]);
        let gate = gate(&pkg, &[requirement()]);
        let (out, _) = deliverable_package(&pkg, &gate).unwrap();
        assert_eq!(out.items[0].media.len(), 1);
        assert_eq!(out.items[0].media[0].uri, "https://example.com/cover.png");
        // 引用只有地址与种类两个字段，没有承载二进制的位置。
        let raw = serde_json::to_value(&out.items[0].media[0]).unwrap();
        assert_eq!(raw.as_object().unwrap().len(), 2);
    }

    // 记录里保留任务编号与幂等键，供重试与补取核对。
    #[test]
    fn record_keeps_task_and_key() {
        let headers = DeliveryHeaders::for_attempt(None, None);
        let outcome = DeliveryOutcome::Accepted {
            status: 200,
            item_ids: vec!["i1".into()],
        };
        let value = record(&outcome, &headers, "task-08-001");
        assert_eq!(value["callerTaskId"], "task-08-001");
        assert_eq!(value["idempotencyKey"], headers.idempotency_key);
        assert_eq!(value["status"], "accepted");
        assert_eq!(value["httpStatus"], 200);
    }

    // 成败判定：只有 2xx 是成功；无可送内容不触发重试。
    #[test]
    fn outcome_predicates() {
        assert!(
            DeliveryOutcome::Accepted {
                status: 201,
                item_ids: vec![]
            }
            .accepted()
        );
        assert!(
            !DeliveryOutcome::Accepted {
                status: 201,
                item_ids: vec![]
            }
            .should_retry()
        );
        let failed = DeliveryOutcome::Failed {
            status: Some(503),
            reason: "x".into(),
        };
        assert!(!failed.accepted());
        assert!(failed.should_retry());
        let nothing = DeliveryOutcome::NothingToSend;
        assert!(!nothing.accepted());
        assert!(!nothing.should_retry());
    }

    // 无效关联不得随包送出：它指向本批不存在的项，接收侧无从解释。
    #[test]
    fn invalid_associations_are_dropped() {
        use crate::delivery_package::Association;
        let mut pkg = package(vec![
            item("i1", good_data(), Some(Confidence::High)),
            item("bad", json!({"title": "t"}), None),
        ]);
        pkg.associations = vec![
            // 有效：指向两个有效项。
            Association {
                items: vec!["i1".into(), "i1".into()],
            },
            // 无效：只指向一个项。
            Association {
                items: vec!["i1".into()],
            },
            // 无效：指向不存在的项。
            Association {
                items: vec!["i1".into(), "ghost".into()],
            },
            // 无效：指向本批会被筛掉的项——送出后引用同样落空。
            Association {
                items: vec!["i1".into(), "bad".into()],
            },
        ];
        let result = gate(&pkg, &[requirement()]);

        // 判定层记录了无效关联。
        assert!(
            !result.bad_associations.is_empty(),
            "应记录无效关联: {result:?}"
        );

        let (out, ids) = deliverable_package(&pkg, &result).expect("应有一项可送达");
        assert_eq!(ids, vec!["i1".to_string()]);
        // 送出的包只保留指向本批实际送出项的关联。
        assert_eq!(
            out.associations.len(),
            1,
            "只应留下有效关联: {:?}",
            out.associations
        );
        assert_eq!(
            out.associations[0].items,
            vec!["i1".to_string(), "i1".to_string()]
        );
    }
}
