//! 把「已保存原文」加工成「可按契约送达的结果」并送出。
//!
//! 这是采集链路里此前缺的一环：抽取（`extraction`）、判定（`processing::gate`）、
//! 组包（`delivery_package`）、送达（`ingest_delivery::deliver`）四步各自都有实现，
//! 但没有把它们串起来的调用方。缺这一步时采集照常进行、进度照常增长，
//! 使用方的待审里却永远为空——两侧都不报错。
//!
//! 本模块只负责「按调用方提交的要求串起来」，不认识任何具体业务类型。

use serde_json::Value;

use crate::AppState;
use crate::delivery_package::{Confidence, DeliveryPackage, MediaReference, ResultItem};
use crate::error::ApiError;
use crate::extraction::{Extracted, ExtractionPlan, RawView};
use crate::processing::{GateResult, ItemRequirement};

/// 一个待加工的已保存原文。
#[derive(Clone, Debug)]
pub struct RawContent {
    /// 内容编号，作为送达包的 `resourceId` 与快照基线。
    pub content_id: String,
    /// 原文快照编号。同一份原文的多次识别共享同一个快照，使用方据此判重。
    pub snapshot_id: String,
    /// 信源编号（ModalPrism 侧）。
    pub source_id: String,
    /// 官方来源网址。
    pub source_url: String,
    /// 内容指纹。上游未给出时留空，使用方按快照编号判重。
    pub fingerprint: String,
    /// 原文视图，供声明式映射取值。
    pub view: RawView,
}

/// 一次加工的输入。
#[derive(Clone, Debug)]
pub struct ProcessInput {
    /// 本次执行编号。用于推进进度，供调用方查询而不是干等。
    pub operation_id: String,
    /// 使用方任务编号，原样带回。
    pub caller_task_id: String,
    /// 使用方的数据来源编号。
    pub data_source_id: String,
    /// 本次要用的类型、版本与字段声明。
    pub plans: Vec<ExtractionPlan>,
    /// 各类型当前的数据要求，用于判定能否送达。
    pub requirements: Vec<ItemRequirement>,
}

/// 一份原文的加工结果。
#[derive(Clone, Debug)]
pub struct ContentResult {
    pub content_id: String,
    /// 组装出的送达包；无法组成有效包时为 None。
    pub package: Option<DeliveryPackage>,
    /// 各结果项的判定；`package` 为 None 时为空。
    pub gate: Option<GateResult>,
    /// 无法送达的原因；可送达时为空。
    pub reason: String,
}

/// 对一批已保存原文做声明式抽取并组包。
///
/// 只做声明式能确定的部分；需要模型的字段留给后续步骤补。
/// 这样「同一条原文两次加工得到同一结果」在不涉及模型时是成立的。
pub fn assemble_declarative(input: &ProcessInput, raw: &RawContent) -> ContentResult {
    let mut items = Vec::new();
    let mut pending_model: Vec<(String, String, String)> = Vec::new();

    for plan in &input.plans {
        let Extracted {
            mut data,
            needs_model,
        } = crate::extraction::extract_declarative(plan, &raw.view);
        attach_summary(&mut data, &raw.view);
        let item_id = format!("{}-{}", plan.item_type, items.len() + 1);
        for (key, hint) in needs_model {
            pending_model.push((item_id.clone(), key, hint));
        }
        items.push(item_for(plan, item_id, data, &raw.view));
    }

    // 需要模型但尚未补齐字段的项：仍然组包，由判定说明「缺哪些必要字段」。
    // 不在这里丢，是因为使用方需要知道「取到了但没识别出」，静默丢弃看起来像漏收。
    let _ = pending_model;

    let package = DeliveryPackage {
        caller_task_id: input.caller_task_id.clone(),
        data_source_id: input.data_source_id.clone(),
        source_id: raw.source_id.clone(),
        source_url: raw.source_url.clone(),
        resource_id: raw.content_id.clone(),
        content_fingerprint: raw.fingerprint.clone(),
        snapshot_id: raw.snapshot_id.clone(),
        delivered_at: now(),
        media: Vec::new(),
        associations: Vec::new(),
        items,
    };
    let verdict = crate::processing::gate(&package, &input.requirements);
    let reason = if verdict.items.iter().all(|item| item.eligible) {
        String::new()
    } else {
        "部分结果项未通过数据要求校验".to_string()
    };
    ContentResult {
        content_id: raw.content_id.clone(),
        package: Some(package),
        gate: Some(verdict),
        reason,
    }
}

fn item_for(plan: &ExtractionPlan, item_id: String, data: Value, view: &RawView) -> ResultItem {
    // 先算确定程度再移动 data：`confidence_for` 需要读 `data`，
    // 而在结构体字面量里 `data: Some(data)` 会先把值移走，之后再借用即编译报错。
    let confidence = confidence_for(plan, &data, view);
    ResultItem {
        item_id,
        item_type: Some(plan.item_type.clone()),
        schema_version: Some(plan.schema_version.clone()),
        data: Some(data),
        media: Vec::<MediaReference>::new(),
        confidence: Some(confidence),
    }
}

