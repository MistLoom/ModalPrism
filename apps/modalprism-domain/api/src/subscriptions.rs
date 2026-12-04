//! 数据订阅：声明所需数据结构，由识别链路抽取后按期望格式投递到目标端点。
//!
//! 订阅是一份元数据文档（kind: `subscription`）：`target` 圈定数据范围（策略 /
//! 计划 / 手动勾选的信源集合），`schemas` 声明期望的数据结构（字段含说明、是否
//! 必填、数据类型，类型可多选；支持嵌套 object/array），`delivery` 声明投递格式
//! 与通道。识别与投递由后台处理链异步执行，不阻塞采集主链路（见
//! `docs/data-subscription-design.md`）。
//!
//! 本文件只负责订阅资源的生命周期（CRUD + 启停）与「JSON 样本 → 结构推断」；
//! 匹配、抽取与投递的执行侧在后续增量接入。

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use strata_model::{Expr, OrderBy, Query as StrataQuery, QueryFrom, SelectItem};
use tokio::sync::Semaphore;

use crate::error::ApiError;
use crate::util;
use crate::{AppState, Shared, content, delivery, new_id, now};

pub const SUBSCRIPTION_KIND: &str = "subscription";

/// 结构嵌套深度上限：防止递归声明失控。
const MAX_DEPTH: usize = 5;
/// 单个结构里的字段数上限。
const MAX_FIELDS: usize = 64;
/// 订阅可声明的结构数上限。
const MAX_SCHEMAS: usize = 16;
/// 订阅名上限。
const NAME_LIMIT: usize = 80;

/// 字段允许的数据类型。多类型按声明顺序依次尝试匹配。
const FIELD_TYPES: &[&str] = &[
    "string", "number", "boolean", "date", "url", "array", "object", "enum",
];

/// 订阅目标的合法种类。
const TARGET_KINDS: &[&str] = &["strategy", "plan", "sources"];

/// 投递格式的合法种类。
const FORMATS: &[&str] = &["json", "yaml", "csv", "md", "text"];

/// 投递通道的合法种类。webhook/http-api 走出站网关；file 写盘；cli 拉子进程。
const CHANNEL_KINDS: &[&str] = &["webhook", "http-api", "file", "cli"];

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    /// `all` 取消项目过滤（管理与迁移用）；缺省只列当前项目。
    #[serde(default)]
    scope: Option<String>,
    /// 记录列表的条数上限（仅 records 用）。
    #[serde(default)]
    limit: Option<String>,
    /// 按内容编号过滤记录（仅 records 用）：内容库详情页回看该内容的订阅产出。
    #[serde(default)]
    contentId: Option<String>,
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/subscriptions", get(list_subscriptions).post(create_subscription))
        .route("/subscriptions/inferSchema", post(infer_schema))
        .route("/subscriptions/records", get(list_records))
        .route("/subscriptions/stats", get(stats))
        .route(
            "/subscriptions/{subscriptionId}",
            get(get_subscription)
                .patch(update_subscription)
                .delete(delete_subscription),
        )
        .route("/subscriptions/{subscriptionId}/enable", post(enable_subscription))
        .route("/subscriptions/{subscriptionId}/disable", post(disable_subscription))
}

// ---------------------------------------------------------------------------
// 结构校验（递归）
// ---------------------------------------------------------------------------

fn validate_types(types: &[Value], at: String) -> Result<(), ApiError> {
    if types.is_empty() {
        return Err(ApiError::validation(&at, "empty", "字段至少声明一种数据类型"));
    }
    for value in types {
        let kind = value.as_str().unwrap_or_default();
        if !FIELD_TYPES.contains(&kind) {
            return Err(ApiError::validation(
                &at,
                "unknownType",
                format!("未知的数据类型「{kind}」，可选：{FIELD_TYPES:?}"),
            ));
        }
    }
    Ok(())
}

/// 校验一个字段声明；`depth` 用于嵌套保护。
fn validate_field(field: &Value, at: String, depth: usize) -> Result<(), ApiError> {
    let map = field
        .as_object()
        .ok_or_else(|| ApiError::validation(&at, "invalid", "字段声明必须是对象"))?;
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::validation(&at, "missingName", "字段必须命名"))?;
    let at = format!("{at}.{name}");
    if depth > MAX_DEPTH {
        return Err(ApiError::validation(&at, "tooDeep", "嵌套深度超限"));
    }
    validate_types(
        map.get("types").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default(),
        at.clone(),
    )?;
    let types = map.get("types").and_then(Value::as_array).cloned().unwrap_or_default();
    let has = |kind: &str| types.iter().any(|value| value.as_str() == Some(kind));
    if has("enum") {
        let values = map.get("enum").and_then(Value::as_array);
        let ok = values.is_some_and(|values| !values.is_empty());
        if !ok {
            return Err(ApiError::validation(&at, "enumEmpty", "enum 类型必须给出候选值"));
        }
    }
    if has("object") {
        let properties = map.get("properties").and_then(Value::as_array);
        let ok = properties.is_some_and(|props| !props.is_empty());
        if !ok {
            return Err(ApiError::validation(&at, "objectEmpty", "object 类型必须声明子字段"));
        }
        let properties = properties.unwrap();
        if properties.len() > MAX_FIELDS {
            return Err(ApiError::validation(&at, "tooManyFields", "子字段数超限"));
        }
        for property in properties {
            validate_field(property, at.clone(), depth + 1)?;
        }
    }
    Ok(())
}

fn validate_schemas(schemas: &[Value]) -> Result<(), ApiError> {
    if schemas.is_empty() {
        return Err(ApiError::validation("schemas", "empty", "订阅至少声明一个数据结构"));
    }
    if schemas.len() > MAX_SCHEMAS {
        return Err(ApiError::validation("schemas", "tooMany", format!("一次订阅最多 {MAX_SCHEMAS} 个数据结构")));
    }
    for schema in schemas {
        let map = schema
            .as_object()
            .ok_or_else(|| ApiError::validation("schemas", "invalid", "数据结构声明必须是对象"))?;
        let name = map
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ApiError::validation("schemas", "missingName", "数据结构必须命名"))?;
        let fields = map.get("fields").and_then(Value::as_array);
        let ok = fields.is_some_and(|fields| !fields.is_empty());
        if !ok {
            return Err(ApiError::validation("schemas", "noFields", format!("结构「{name}」至少声明一个字段")));
        }
        let fields = fields.unwrap();
        if fields.len() > MAX_FIELDS {
            return Err(ApiError::validation("schemas", "tooManyFields", format!("结构「{name}」字段数超限")));
        }
        for field in fields {
            validate_field(field, format!("schemas.{name}"), 1)?;
        }
    }
    Ok(())
}

fn validate_target(target: &Value) -> Result<(), ApiError> {
    let map = target
        .as_object()
        .ok_or_else(|| ApiError::validation("target", "invalid", "订阅目标必须是对象"))?;
    let kind = map.get("kind").and_then(Value::as_str).unwrap_or_default();
    if !TARGET_KINDS.contains(&kind) {
        return Err(ApiError::validation(
            "target.kind",
            "unknownKind",
            format!("订阅目标必须是 {TARGET_KINDS:?} 之一"),
        ));
    }
    let ids = map.get("ids").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if ids.is_empty() {
        return Err(ApiError::validation("target.ids", "empty", "订阅目标不能为空"));
    }
    if ids.iter().any(|id| id.as_str().map(str::trim).unwrap_or_default().is_empty()) {
        return Err(ApiError::validation("target.ids", "invalid", "订阅目标 ID 不能为空"));
    }
    Ok(())
}

fn validate_delivery(delivery: &Value) -> Result<(), ApiError> {
    let map = delivery
        .as_object()
        .ok_or_else(|| ApiError::validation("delivery", "invalid", "投递声明必须是对象"))?;
    let format = map.get("format").and_then(Value::as_str).unwrap_or("json");
    if !FORMATS.contains(&format) {
        return Err(ApiError::validation(
            "delivery.format",
            "unknownFormat",
            format!("投递格式必须是 {FORMATS:?} 之一"),
        ));
    }
    let channels = map
        .get("channels")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if channels.is_empty() {
        return Err(ApiError::validation("delivery.channels", "empty", "至少配置一个投递通道"));
    }
    for channel in channels {
        let kind = channel
            .as_object()
            .and_then(|map| map.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !CHANNEL_KINDS.contains(&kind) {
            return Err(ApiError::validation(
                "delivery.channels[].kind",
                "unknownKind",
                format!("投递通道必须是 {CHANNEL_KINDS:?} 之一"),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 路由处理
// ---------------------------------------------------------------------------

async fn list_subscriptions(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let scope_all = query.scope.as_deref() == Some("all");
    let active = project.id().to_string();
    let items: Vec<Value> = state
        .store
        .list_documents(SUBSCRIPTION_KIND)
        .await?
        .into_iter()
        .filter(|doc| scope_all || doc.body["project"].as_str() == Some(active.as_str()))
        .map(|doc| doc.body)
        .collect();
    Ok(util::ok(&json!({ "items": items })))
}

/// 订阅处理记录：按项目过滤，新的在前。
async fn list_records(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let scope_all = query.scope.as_deref() == Some("all");
    let active = project.id().to_string();
    let content_filter = query.contentId.as_deref().unwrap_or_default();
    let mut items: Vec<Value> = state
        .store
        .list_documents(RECORD_KIND)
        .await?
        .into_iter()
        .filter(|doc| scope_all || doc.body["project"].as_str() == Some(active.as_str()))
        .filter(|doc| {
            content_filter.is_empty()
                || doc.body["results"]
                    .as_array()
                    .map(|results| {
                        results
                            .iter()
                            .any(|result| result["contentId"].as_str() == Some(content_filter))
                    })
                    .unwrap_or(false)
        })
        .map(|doc| doc.body)
        .collect();
    items.sort_by(|a, b| {
        b["createdAt"]
            .as_str()
            .unwrap_or_default()
            .cmp(a["createdAt"].as_str().unwrap_or_default())
    });
    items.truncate(util::limit(query.limit.as_deref())?);
    Ok(util::ok(&json!({ "items": items })))
}

/// 订阅监控统计：按订阅聚合处理条数与成功率，供面板一览识别-投递链路健康度。
/// 成功率的分母是已处理条数；`partiallySucceeded` 的轮次按部分成功计。
async fn stats(
    State(state): State<Shared>,
    project: crate::ActiveProject,
) -> Result<Response, ApiError> {
    let active = project.id().to_string();
    let subscriptions = state.store.list_documents(SUBSCRIPTION_KIND).await?;
    let records = state.store.list_documents(RECORD_KIND).await?;
    let mut rows: Vec<Value> = Vec::new();
    for doc in &subscriptions {
        if doc.body["project"].as_str() != Some(active.as_str()) {
            continue;
        }
        let mut rounds = 0usize;
        let mut processed = 0usize;
        let mut succeeded = 0usize;
        let mut partial_rounds = 0usize;
        let mut last_at: Option<&str> = None;
        for record in &records {
            if record.body["subscriptionId"].as_str() != Some(doc.id.as_str()) {
                continue;
            }
            rounds += 1;
            processed += record.body["processed"].as_u64().unwrap_or(0) as usize;
            succeeded += record.body["succeeded"].as_u64().unwrap_or(0) as usize;
            if record.body["status"].as_str() == Some("partiallySucceeded") {
                partial_rounds += 1;
            }
            let created = record.body["createdAt"].as_str().unwrap_or_default();
            if last_at.is_none_or(|latest| created > latest) {
                last_at = Some(created);
            }
        }
        let rate = if processed > 0 {
            (succeeded as f64 / processed as f64 * 10000.0).round() / 100.0
        } else {
            0.0
        };
        rows.push(json!({
            "subscriptionId": doc.id,
            "name": doc.body["name"],
            "enabled": doc.body["enabled"],
            "rounds": rounds,
            "processed": processed,
            "succeeded": succeeded,
            "partialRounds": partial_rounds,
            "successRate": rate,
            "lastRunAt": doc.body["lastRunAt"],
            "lastRecordAt": last_at,
        }));
    }
    Ok(util::ok(&json!({ "items": rows })))
}

async fn get_subscription(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(subscription_id): Path<String>,
) -> Result<Response, ApiError> {
    let doc = body(&state, &subscription_id).await?;
    if doc.0["project"].as_str() != Some(project.id()) {
        return Err(ApiError::not_found(format!("订阅 {subscription_id}")));
    }
    Ok(util::ok(&doc.0))
}

async fn create_subscription(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let map = util::object(&body)?;
    util::unknown(map, &["name", "description", "enabled", "target", "schemas", "delivery", "pipeline"])?;
    let name = subscription_name(map)?;
    ensure_unique(&state, project.id(), &name, None).await?;
    let target = map
        .get("target")
        .cloned()
        .ok_or_else(|| ApiError::validation("target", "required", "订阅必须声明目标"))?;
    validate_target(&target)?;
    let schemas = map
        .get("schemas")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| ApiError::validation("schemas", "required", "订阅必须声明数据结构"))?;
    validate_schemas(&schemas)?;
    let delivery = map.get("delivery").cloned().unwrap_or(json!({
        "format": "json",
        "channels": [{"kind": "webhook"}],
    }));
    validate_delivery(&delivery)?;
    let enabled = map.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let id = new_id("sub");
    let doc = json!({
        "id": id,
        "name": name,
        "description": util::optional_text(map, "description")?.unwrap_or_default(),
        "project": project.id(),
        "enabled": enabled,
        "target": target,
        "schemas": schemas,
        "pipeline": map.get("pipeline").cloned().unwrap_or(Value::Null),
        "delivery": delivery,
        "createdAt": now(),
        "updatedAt": now(),
    });
    state
        .store
        .insert_document(SUBSCRIPTION_KIND, &id, &doc)
        .await?;
    crate::observe::append_audit(
        &state,
        "subscription.create",
        "succeeded",
        "新建数据订阅",
        json!({"subscriptionId": id, "name": name}),
        None,
    )
    .await?;
    Ok(util::created(&doc))
}

async fn update_subscription(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(subscription_id): Path<String>,
    Json(patch): Json<Value>,
) -> Result<Response, ApiError> {
    let map = util::object(&patch)?;
    util::unknown(map, &["name", "description", "enabled", "target", "schemas", "delivery", "pipeline"])?;
    let (mut body, version) = load(&state, &subscription_id).await?;
    if body["project"].as_str() != Some(project.id()) {
        return Err(ApiError::not_found(format!("订阅 {subscription_id}")));
    }
    if let Some(name) = map.get("name") {
        let name = name.as_str().unwrap_or_default().trim().to_string();
        if name.is_empty() || name.chars().count() > NAME_LIMIT {
            return Err(ApiError::validation("name", "invalid", format!("订阅名 1..{NAME_LIMIT} 个字")));
        }
        ensure_unique(&state, project.id(), &name, Some(&subscription_id)).await?;
        body["name"] = json!(name);
    }
    if let Some(description) = map.get("description") {
        body["description"] = json!(description.as_str().unwrap_or_default().trim());
    }
    if let Some(enabled) = map.get("enabled") {
        body["enabled"] = json!(enabled.as_bool().unwrap_or(true));
    }
    if let Some(target) = map.get("target") {
        validate_target(target)?;
        body["target"] = target.clone();
    }
    if let Some(schemas) = map.get("schemas") {
        let schemas = schemas
            .as_array()
            .cloned()
            .ok_or_else(|| ApiError::validation("schemas", "invalid", "数据结构声明必须是数组"))?;
        validate_schemas(&schemas)?;
        body["schemas"] = Value::Array(schemas);
    }
    if let Some(delivery) = map.get("delivery") {
        validate_delivery(delivery)?;
        body["delivery"] = delivery.clone();
    }
    body["updatedAt"] = json!(now());
    state
        .store
        .update_document(SUBSCRIPTION_KIND, &subscription_id, &body, Some(version))
        .await?;
    crate::observe::append_audit(
        &state,
        "subscription.update",
        "succeeded",
        "更新数据订阅",
        json!({"subscriptionId": subscription_id}),
        None,
    )
    .await?;
    Ok(util::ok(&body))
}

async fn delete_subscription(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(subscription_id): Path<String>,
) -> Result<Response, ApiError> {
    let (body, _) = load(&state, &subscription_id).await?;
    if body["project"].as_str() != Some(project.id()) {
        return Err(ApiError::not_found(format!("订阅 {subscription_id}")));
    }
    state
        .store
        .delete_document(SUBSCRIPTION_KIND, &subscription_id)
        .await?;
    crate::observe::append_audit(
        &state,
        "subscription.delete",
        "succeeded",
        "删除数据订阅",
        json!({"subscriptionId": subscription_id}),
        None,
    )
    .await?;
    Ok(util::ok(&json!({"deleted": true})))
}

/// 启停开关：识别处理链只消费 `enabled=true` 的订阅。
async fn set_enabled(
    state: &AppState,
    project: &crate::ActiveProject,
    subscription_id: &str,
    enabled: bool,
) -> Result<Response, ApiError> {
    let (mut body, version) = load(state, subscription_id).await?;
    if body["project"].as_str() != Some(project.id()) {
        return Err(ApiError::not_found(format!("订阅 {subscription_id}")));
    }
    body["enabled"] = json!(enabled);
    body["updatedAt"] = json!(now());
    state
        .store
        .update_document(SUBSCRIPTION_KIND, subscription_id, &body, Some(version))
        .await?;
    let action = if enabled { "subscription.enable" } else { "subscription.disable" };
    crate::observe::append_audit(
        state,
        action,
        "succeeded",
        if enabled { "启用数据订阅" } else { "停用数据订阅" },
        json!({"subscriptionId": subscription_id}),
        None,
    )
    .await?;
    Ok(util::ok(&body))
}

async fn enable_subscription(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(subscription_id): Path<String>,
) -> Result<Response, ApiError> {
    set_enabled(&state, &project, &subscription_id, true).await
}

async fn disable_subscription(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(subscription_id): Path<String>,
) -> Result<Response, ApiError> {
    set_enabled(&state, &project, &subscription_id, false).await
}

// ---------------------------------------------------------------------------
// JSON 样本 → 结构推断（控制台建订阅用，减少手动输入）
// ---------------------------------------------------------------------------

async fn infer_schema(
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let map = util::object(&body)?;
    util::unknown(map, &["sample", "name"])?;
    let sample = map
        .get("sample")
        .cloned()
        .ok_or_else(|| ApiError::validation("sample", "required", "必须提供 JSON 样本"))?;
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("inferred");
    let fields = infer_fields(&sample, 1)?;
    Ok(util::ok(&json!({
        "schema": {"name": name, "description": "", "fields": fields},
    })))
}

/// 从样本值推断字段声明。数组取第一个非空元素推断元素结构；
/// 对象递归展开；字符串按日期/URL 形态猜测窄类型。
fn infer_fields(sample: &Value, depth: usize) -> Result<Vec<Value>, ApiError> {
    if depth > MAX_DEPTH {
        return Err(ApiError::validation("sample", "tooDeep", "样本嵌套深度超限"));
    }
    let map = sample
        .as_object()
        .ok_or_else(|| ApiError::validation("sample", "invalid", "样本必须是 JSON 对象"))?;
    let mut fields = Vec::new();
    for (key, value) in map {
        // 数组取第一个非空元素推断 items 结构（元素为对象时递归展开）；
        // 对象递归展开子字段；两者都不把元素类型混进 types。
        let (types, properties, items) = match value {
            Value::Array(items) => {
                let inner = items.iter().find(|item| !item.is_null());
                let item_types = inner
                    .map(|item| infer_types(item, depth))
                    .unwrap_or_else(|| vec![json!("string")]);
                let item_properties = match inner {
                    Some(Value::Object(_)) => json!(infer_fields(inner.unwrap(), depth + 1)?),
                    _ => Value::Null,
                };
                (
                    vec![json!("array")],
                    Value::Null,
                    json!({"types": item_types, "properties": item_properties}),
                )
            }
            Value::Object(_) => (
                vec![json!("object")],
                json!(infer_fields(value, depth + 1)?),
                Value::Null,
            ),
            _ => (infer_types(value, depth), Value::Null, Value::Null),
        };
        fields.push(json!({
            "name": key,
            "description": "",
            "required": true,
            "types": types,
            "properties": properties,
            "items": items,
        }));
    }
    Ok(fields)
}

/// 标量类型推断；数组/对象的子结构由 `infer_fields` 组装。
fn infer_types(value: &Value, _depth: usize) -> Vec<Value> {
    match value {
        Value::Null => vec![json!("string")],
        Value::Bool(_) => vec![json!("boolean")],
        Value::Number(_) => vec![json!("number")],
        Value::String(text) => vec![json!(infer_string_type(text))],
        Value::Array(_) => vec![json!("array")],
        Value::Object(_) => vec![json!("object")],
    }
}

fn infer_string_type(text: &str) -> &'static str {
    if url::Url::parse(text).is_ok() {
        "url"
    } else if parse_date_like(text) {
        "date"
    } else {
        "string"
    }
}

fn parse_date_like(text: &str) -> bool {
    // 不引入完整日期解析依赖：识别常见 ISO-8601 / RFC-3339 形态即可。
    let bytes = text.as_bytes();
    bytes.len() >= 8
        && bytes
            .get(4)
            .is_some_and(|value| *value == b'-')
        && bytes
            .get(7)
            .is_some_and(|value| *value == b'-')
        && text.chars().take(4).all(|c| c.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// 内部工具
// ---------------------------------------------------------------------------

fn subscription_name(map: &serde_json::Map<String, Value>) -> Result<String, ApiError> {
    let name = util::non_empty(map, "name")?.trim().to_string();
    if name.chars().count() > NAME_LIMIT {
        return Err(ApiError::validation(
            "name",
            "tooLong",
            format!("订阅名最多 {NAME_LIMIT} 个字"),
        ));
    }
    Ok(name)
}

async fn ensure_unique(
    state: &AppState,
    project_id: &str,
    name: &str,
    keep: Option<&str>,
) -> Result<(), ApiError> {
    for doc in state.store.list_documents(SUBSCRIPTION_KIND).await? {
        if Some(doc.id.as_str()) == keep {
            continue;
        }
        if doc.body["project"].as_str() != Some(project_id) {
            continue;
        }
        let existing = doc.body["name"].as_str().unwrap_or_default();
        if existing.eq_ignore_ascii_case(name) {
            return Err(ApiError::conflict(format!("订阅「{name}」已存在")));
        }
    }
    Ok(())
}

async fn load(
    state: &AppState,
    subscription_id: &str,
) -> Result<(Value, i64), ApiError> {
    let doc = state
        .store
        .get_document(SUBSCRIPTION_KIND, subscription_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("订阅 {subscription_id}")))?;
    Ok((doc.body, doc.version))
}

async fn body(
    state: &AppState,
    subscription_id: &str,
) -> Result<(Value, i64), ApiError> {
    load(state, subscription_id).await
}

// ---------------------------------------------------------------------------
// 订阅处理引擎（识别→抽取→校验→格式化→投递）
//
// 独立于采集主链路：进程内 60s 轮询，按订阅游标增量取新内容，worker 池
// 并发抽取校验，投递失败只影响记录不影响游标（下轮从游标续扫）。
// ---------------------------------------------------------------------------

/// 单轮单订阅最多处理的条目数；超出的部分留给下一轮（游标只推进到已处理处）。
const ROUND_BATCH: usize = 50;
/// worker 池并发上限，可用 `MP_SUBSCRIBE_CONCURRENCY` 覆盖。
const DEFAULT_CONCURRENCY: usize = 8;
const RECORD_KIND: &str = "subscription_record";

/// 进程内启动订阅处理轮询；重复调用是空操作。由 `lib.rs` 随送达 sweeper 一起拉起。
pub async fn spawn_subscription_sweeper(state: Shared) {
    let _ = SUBSWEEPER.get_or_init(|| {
        tokio::spawn(subscription_loop(state));
    });
}

/// 60s 一轮的订阅处理循环；单轮失败只记日志，下一轮继续。
async fn subscription_loop(state: Shared) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        if state.in_maintenance() {
            continue;
        }
        if let Err(error) = subscription_round(state.clone()).await {
            tracing::warn!(detail = %error.message, "订阅处理轮询失败");
        }
    }
}

static SUBSWEEPER: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// 解析订阅目标为信源编号集合（带 `source/` 前缀与否都接受）。
async fn subscription_sources(state: &AppState, target: &Value) -> Vec<String> {
    let kind = target["kind"].as_str().unwrap_or_default();
    let ids: Vec<String> = target["ids"]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut sources = Vec::new();
    match kind {
        // 手动勾选：直接是信源编号
        "sources" => {
            for id in ids {
                sources.extend(delivery::source_forms(&id));
            }
        }
        // 计划：取它引用的策略 targets；策略：取自身 targets。
        // strategy 文档形如 {targets: [source/xxx, ...]}，plan 文档持有 strategy 字段。
        "plan" | "strategy" => {
            for id in &ids {
                sources.extend(resolve_config_targets(&state.config_dir, kind, id));
            }
        }
        _ => {}
    }
    sources.sort();
    sources.dedup();
    sources
}

/// 从配置目录解析计划/策略覆盖的信源集合。计划 → 策略 → targets 两跳；
/// 兼容旧格式（targets 直接写在计划里）。
fn resolve_config_targets(config_dir: &std::path::Path, kind: &str, id: &str) -> Vec<String> {
    let bare = id.trim_start_matches("strategy/").trim_start_matches("plan/");
    let entries = config::entries(config_dir, kind).unwrap_or_default();
    let Some(entry) = entries.into_iter().find(|entry| entry.slug == bare) else {
        return Vec::new();
    };
    let mut targets: Vec<String> = entry
        .doc
        .get("targets")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if kind == "plan" {
        if let Some(strategy_id) = entry.doc.get("strategy").and_then(Value::as_str) {
            let result = resolve_config_targets(config_dir, "strategy", strategy_id);
            if !result.is_empty() {
                return result;
            }
        }
    }
    targets
        .iter()
        .flat_map(|target| delivery::source_forms(target))
        .collect()
}

/// 策略 steps 里的抽取模型：订阅 target 为策略且订阅自身未声明
/// pipeline.extract.modelId 时，继承策略处理链中 llm-extract 步骤声明的模型，
/// 使「订阅策略」自动获得与该策略处理链一致的抽取配置。
fn strategy_extract_model(config_dir: &std::path::Path, target: &Value) -> Option<String> {
    if target["kind"].as_str() != Some("strategy") {
        return None;
    }
    let ids = target["ids"].as_array()?;
    let entries = config::entries(config_dir, "strategy").unwrap_or_default();
    for id in ids {
        let bare = id
            .as_str()
            .unwrap_or_default()
            .trim_start_matches("strategy/")
            .to_string();
        let Some(entry) = entries.iter().find(|entry| entry.slug == bare) else {
            continue;
        };
        let Some(steps) = entry.doc.get("steps").and_then(Value::as_array) else {
            continue;
        };
        for step in steps {
            if step.get("run").and_then(Value::as_str) == Some("builtin:llm-extract") {
                let model = step
                    .get("modelId")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        step.get("params")
                            .and_then(|params| params.get("modelId"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_string);
                if model.is_some() {
                    return model;
                }
            }
        }
    }
    None
}

/// 单轮处理：遍历启用订阅，逐个增量取新内容并走识别-投递链路。
/// 返回本轮有产出的订阅数。
async fn subscription_round(state: Shared) -> Result<usize, ApiError> {
    let docs = state.store.list_documents(SUBSCRIPTION_KIND).await?;
    let mut rounds = 0usize;
    for doc in docs {
        if !doc.body["enabled"].as_bool().unwrap_or(false) {
            continue;
        }
        let sources = subscription_sources(&state, &doc.body["target"]).await;
        if sources.is_empty() {
            continue;
        }
        // 游标：lastRunAt 起步；首轮从创建时间起，避免一次性吞下历史全量。
        let since = doc.body["lastRunAt"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| doc.body["createdAt"].as_str().unwrap_or("").to_string());
        let rows = new_rows(&state, &sources, &since, ROUND_BATCH).await?;
        if rows.is_empty() {
            continue;
        }
        let owner = doc.body["project"].as_str().unwrap_or_default().to_string();
        let names = content::source_names(&state).await.unwrap_or_default();
        // 抽取模型：订阅自身声明优先，否则 target 为策略时继承其 steps 里的配置。
        let model_id = doc.body["pipeline"]["extract"]["modelId"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| strategy_extract_model(&state.config_dir, &doc.body["target"]));
        let outcome =
            process_rows(state.clone(), &doc.body, &owner, &rows, &names, model_id).await?;
        let record_id = new_id("subrec");
        let record = json!({
            "id": record_id,
            "subscriptionId": doc.id,
            "subscriptionName": doc.body["name"],
            "project": owner,
            "status": outcome["status"],
            "processed": outcome["processed"],
            "succeeded": outcome["succeeded"],
            "partial": outcome["partial"],
            "results": outcome["results"],
            "createdAt": now(),
        });
        state
            .store
            .insert_document(RECORD_KIND, &record_id, &record)
            .await?;
        let mut next = doc.body.clone();
        // 游标推进到最后一条已处理内容的 createdAt：批量截断时下一轮从
        // 这里续扫，余量不丢；严格大于的增量查询保证不重复。
        let cursor = outcome["cursor"].as_str().unwrap_or_default().to_string();
        next["lastRunAt"] = Value::String(if cursor.is_empty() { now() } else { cursor });
        next["lastRecordId"] = Value::String(record_id);
        next["lastStatus"] = outcome["status"].clone();
        next["updatedAt"] = Value::String(now());
        state
            .store
            .update_document(SUBSCRIPTION_KIND, &doc.id, &next, Some(doc.version))
            .await?;
        crate::notifications::emit(
            &state,
            "subscription",
            if outcome["partial"].as_bool().unwrap_or(false) {
                "subscription.partial"
            } else {
                "subscription.delivered"
            },
            if outcome["partial"].as_bool().unwrap_or(false) {
                "warn"
            } else {
                "info"
            },
            format!("订阅投递：{}", doc.body["name"].as_str().unwrap_or("未命名")),
            format!(
                "处理 {} 条 · 成功 {} · 部分成功 {}",
                outcome["processed"].as_u64().unwrap_or(0),
                outcome["succeeded"].as_u64().unwrap_or(0),
                outcome["partial"].as_bool().unwrap_or(false)
            ),
            Some("delivery?tab=records"),
        )
        .await;
        rounds += 1;
    }
    Ok(rounds)
}

/// 增量游标查询：返回 (rid, createdAt) 升序，游标推进用 createdAt 精确落点。
async fn new_rows(
    state: &AppState,
    sources: &[String],
    since: &str,
    limit: usize,
) -> Result<Vec<(String, String)>, ApiError> {
    let filters: Vec<Value> = vec![
        json!({"in": ["sourceId", sources]}),
        json!({"gt": ["createdAt", since]}),
    ];
    let spec = StrataQuery {
        from: QueryFrom::Resources,
        r#where: serde_json::from_value::<Expr>(json!({"all": filters})).ok(),
        has_facets: Vec::new(),
        select: vec![
            SelectItem::Field("rid".into()),
            SelectItem::Field("createdAt".into()),
        ],
        expand: Vec::new(),
        search: None,
        as_of: None,
        order_by: vec![OrderBy {
            field: "createdAt".into(),
            descending: false,
        }],
        limit: Some(limit as u32),
        cursor: None,
        include_tombstoned: false,
    };
    let page = state
        .services
        .strata()
        .query(spec)
        .await
        .map_err(ApiError::from)?;
    Ok(page
        .rows
        .iter()
        .filter_map(|row| {
            let rid = row["rid"].as_str()?.to_string();
            let created = row["createdAt"].as_str()?.to_string();
            Some((rid, created))
        })
        .collect())
}

/// 并发处理一批新内容：worker 池由信号量圈定并发度（背压点），
/// 超出单轮批量的内容留给下一轮（游标只推进到已处理处，续扫不丢不重）。
async fn process_rows(
    state: Shared,
    sub: &Value,
    owner: &str,
    rows: &[(String, String)],
    names: &BTreeMap<String, String>,
    model_id: Option<String>,
) -> Result<Value, ApiError> {
    let concurrency = std::env::var("MP_SUBSCRIBE_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_CONCURRENCY);
    let permits = Arc::new(Semaphore::new(concurrency));
    let mut tasks = tokio::task::JoinSet::new();
    for (rid, created) in rows {
        let Ok(_permit) = permits.clone().acquire_owned().await else {
            break;
        };
        let state = state.clone();
        let sub = sub.clone();
        let owner = owner.to_string();
        let names = names.clone();
        let rid = rid.clone();
        let created = created.clone();
        let model_id = model_id.clone();
        tasks.spawn(async move {
            let outcome = process_one(&state, &sub, &owner, &rid, &names, model_id).await;
            (rid, created, outcome)
        });
    }
    let mut results = Vec::new();
    let mut succeeded = 0usize;
    let mut partial = false;
    let mut cursor = String::new();
    while let Some(joined) = tasks.join_next().await {
        let (rid, created, outcome) = joined.map_err(|error| ApiError::internal(error.to_string()))?;
        cursor = created;
        let status = outcome["status"].as_str().unwrap_or("failed");
        if status == "delivered" {
            succeeded += 1;
        }
        if status != "delivered" {
            partial = true;
        }
        let _ = rid;
        results.push(outcome);
    }
    if rows.is_empty() {
        partial = false;
    }
    let processed = results.len();
    Ok(json!({
        "status": if partial { "partiallySucceeded" } else { "succeeded" },
        "processed": processed,
        "succeeded": succeeded,
        "partial": partial,
        "results": results,
        "cursor": cursor,
    }))
}

/// 单条内容的识别-校验-格式化-投递。任一环节失败都记入结果而非中断本轮。
/// `model_id` 已在轮次层解析（订阅声明优先，target 为策略时继承其 steps）。
async fn process_one(
    state: &AppState,
    sub: &Value,
    owner: &str,
    rid: &str,
    names: &BTreeMap<String, String>,
    model_id: Option<String>,
) -> Value {
    let fail = |status: &str, detail: String| {
        json!({"contentId": rid, "status": status, "detail": detail})
    };
    let snapshot = match content::delivery_snapshot_full(state, rid, owner, names).await {
        Ok(snapshot) => snapshot,
        Err(error) => return fail("failed", error.message),
    };
    let schemas = sub["schemas"].as_array().cloned().unwrap_or_default();
    let mut records = Vec::new();
    for schema in &schemas {
        let schema_name = schema["name"].as_str().unwrap_or("record").to_string();
        let candidate = match &model_id {
            Some(id) => match llm_extract(state, id, schema, &snapshot).await {
                Ok(value) => value,
                Err(error) => {
                    records.push(json!({"schema": schema_name, "status": "failed",
                                        "errors": [error.message]}));
                    continue;
                }
            },
            // 未配置模型：直接从结构化数据（struct）透传，仍走校验。
            None => snapshot["struct"].clone(),
        };
        let mut errors = Vec::new();
        let mut data = serde_json::Map::new();
        if let Some(map) = candidate.as_object() {
            for key in map.keys() {
                if let Some(value) = map.get(key) {
                    data.insert(key.clone(), value.clone());
                }
            }
        }
        let fields = schema["fields"].as_array().cloned().unwrap_or_default();
        check_object(&fields, &candidate, &mut data, &mut errors);
        let status = if errors.is_empty() {
            "ok"
        } else if data.is_empty() {
            "failed"
        } else {
            "partial"
        };
        records.push(json!({"schema": schema_name, "status": status,
                            "data": data, "errors": errors}));
    }
    let usable = records
        .iter()
        .any(|record| record["status"].as_str() != Some("failed"));
    if !usable {
        let detail = records
            .iter()
            .filter_map(|record| record["errors"].as_array())
            .flatten()
            .filter_map(Value::as_str)
            .next()
            .unwrap_or("所有结构抽取均失败")
            .to_string();
        return fail("failed", detail);
    }
    let payload = json!({
        "subscriptionId": sub["id"],
        "subscriptionName": sub["name"],
        "contentId": snapshot["contentId"],
        "sourceId": snapshot["sourceId"],
        "sourceName": snapshot["sourceName"],
        "sourceUrl": snapshot["url"],
        "title": snapshot["title"],
        "deliveredAt": now(),
        "records": records,
    });
    let results = deliver_payload(state, sub, &payload).await;
    let failed = results
        .iter()
        .any(|result| result["status"].as_str() == Some("failed"));
    json!({"contentId": rid, "status": if failed { "partial" } else { "delivered" },
           "records": payload["records"], "delivery": results})
}

// ---------------------------------------------------------------------------
// P3：schema 驱动的 LLM 抽取
// ---------------------------------------------------------------------------

/// 用订阅声明的结构驱动模型抽取：字段说明即提示词，模型输出 JSON 后解析。
async fn llm_extract(
    state: &AppState,
    model_id: &str,
    schema: &Value,
    snapshot: &Value,
) -> Result<Value, ApiError> {
    let doc = state
        .store
        .get_document("model", model_id)
        .await?
        .ok_or_else(|| ApiError::validation("pipeline.extract.modelId", "notFound", "模型不存在"))?;
    if !doc.body["enabled"].as_bool().unwrap_or(false) {
        return Err(ApiError::conflict(format!("模型 {model_id} 已停用")));
    }
    let spec = crate::models::model_spec(&doc.body)?;
    let prompt = extraction_prompt(schema, snapshot);
    let text = workflow::complete_model(&spec, &prompt, &state.services.proxy_setting())
        .await
        .map_err(|error| ApiError::dependency(error.to_string()))?;
    Ok(parse_json_reply(&text))
}

/// 组装抽取提示词：结构声明（含字段说明/必填/类型/嵌套）+ 内容材料。
/// 明确给出输出 JSON 的键名骨架——字段名就是 JSON 的键，避免模型输出裸数组
/// 或换名对象导致校验后取不到数据。
fn extraction_prompt(schema: &Value, snapshot: &Value) -> String {
    let fields = serde_json::to_string_pretty(&schema["fields"]).unwrap_or_default();
    let material = json!({
        "title": snapshot["title"],
        "summary": snapshot["summary"],
        "url": snapshot["url"],
        "text": snapshot["text"],
        "struct": snapshot["struct"],
    });
    // 字段名骨架：让模型看到「键名必须与字段名一致」的目标形状。
    let skeleton: Vec<Value> = schema["fields"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|field| {
            let name = field["name"].as_str().unwrap_or("field").to_string();
            json!({ "name": name, "值": "<按类型与说明填充>" })
        })
        .collect();
    format!(
        "你是数据抽取引擎。从下面的内容材料中抽取符合目标结构的 JSON 对象。\n\
         规则：\n\
         1. 只输出一个 JSON 对象，不要任何解释、markdown 围栏或代码块；\n\
         2. JSON 的键名必须与目标结构的字段名完全一致（见下方骨架），不得换名或省略层级；\n\
         3. 字段说明描述了每个字段的业务含义，抽取时严格遵守；\n\
         4. required 字段在材料中确实无法获得时，才允许省略并尽量说明；\n\
         5. types 是候选类型，按材料中的实际形态匹配；enum 字段只能取列出的候选值；\n\
         6. 无法判断的信息宁缺毋滥，不要编造。\n\n\
         目标结构（{name}）字段骨架：\n{skeleton}\n\n\
         目标结构完整声明（含每个字段的说明、必填与类型）：\n{fields}\n\n\
         内容材料：\n{material}",
        name = schema["name"].as_str().unwrap_or("record"),
        skeleton = serde_json::to_string_pretty(&skeleton).unwrap_or_default(),
        fields = fields,
        material = material
    )
}

/// 从模型回复中解析 JSON：剥代码围栏，取首个 `{` 到末个 `}`。
fn parse_json_reply(text: &str) -> Value {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    let body = body.strip_suffix("```").unwrap_or(body).trim();
    let start = body.find('{').unwrap_or(0);
    let end = body.rfind('}').map(|index| index + 1).unwrap_or(body.len());
    serde_json::from_str(&body[start..end]).unwrap_or_else(|_| json!({}))
}

// ---------------------------------------------------------------------------
// 结构校验（按声明递归校验抽取结果；多类型 any-of）
// ---------------------------------------------------------------------------

/// 逐字段校验候选对象；`data` 里只保留通过校验的字段，错误累计到 `errors`。
fn check_object(
    fields: &[Value],
    candidate: &Value,
    data: &mut serde_json::Map<String, Value>,
    errors: &mut Vec<String>,
) {
    for field in fields {
        let Some(name) = field["name"].as_str() else {
            continue;
        };
        let value = &candidate[name];
        let required = field["required"].as_bool().unwrap_or(false);
        if value.is_null() || candidate.get(name).is_none() {
            if required {
                errors.push(format!("缺少必填字段 {name}"));
            }
            continue;
        }
        let mut field_errors = Vec::new();
        if value_matches(value, field, name, &mut field_errors) {
            data.insert(name.to_string(), value.clone());
        } else {
            errors.extend(field_errors);
        }
    }
}

/// 任意一种声明类型匹配即通过；object/array 递归校验子结构。
fn value_matches(value: &Value, field: &Value, at: &str, errors: &mut Vec<String>) -> bool {
    let types = field["types"].as_array().cloned().unwrap_or_default();
    if types.is_empty() {
        return true;
    }
    for declared in &types {
        let Some(kind) = declared.as_str() else {
            continue;
        };
        let ok = match kind {
            "string" => value.is_string(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "date" => value.as_str().is_some_and(parse_date_like),
            "url" => value
                .as_str()
                .is_some_and(|text| url::Url::parse(text).is_ok()),
            "enum" => {
                let options = field["enum"].as_array();
                value.as_str().is_some_and(|text| {
                    options.is_some_and(|options| {
                        options.iter().any(|option| option.as_str() == Some(text))
                    })
                })
            }
            "array" => value.is_array() && array_items_ok(value, field, at, errors),
            "object" => value.is_object() && object_props_ok(value, field, at, errors),
            _ => false,
        };
        if ok {
            return true;
        }
    }
    errors.push(format!(
        "字段 {at} 类型不匹配：期望 {types:?}，实际 {}",
        type_of(value)
    ));
    false
}

fn array_items_ok(value: &Value, field: &Value, at: &str, errors: &mut Vec<String>) -> bool {
    let Some(items) = field["items"].as_object() else {
        return true;
    };
    let element = json!(items);
    for (index, item) in value
        .as_array()
        .map(|items| items.as_slice())
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let mut child = Vec::new();
        if !value_matches(item, &element, &format!("{at}[{index}]"), &mut child) {
            errors.extend(child);
            return false;
        }
    }
    true
}

fn object_props_ok(value: &Value, field: &Value, at: &str, errors: &mut Vec<String>) -> bool {
    let Some(properties) = field["properties"].as_array() else {
        return true;
    };
    let mut ok = true;
    for property in properties {
        let name = property["name"].as_str().unwrap_or_default().to_string();
        let child_value = &value[&name];
        let required = property["required"].as_bool().unwrap_or(false);
        if child_value.is_null() {
            if required {
                errors.push(format!("缺少必填子字段 {at}.{name}"));
                ok = false;
            }
            continue;
        }
        let mut child = Vec::new();
        if !value_matches(child_value, property, &format!("{at}.{name}"), &mut child) {
            errors.extend(child);
            ok = false;
        }
    }
    ok
}

fn type_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// ---------------------------------------------------------------------------
// 格式化与投递通道（P4）
// ---------------------------------------------------------------------------

/// 按订阅声明的格式渲染载荷，返回 (content-type, 正文)。
fn format_payload(format: &str, payload: &Value) -> (String, String) {
    match format {
        "yaml" => (
            "application/yaml".into(),
            serde_yaml::to_string(payload).unwrap_or_else(|_| payload.to_string()),
        ),
        "md" => (
            "text/markdown".into(),
            format_markdown(payload),
        ),
        "text" => (
            "text/plain".into(),
            format_text(payload),
        ),
        "csv" => (
            "text/csv".into(),
            format_csv(payload),
        ),
        // json 缺省
        _ => (
            "application/json".into(),
            serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string()),
        ),
    }
}

fn format_markdown(payload: &Value) -> String {
    let mut out = format!(
        "# {}\n\n- 来源：{} ({})\n- 链接：{}\n- 时间：{}\n",
        payload["title"].as_str().unwrap_or("未命名"),
        payload["sourceName"].as_str().unwrap_or(""),
        payload["sourceId"].as_str().unwrap_or(""),
        payload["sourceUrl"].as_str().unwrap_or(""),
        payload["deliveredAt"].as_str().unwrap_or(""),
    );
    for record in payload["records"].as_array().map(|items| items.as_slice()).unwrap_or(&[]) {
        out.push_str(&format!(
            "\n## {}（{}）\n\n",
            record["schema"].as_str().unwrap_or("record"),
            record["status"].as_str().unwrap_or("ok"),
        ));
        if let Some(data) = record["data"].as_object() {
            for (key, value) in data {
                out.push_str(&format!("- **{key}**: {value}\n"));
            }
        }
        for error in record["errors"].as_array().map(|items| items.as_slice()).unwrap_or(&[]) {
            out.push_str(&format!("- ⚠ {error}\n"));
        }
    }
    out
}

fn format_text(payload: &Value) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} | {} | {}\n",
        payload["title"].as_str().unwrap_or(""),
        payload["sourceName"].as_str().unwrap_or(""),
        payload["sourceUrl"].as_str().unwrap_or(""),
    ));
    for record in payload["records"].as_array().map(|items| items.as_slice()).unwrap_or(&[]) {
        if let Some(data) = record["data"].as_object() {
            for (key, value) in data {
                out.push_str(&format!("{key}={value}\n"));
            }
        }
    }
    out
}