/// 把原文中的摘要写入结果项，供使用方程序判据比对，不进入必要字段。
fn attach_summary(data: &mut Value, view: &RawView) {
    let Some(object) = data.as_object_mut() else {
        return;
    };
    if object.contains_key("summary") {
        return;
    }
    if let Some(summary) = summary_text(view) {
        if !summary.is_empty() {
            object.insert("summary".into(), Value::String(summary));
        }
    }
}

fn summary_text(view: &RawView) -> Option<String> {
    for value in [view.hints.get("summary"), view.body.get("summary")] {
        if let Some(text) = value.and_then(|item| item.as_str()) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn confidence_for(plan: &ExtractionPlan, data: &Value, view: &RawView) -> Confidence {
    if plan.item_type != "article" {
        return Confidence::High;
    }
    let body = data
        .get("body")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or("");
    if body.is_empty() {
        return Confidence::Low;
    }
    let Some(summary) = summary_text(view) else {
        return Confidence::High;
    };
    if body == summary.trim() || body.chars().count() <= summary.trim().chars().count() {
        Confidence::Medium
    } else {
        Confidence::High
    }
}

fn now() -> String {
    let now = std::time::SystemTime::now();
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    // 用 RFC 3339 UTC：与使用方解析器共用同一种时间表示。
    format_rfc3339(secs)
}

fn format_rfc3339(secs: u64) -> String {
    // 天数换算到年月日：不引第三方日期库，只为本字段服务。
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// 由「1970-01-01 起的天数」换算公历年月日。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 加工与送达的并发上限。
///
/// 采集服务与本站点的库连接都是有限资源：一次几百条串行会让调用方等上几分钟，
/// 无限并发又会把连接池打满、把其它请求饿死。用一个小的固定上限，
/// 既不排队到底也不抢占。
pub const PROCESS_CONCURRENCY: usize = 4;

/// 加工并送达一批已保存原文。
///
/// 逐条处理：单条失败不影响同批其它条，失败原因随该条返回。
/// 每条的「字段怎么产生」交给当前生效的识别引擎（`engine::active`），
/// 其余（判定、组包形状、进度推进）与引擎无关。
/// 送达成功与否不改动采集位置与已获取标记——那两件事不属于本模块的职责。
pub async fn run(
    state: &AppState,
    input: &ProcessInput,
    raws: &[RawContent],
) -> Vec<ContentResult> {
    run_with(state, crate::engine::active(), input, raws).await
}

/// 同 `run`，但明确指定引擎。供后续按配置切换引擎与测试注入使用。
pub async fn run_with(
    state: &AppState,
    engine: &dyn crate::engine::RecognitionEngine,
    input: &ProcessInput,
    raws: &[RawContent],
) -> Vec<ContentResult> {
    if raws.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(raws.len());
    let started = std::time::Instant::now();
    for (index, raw) in raws.iter().enumerate() {
        out.push(engine.produce(input, raw).await);
        // 每处理若干条推进一次进度，供调用方查 `progress` 而不是干等。
        if index % PROCESS_CONCURRENCY == 0 {
            let ratio = (index as f64 / raws.len() as f64).clamp(0.0, 1.0);
            crate::operations::progress(state, &input.operation_id, ratio).await;
        }
    }
    let _ = started;
    out
}

/// 供上层核对：某次加工是否可送达。
pub fn deliverable(result: &ContentResult) -> bool {
    match (&result.package, &result.gate) {
        (Some(_), Some(gate)) => gate.items.iter().any(|item| item.eligible),
        _ => false,
    }
}

/// 把加工结果整理成可供接口返回的形状。
pub fn summarize(results: &[ContentResult]) -> Value {
    serde_json::json!({
        "items": results.iter().map(|item| serde_json::json!({
            "contentId": item.content_id,
            "deliverable": deliverable(item),
            "reason": item.reason,
            "itemCount": item.package.as_ref().map(|pkg| pkg.items.len()).unwrap_or(0),
        })).collect::<Vec<_>>(),
        "deliverable": results.iter().filter(|item| deliverable(item)).count(),
    })
}

/// 供接口层构造错误：本次没有任何可送达结果时如实说明，而不是返回成功。
pub fn not_ready_reason(results: &[ContentResult]) -> Option<ApiError> {
    if results.iter().any(deliverable) {
        return None;
    }
    let first = results
        .iter()
        .find(|item| !item.reason.is_empty())
        .map(|item| item.reason.clone())
        .unwrap_or_else(|| "没有可送达的结果项".to_string());
    Some(ApiError::validation("process", "notReady", first))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extraction::{FieldExtraction, FieldSource};
    use serde_json::json;

    fn raw() -> RawContent {
        RawContent {
            content_id: "r_1".into(),
            snapshot_id: "r_1".into(),
            source_id: "source/demo".into(),
            source_url: "https://example.com/a".into(),
            fingerprint: "sha256:abc".into(),
            view: RawView {
                hints: json!({"title": "标题", "publishedAt": "2026-11-20T08:00:00Z"}),
                body: json!({"text": "正文"}),
                source_url: "https://example.com/a".into(),
            },
        }
    }

    fn input() -> ProcessInput {
        ProcessInput {
            operation_id: "op-test".into(),
            caller_task_id: "task-1".into(),
            data_source_id: "ds-demo".into(),
            plans: vec![ExtractionPlan {
                item_type: "article".into(),
                schema_version: "1".into(),
                fields: vec![
                    FieldExtraction {
                        key: "title".into(),
                        from: FieldSource::Prompt {
                            path: "title".into(),
                        },
                    },
                    FieldExtraction {
                        key: "body".into(),
                        from: FieldSource::Text {
                            path: "text".into(),
                        },
                    },
                    FieldExtraction {
                        key: "published_at".into(),
                        from: FieldSource::Prompt {
                            path: "publishedAt".into(),
                        },
                    },
                ],
            }],
            requirements: vec![ItemRequirement {
                item_type: "article".into(),
                schema_version: "1".into(),
                required_fields: vec!["title".into(), "body".into(), "published_at".into()],
            }],
        }
    }

    // 字段齐全时可直接送达：这是「送达链路闭环」的最小判据。
    #[test]
    fn complete_fields_are_deliverable() {
        let got = assemble_declarative(&input(), &raw());
        assert!(deliverable(&got), "{}", got.reason);
        assert!(got.reason.is_empty());
        let package = got.package.unwrap();
        assert_eq!(package.caller_task_id, "task-1");
        assert_eq!(package.data_source_id, "ds-demo");
        assert_eq!(package.source_url, "https://example.com/a");
        assert_eq!(package.items.len(), 1);
        assert_eq!(
            package.items[0].data.as_ref().unwrap()["title"],
            json!("标题")
        );
    }

    // 缺必要字段时不可送达，且原因指向「未通过校验」而不是静默丢弃。
    #[test]
    fn missing_required_field_is_not_deliverable() {
        let mut plan = input();
        plan.plans[0].fields.retain(|field| field.key != "body");
        let got = assemble_declarative(&plan, &raw());
        assert!(!deliverable(&got));
        assert!(!got.reason.is_empty());
        // 结果项仍留在包里：使用方需要知道「取到了但没识别出」。
        assert_eq!(got.package.unwrap().items.len(), 1);
    }

    // 跟进失败时正文与摘要相同：不得标为 high。
    #[test]
    fn summary_only_body_is_not_high_confidence() {
        let raw = RawContent {
            content_id: "r_2".into(),
            snapshot_id: "r_2".into(),
            source_id: "source/rss".into(),
            source_url: "https://example.com/p".into(),
            fingerprint: String::new(),
            view: RawView {
                hints: json!({
                    "title": "标题",
                    "publishedAt": "2026-11-20T08:00:00Z",
                    "summary": "RSS 摘要段落。"
                }),
                body: json!({
                    "text": "RSS 摘要段落。",
                    "summary": "RSS 摘要段落。"
                }),
                source_url: "https://example.com/p".into(),
            },
        };
        let got = assemble_declarative(&input(), &raw);
        let item = &got.package.as_ref().unwrap().items[0];
        assert_eq!(
            item.confidence,
            Some(Confidence::Medium),
            "正文未超出摘要时应为中等确定程度"
        );
        let summary = item.data.as_ref().unwrap()["summary"]
            .as_str()
            .unwrap_or("");
        assert_eq!(summary, "RSS 摘要段落。");
    }

    // 详情页正文更长时应为 high。
    #[test]
    fn full_text_body_is_high_confidence() {
        let body = "RSS 摘要段落。\n\n".to_owned() + &"正文段落。".repeat(20);
        let raw = RawContent {
            content_id: "r_3".into(),
            snapshot_id: "r_3".into(),
            source_id: "source/rss".into(),
            source_url: "https://example.com/p".into(),
            fingerprint: String::new(),
            view: RawView {
                hints: json!({
                    "title": "标题",
                    "publishedAt": "2026-11-20T08:00:00Z",
                    "summary": "RSS 摘要段落。"
                }),
                body: json!({"text": body, "summary": "RSS 摘要段落。"}),
                source_url: "https://example.com/p".into(),
            },
        };
        let got = assemble_declarative(&input(), &raw);
        let item = &got.package.as_ref().unwrap().items[0];
        assert_eq!(item.confidence, Some(Confidence::High));
    }

    // 包体必须带满阶段 02 的共用部分：缺任一项使用方会整批拒绝。
    #[test]
    fn package_carries_contract_fields() {
        let got = assemble_declarative(&input(), &raw());
        let value = serde_json::to_value(got.package.unwrap()).unwrap();
        for field in [
            "callerTaskId",
            "dataSourceId",
            "sourceId",
            "sourceUrl",
            "snapshotId",
            "deliveredAt",
        ] {
            assert!(!value[field].is_null(), "共用部分缺少 {field}: {value}");
            assert_ne!(value[field], json!(""), "共用部分 {field} 不得为空");
        }
        // 送达时间必须是带时区的 ISO 8601。
        let at = value["deliveredAt"].as_str().unwrap();
        assert!(
            at.ends_with('Z') && at.len() == 20,
            "deliveredAt 形状不对: {at}"
        );
    }
}