/// 简单 CSV：取各记录顶层标量字段的并集作表头。
fn format_csv(payload: &Value) -> String {
    let records = payload["records"].as_array().cloned().unwrap_or_default();
    let mut header: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    for record in &records {
        let mut row = Vec::new();
        if let Some(data) = record["data"].as_object() {
            for (key, value) in data {
                if !header.contains(key) {
                    header.push(key.clone());
                }
                let cell = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                row.push(cell);
            }
        }
        rows.push(row);
    }
    let escape = |cell: &String| format!("\"{}\"", cell.replace('"', "\"\""));
    let mut out = header
        .iter()
        .map(|column| escape(column))
        .collect::<Vec<_>>()
        .join(",");
    out.push('\n');
    for row in rows {
        out.push_str(
            &row.iter()
                .map(|cell| escape(cell))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push('\n');
    }
    out
}

/// 逐通道投递：webhook/http-api 走出站 HTTP；file 写盘；cli 拉子进程。
/// 单通道失败只记入结果，不影响其他通道与游标推进。
async fn deliver_payload(state: &AppState, sub: &Value, payload: &Value) -> Vec<Value> {
    let (content_type, body) = format_payload(
        sub["delivery"]["format"].as_str().unwrap_or("json"),
        payload,
    );
    let mut results = Vec::new();
    for channel in sub["delivery"]["channels"].as_array().cloned().unwrap_or_default() {
        let kind = channel["kind"].as_str().unwrap_or_default().to_string();
        let started = std::time::Instant::now();
        let outcome = deliver_channel(state, &kind, &channel, payload, &content_type, &body).await;
        let (status, detail) = match outcome {
            Ok(detail) => ("succeeded", detail),
            Err(error) => ("failed", error.message),
        };
        results.push(json!({
            "channel": kind,
            "status": status,
            "latencyMs": started.elapsed().as_millis() as u64,
            "detail": detail,
        }));
    }
    results
}

async fn deliver_channel(
    state: &AppState,
    kind: &str,
    channel: &Value,
    payload: &Value,
    content_type: &str,
    body: &str,
) -> Result<String, ApiError> {
    match kind {
        "webhook" | "http-api" => {
            let url = channel["url"].as_str().unwrap_or_default();
            if url.is_empty() {
                return Err(ApiError::validation("channels[].url", "missing", "HTTP 通道必须给出 url"));
            }
            let mut headers = vec![("content-type".to_string(), content_type.to_string())];
            if let Some(name) = channel["tokenRef"].as_str().map(str::trim).filter(|value| !value.is_empty())
                && let Ok(token) = std::env::var(name)
            {
                headers.push(("authorization".to_string(), format!("Bearer {token}")));
            }
            let reply = workflow::http_request(
                "POST",
                url,
                &headers,
                Some(body.to_string()),
                Duration::from_secs(20),
                &state.services.proxy_setting(),
            )
            .await
            .map_err(|error| ApiError::dependency(error.to_string()))?;
            let status = reply.status;
            reply
                .ok("订阅投递端点")
                .map_err(|error| ApiError::dependency(error.to_string()))?;
            Ok(format!("POST {url} → {status}"))
        }
        "file" => {
            let path = channel["path"].as_str().unwrap_or_default();
            if path.is_empty() {
                return Err(ApiError::validation("channels[].path", "missing", "文件通道必须给出 path"));
            }
            tokio::fs::create_dir_all(path)
                .await
                .map_err(|error| ApiError::dependency(error.to_string()))?;
            let stamp = now().replace([':', ' '], "-");
            let extension = match content_type {
                "application/yaml" => "yaml",
                "text/markdown" => "md",
                "text/plain" => "txt",
                "text/csv" => "csv",
                _ => "json",
            };
            let file = format!("{}/{}_{}.{}", path, payload["subscriptionId"].as_str().unwrap_or("sub"), stamp, extension);
            tokio::fs::write(&file, body)
                .await
                .map_err(|error| ApiError::dependency(error.to_string()))?;
            Ok(format!("写入 {file}"))
        }
        "cli" => {
            let command = channel["command"].as_array().cloned().unwrap_or_default();
            let args: Vec<String> = command
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            let (program, arguments) = args.split_first().ok_or_else(|| {
                ApiError::validation("channels[].command", "missing", "CLI 通道必须给出命令数组")
            })?;
            use tokio::io::AsyncWriteExt;
            let mut child = tokio::process::Command::new(program)
                .args(arguments)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .map_err(|error| ApiError::dependency(error.to_string()))?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(body.as_bytes()).await;
                let _ = stdin.shutdown().await;
            }
            let output = child
                .wait_with_output()
                .await
                .map_err(|error| ApiError::dependency(error.to_string()))?;
            if output.status.success() {
                Ok(format!("CLI {} 退出码 0", program))
            } else {
                Err(ApiError::dependency(format!(
                    "CLI {} 退出码 {:?}",
                    program,
                    output.status.code()
                )))
            }
        }
        other => Err(ApiError::validation(
            "channels[].kind",
            "unknownKind",
            format!("未知投递通道: {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------------
    // 结构推断：嵌套对象 / 对象数组 / URL / 日期形态识别
    // ------------------------------------------------------------------

    #[test]
    fn infer_schema_handles_nesting() {
        let sample = json!({
            "title": "Attention Is All You Need",
            "link": "https://arxiv.org/abs/1706.03762",
            "published": "2026-11-30",
            "authors": ["A. Author", "B. Author"],
            "meta": {"venue": "NeurIPS", "scores": [1, 2]}
        });
        let fields = infer_fields(&sample, 1).unwrap();
        let by_name = |name: &str| {
            fields
                .iter()
                .find(|field| field["name"] == json!(name))
                .unwrap()
                .clone()
        };
        // 字符串按形态猜窄类型
        assert_eq!(by_name("link")["types"], json!(["url"]));
        assert_eq!(by_name("published")["types"], json!(["date"]));
        assert_eq!(by_name("title")["types"], json!(["string"]));
        // 数组：types 只含 array，items 是元素声明
        let authors = by_name("authors");
        assert_eq!(authors["types"], json!(["array"]));
        assert_eq!(authors["items"]["types"], json!(["string"]));
        // 嵌套对象：递归展开 properties
        let meta = by_name("meta");
        assert_eq!(meta["types"], json!(["object"]));
        let properties = meta["properties"].as_array().unwrap();
        assert_eq!(properties.len(), 2);
        let scores = properties
            .iter()
            .find(|field| field["name"] == json!("scores"))
            .unwrap();
        assert_eq!(scores["types"], json!(["array"]));
        assert_eq!(scores["items"]["types"], json!(["number"]));
    }

    // ------------------------------------------------------------------
    // 结构校验：必填 / 多类型 / enum / 嵌套
    // ------------------------------------------------------------------

    fn field(name: &str, value: Value) -> Value {
        let mut spec = json!({"name": name, "types": ["string"], "required": true});
        if !value.is_null() {
            for (key, item) in value.as_object().unwrap() {
                spec[key] = item.clone();
            }
        }
        spec
    }

    #[test]
    fn check_object_enforces_required_and_types() {
        let fields = vec![
            field("title", json!({})),
            field(
                "venue",
                json!({"required": false, "types": ["enum"], "enum": ["NeurIPS", "ICML"]}),
            ),
        ];
        // 缺必填 → 报错；enum 候选命中 → 通过
        let mut data = serde_json::Map::new();
        let mut errors = Vec::new();
        check_object(&fields, &json!({"venue": "NeurIPS"}), &mut data, &mut errors);
        assert_eq!(errors, vec!["缺少必填字段 title".to_string()]);
        assert_eq!(data["venue"], json!("NeurIPS"));
        // enum 候选之外 → 类型不匹配
        let mut errors = Vec::new();
        let mut data = serde_json::Map::new();
        check_object(&fields, &json!({"title": "t", "venue": "ICLR"}), &mut data, &mut errors);
        assert!(errors[0].contains("venue 类型不匹配"));
        assert!(data.get("venue").is_none());
    }

    #[test]
    fn check_object_validates_nesting() {
        let fields = vec![field(
            "links",
            json!({
                "types": ["array"],
                "items": {"types": ["url"]}
            }),
        )];
        let mut errors = Vec::new();
        let mut data = serde_json::Map::new();
        check_object(
            &fields,
            &json!({"links": ["https://a.dev", "not-a-url"]}),
            &mut data,
            &mut errors,
        );
        assert!(errors[0].contains("links[1]"));
        // 合法嵌套整体通过
        let mut errors = Vec::new();
        let mut data = serde_json::Map::new();
        check_object(&fields, &json!({"links": ["https://a.dev"]}), &mut data, &mut errors);
        assert!(errors.is_empty());
        assert_eq!(data["links"], json!(["https://a.dev"]));
    }

    // ------------------------------------------------------------------
    // LLM 回复解析：围栏与前后噪声
    // ------------------------------------------------------------------

    #[test]
    fn parse_json_reply_tolerates_noise() {
        assert_eq!(parse_json_reply("```json\n{\"a\": 1}\n```"), json!({"a": 1}));
        assert_eq!(parse_json_reply("结果如下：{\"a\": {\"b\": 2}} 完毕"), json!({"a": {"b": 2}}));
        assert_eq!(parse_json_reply("no json at all"), json!({}));
    }

    // ------------------------------------------------------------------
    // 格式化：五种投递格式
    // ------------------------------------------------------------------

    fn sample_payload() -> Value {
        json!({
            "subscriptionId": "sub_x",
            "title": "测试标题",
            "sourceUrl": "https://example.com",
            "deliveredAt": "2026-12-04T00:00:00Z",
            "records": [
                {"schema": "paper", "status": "ok", "data": {"title": "t", "year": 2017},
                 "errors": []},
                {"schema": "paper", "status": "partial", "data": {"title": "t2"},
                 "errors": ["缺少必填字段 year"]}
            ]
        })
    }

    #[test]
    fn format_payload_covers_all_channels() {
        let payload = sample_payload();
        let (json_type, json_body) = format_payload("json", &payload);
        assert_eq!(json_type, "application/json");
        assert!(json_body.contains("\"year\": 2017"));
        let (yaml_type, yaml_body) = format_payload("yaml", &payload);
        assert_eq!(yaml_type, "application/yaml");
        assert!(yaml_body.contains("title: t"));
        let (csv_type, csv_body) = format_payload("csv", &payload);
        assert_eq!(csv_type, "text/csv");
        assert!(csv_body.contains("title,year") || csv_body.contains("\"title\",\"year\""));
        let (md_type, md_body) = format_payload("md", &payload);
        assert_eq!(md_type, "text/markdown");
        assert!(md_body.contains("## paper"));
        assert!(md_body.contains("缺少必填字段 year"));
        let (text_type, text_body) = format_payload("text", &payload);
        assert_eq!(text_type, "text/plain");
        assert!(text_body.contains("year=2017"));
    }

    // ------------------------------------------------------------------
    // 策略/计划目标解析：临时配置目录 + strategy targets 两跳
    // ------------------------------------------------------------------

    #[test]
    fn resolve_config_targets_walks_plan_to_strategy() {
        let dir = tempfile::tempdir().unwrap();
        let strategy_dir = dir.path().join("strategies");
        let plan_dir = dir.path().join("plans");
        std::fs::create_dir_all(&strategy_dir).unwrap();
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(
            strategy_dir.join("video-watch.yaml"),
            "id: strategy/video-watch\nkind: strategy\ntargets:\n  - source/video-a\n  - source/video-b\n",
        )
        .unwrap();
        std::fs::write(
            plan_dir.join("watch-plan.yaml"),
            "id: plan/watch-plan\nkind: plan\nstrategy: strategy/video-watch\n",
        )
        .unwrap();
        // 直接走 resolve_config_targets 的两跳逻辑；source_forms 同时给出
        // 裸名与 source/ 前缀两种形式，增量查询按 in 匹配两种写法都认。
        // 顺序不定（后续订阅源会统一排序），按集合断言。
        let mut targets = resolve_config_targets(dir.path(), "plan", "watch-plan");
        targets.sort();
        assert_eq!(
            targets,
            vec!["source/video-a", "source/video-b", "video-a", "video-b"]
        );
    }

    #[test]
    fn strategy_extract_model_reads_steps() {
        let dir = tempfile::tempdir().unwrap();
        let strategy_dir = dir.path().join("strategies");
        std::fs::create_dir_all(&strategy_dir).unwrap();
        std::fs::write(
            strategy_dir.join("video-watch.yaml"),
            "id: strategy/video-watch\nkind: strategy\ntargets:\n  - source/video-a\nsteps:\n  - run: builtin:raw-classify\n    params: {extract: mp4-links}\n  - run: builtin:llm-extract\n    modelId: model/claude\n",
        )
        .unwrap();
        // target 为策略：继承 steps 里 llm-extract 的模型
        let target = json!({"kind": "strategy", "ids": ["strategy/video-watch"]});
        assert_eq!(
            strategy_extract_model(dir.path(), &target),
            Some("model/claude".to_string())
        );
        // 非 strategy 目标：不继承
        let sources = json!({"kind": "sources", "ids": ["source/video-a"]});
        assert_eq!(strategy_extract_model(dir.path(), &sources), None);
    }
}
