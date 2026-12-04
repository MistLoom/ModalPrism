//! 内容领域资源：列表、正文、版本、血缘、关系、删除与快照。

use std::collections::BTreeMap;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use strata_model::{
    ApplyOpts, AsOf, Body, ChangeSet, EdgeDir, Expr, FacetKind, FacetRef, FacetSelector,
    LineageDir, LineageInput, Op, OrderBy, Producer, Query as StrataQuery, QueryFrom, Rid, Search,
    SelectItem, Target, VersionSel,
};

use crate::error::ApiError;
use crate::operations::accepted;
use crate::util::{self, cursor, page_total};
use crate::{AppState, Shared, new_id};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/content/items", get(list_items))
        .route(
            "/content/items/{contentId}",
            get(get_item).patch(patch_item).delete(delete_item),
        )
        .route("/content/items/{contentId}/body", get(get_body))
        .route("/content/items/{contentId}/facets", get(list_facets))
        .route(
            "/content/items/{contentId}/facets/{kind}",
            get(get_facet_kind),
        )
        .route(
            "/content/items/{contentId}/facets/{kind}/{variant}",
            get(get_facet_variant),
        )
        // 二进制流另起一段路径：静态段与 `{variant}` 同层注册会互相遮挡。
        .route(
            "/content/items/{contentId}/blobs/{kind}",
            get(get_blob_kind),
        )
        .route(
            "/content/items/{contentId}/blobs/{kind}/{variant}",
            get(get_blob_variant),
        )
        .route("/content/items/{contentId}/versions", get(list_versions))
        .route("/content/items/{contentId}/lineage", get(get_lineage))
        .route("/content/items/{contentId}/relations", get(list_relations))
        .route("/content/items/batch", post(batch_items))
        .route("/content/items/purge", post(purge_items))
        .route("/content/snapshots", get(list_snapshots))
        .route("/content/replays", post(create_replay))
        // 阶段 09：已保存原文的重新识别。加工任务，不是采集任务。
        .route("/content/process", post(create_process))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    #[serde(default)]
    limit: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    offset: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    source_id: Option<String>,
    /// 信源类型（feed/search/web/api/push/custom）；缺省或 `all` 不按类型过滤。
    #[serde(default, rename = "sourceType")]
    source_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    /// `all` 取消项目隔离过滤（管理与迁移用）。
    #[serde(default)]
    scope: Option<String>,
    /// RFC3339。只返回 `createdAt` 严格晚于该时刻的条目。
    #[serde(default)]
    since: Option<String>,
    /// 是否返回精确总数。缺省不算，需要时分页只按 `nextCursor` 判断还有没有下一页。
    ///
    /// 精确总数要扫全部 facet 去重，几十万条时单次要十几秒。列表页用它只为显示
    /// 「共 N 条」，而那个数字对翻页没有作用——按游标翻到底即可。
    #[serde(default)]
    with_total: Option<bool>,
}

fn parse_since(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() || strata_model::Timestamp::parse(raw).is_err() {
        return Err(ApiError::validation("since", "format", "必须是 RFC3339"));
    }
    Ok(Some(raw.to_string()))
}

/// 筛选条件的公共构造：列表窗口与计数查询必须共享同一语义。
/// `allowed_sources` 为 Some 时按项目可见信源集合过滤（内容项目归属由其信源派生）。
fn content_where(
    source_id: Option<&str>,
    status: Option<&str>,
    allowed_sources: Option<&[String]>,
    since: Option<&str>,
) -> Option<Expr> {
    let mut predicates = Vec::new();
    if let Some(source) = source_id {
        predicates.push(json!({"eq": ["sourceId", source]}));
    }
    if let Some(status) = status {
        predicates.push(json!({"eq": ["tombstone", status == "tombstoned"]}));
    }
    if let Some(sources) = allowed_sources {
        predicates.push(json!({"in": ["sourceId", sources]}));
    }
    if let Some(since) = since {
        predicates.push(json!({"gt": ["createdAt", since]}));
    }
    let mut map = serde_json::Map::new();
    if predicates.len() == 1 {
        if let Value::Object(predicate) = &predicates[0] {
            map = predicate.clone();
        }
    } else if predicates.len() > 1 {
        map.insert("all".into(), Value::Array(predicates));
    }
    if map.is_empty() {
        None
    } else {
        serde_json::from_value(Value::Object(map)).ok()
    }
}

/// 列表投影用的具名结构变体：承载标题与摘要，必须逐个取。
/// 顺序即优先序：同一份内容有多种结构时，取靠前的一种作为主类型。
const NAMED_STRUCT_VARIANTS: &[&str] =
    &["article", "hotlist", "item", "discovery", "page", "jsonld"];

/// 内容面的种类：判断「这条资源是不是内容」与类型徽标都以此为准。
const CONTENT_KINDS: &[FacetKind] = &[
    FacetKind::Raw,
    FacetKind::Html,
    FacetKind::Xml,
    FacetKind::Md,
    FacetKind::Text,
    FacetKind::Json,
    FacetKind::Yaml,
    FacetKind::Struct,
    FacetKind::Image,
    FacetKind::Audio,
    FacetKind::Video,
    FacetKind::File,
];

/// 内部面：描述加工过程，不作为内容存在的依据，也不进类型徽标。
const INTERNAL_FACETS: &[&str] = &["detect", "regions", "links", "embedding"];

fn variant_name(variant: &str) -> &'static str {
    match variant {
        "article" => "article",
        "hotlist" => "hotlist",
        "item" => "item",
        "page" => "page",
        "jsonld" => "jsonld",
        _ => "discovery",
    }
}

/// 内容列表与详情共用的投影：字段 + 具名结构变体 + 每种内容面的存在性。
fn content_select() -> Vec<SelectItem> {
    let mut select = vec![
        SelectItem::Field("rid".into()),
        SelectItem::Field("seq".into()),
        SelectItem::Field("tombstone".into()),
        SelectItem::Field("labels".into()),
        SelectItem::Field("sourceId".into()),
        SelectItem::Field("createdAt".into()),
    ];
    for variant in NAMED_STRUCT_VARIANTS {
        select.push(SelectItem::Facet(FacetSelector {
            kind: FacetKind::Struct,
            variant: Some((*variant).to_string()),
            fields: Vec::new(),
        }));
    }
    // `variant: None` 投影该种类的任意变体（键为种类名），用来表达「有哪些类数据」。
    for kind in CONTENT_KINDS {
        select.push(SelectItem::Facet(FacetSelector {
            kind: kind.clone(),
            variant: None,
            fields: Vec::new(),
        }));
    }
    select
}

/// 行上的内容面：`kind` 或 `kind:variant`，已剔除内部面。
fn content_facets(row: &Value) -> Vec<String> {
    let Some(map) = row.as_object() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in map.keys() {
        let (kind, variant) = match key.split_once(':') {
            Some((kind, variant)) => (kind, Some(variant)),
            None => (key.as_str(), None),
        };
        if !CONTENT_KINDS.iter().any(|item| item.as_str() == kind) {
            continue;
        }
        if variant.is_some_and(|item| INTERNAL_FACETS.contains(&item)) {
            continue;
        }
        out.push(key.clone());
    }
    out.sort();
    out
}

/// 一行投影是否算「有已保存原文」。
///
/// 与 `has_content` 的区别：不要求具名结构面。只存了原始面（raw/html/text 等）
/// 的行也算——重新识别的对象正是「已保存原文、尚未识别成内容」的资源。
fn has_saved_raw(row: &Value) -> bool {
    !content_facets(row).is_empty()
}

/// 一行投影是否算「一条内容」。
///
/// 判据是「有正文面」：`md` 或 `text`，或只有原文面（`raw`）。
/// `md`/`text` 表示详情页已取回并抽出正文；只有 `raw` 表示原文已落地、
/// 尚未识别——它同样是使用方可查询的数据资产，停用信源后尤其不能
/// 从列表里消失，否则「停用保留原文」在查询侧无从验证。
///
/// 为什么不能只要求「有结构面」：详情页跟进会先写一条只有 `struct:discovery`
/// 的资源（标题、摘要、链接都在，但没有正文），正文要等跟进任务跑完才写入。
/// 只看结构面会让这条中间态通过，使用方读到「有标题、无正文」的条目，
/// 落库时因缺正文被拒——表现是「采集侧明明有内容，使用方一条都进不来」。
fn has_content(row: &Value) -> bool {
    let facets = content_facets(row);
    let ok = facets.iter().any(|item| {
        item == "md"
            || item.starts_with("md:")
            || item == "text"
            || item.starts_with("text:")
            || item == "raw"
            || item.starts_with("raw:")
    });
    if !ok {
        // 判据一旦判错，表现是「采集侧有内容、使用方一条都取不到」，
        // 而日志里没有任何线索。留一条可见记录，把实际面摆出来。
        let keys: Vec<&str> = row
            .as_object()
            .map(|map| map.keys().map(String::as_str).collect())
            .unwrap_or_default();
        tracing::debug!(keys = ?keys, "内容列表跳过了没有正文的行");
    }
    ok
}

/// 主结构面：标题、摘要与「主类型」都从这里取。
fn primary_struct(row: &Value) -> Option<(&'static str, &Value)> {
    for variant in NAMED_STRUCT_VARIANTS {
        let key = format!("/struct:{variant}/value");
        if let Some(value) = row.pointer(&key) {
            return Some((variant_name(variant), value));
        }
    }
    row.pointer("/struct/value").map(|value| ("struct", value))
}

fn content_query(
    search: Option<&str>,
    source_id: Option<&str>,
    status: Option<&str>,
    allowed_sources: Option<&[String]>,
    since: Option<&str>,
    limit: usize,
) -> StrataQuery {
    let mut has_facets = Vec::new();
    let select = content_select();

    let r#where = content_where(source_id, status, allowed_sources, since);

    if let Some(text) = search {
        return StrataQuery {
            from: QueryFrom::Resources,
            r#where,
            has_facets: Vec::new(),
            select,
            expand: Vec::new(),
            search: Some(Search {
                text: Some(text.to_string()),
                vector: None,
                variant: None,
                k: limit as u32,
            }),
            as_of: None,
            order_by: Vec::new(),
            limit: Some(limit as u32),
            cursor: None,
            include_tombstoned: status == Some("tombstoned"),
        };
    }
    // 正文判定交给结果侧的 `has_content`（md/text/raw 任一即算）：
    // `has_facets` 是 AND 语义，表达不出「md 或 raw」，在查询层硬性要求 md
    // 会把只存了原文的资源排除在列表之外——停用信源后尤其如此，
    // 「停用保留原文」在查询侧就无从验证。
    StrataQuery {
        from: QueryFrom::Resources,
        r#where,
        has_facets,
        select,
        expand: Vec::new(),
        search: None,
        as_of: None,
        order_by: vec![OrderBy {
            field: "seq".into(),
            descending: true,
        }],
        limit: Some(limit as u32),
        cursor: None,
        include_tombstoned: status == Some("tombstoned"),
    }
}

/// 总数计数上限：本地单机规模内精确；达到上限按上限返回（前端显示为封顶值）。
const COUNT_CAP: usize = 5_000;

/// 计数专用查询：与内容列表共享 where 语义，但只取 rid，按「面是否存在」过滤。
fn content_count_query(
    search: Option<&str>,
    source_id: Option<&str>,
    status: Option<&str>,
    allowed_sources: Option<&[String]>,
    since: Option<&str>,
    kind: FacetKind,
    variant: Option<&str>,
) -> StrataQuery {
    let select = vec![SelectItem::Field("rid".into())];
    let r#where = content_where(source_id, status, allowed_sources, since);
    if let Some(text) = search {
        return StrataQuery {
            from: QueryFrom::Resources,
            r#where,
            has_facets: Vec::new(),
            select,
            expand: Vec::new(),
            search: Some(Search {
                text: Some(text.to_string()),
                vector: None,
                variant: variant.map(str::to_string),
                k: COUNT_CAP as u32,
            }),
            as_of: None,
            order_by: Vec::new(),
            limit: Some(COUNT_CAP as u32),
            cursor: None,
            include_tombstoned: status == Some("tombstoned"),
        };
    }
    StrataQuery {
        from: QueryFrom::Resources,
        r#where,
        has_facets: vec![FacetSelector {
            kind,
            variant: variant.map(str::to_string),
            fields: Vec::new(),
        }],
        select,
        expand: Vec::new(),
        search: None,
        as_of: None,
        order_by: Vec::new(),
        limit: Some(COUNT_CAP as u32),
        cursor: None,
        include_tombstoned: status == Some("tombstoned"),
    }
}

/// 内容总数：内容可能只有原始面（历史数据）或结构化面（当前链路），两次查询合并去重。
pub(crate) async fn item_count(
    state: &AppState,
    search: Option<&str>,
    source: Option<&str>,
    status: Option<&str>,
    allowed_sources: Option<&[String]>,
    since: Option<&str>,
) -> Result<usize, ApiError> {
    let mut ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for kind in [FacetKind::Struct, FacetKind::Raw] {
        let result = state
            .services
            .strata()
            .query(content_count_query(
                search,
                source,
                status,
                allowed_sources,
                since,
                kind,
                None,
            ))
            .await
            .map_err(ApiError::from)?;
        for row in result.rows {
            if let Some(rid) = row.get("rid").and_then(Value::as_str) {
                ids.insert(rid.to_string());
            }
        }
        if ids.len() >= COUNT_CAP {
            return Ok(COUNT_CAP);
        }
    }
    Ok(ids.len())
}

/// 按内容形态分别计数（不做跨形态去重），供项目范围的概览展示。
pub(crate) async fn variant_counts(
    state: &AppState,
    allowed_sources: Option<&[String]>,
) -> Result<Vec<Value>, ApiError> {
    let mut items = Vec::new();
    for variant in NAMED_STRUCT_VARIANTS {
        let result = state
            .services
            .strata()
            .query(content_count_query(
                None,
                None,
                None,
                allowed_sources,
                None,
                FacetKind::Struct,
                Some(variant),
            ))
            .await
            .map_err(ApiError::from)?;
        let mut ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for row in &result.rows {
            if let Some(rid) = row.get("rid").and_then(Value::as_str) {
                ids.insert(rid);
            }
        }
        if !ids.is_empty() {
            items.push(json!({"variant": variant, "total": ids.len()}));
        }
    }
    Ok(items)
}

pub(crate) async fn source_names(state: &AppState) -> Result<BTreeMap<String, String>, ApiError> {
    let mut names = BTreeMap::new();
    for entry in config::entries(&state.config_dir, "source")? {
        let name = entry
            .doc
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&entry.slug)
            .to_string();
        names.insert(entry.slug.clone(), name.clone());
        names.insert(format!("source/{}", entry.slug), name.clone());
        if let Some(url) = entry
            .doc
            .pointer("/access/locator/url")
            .and_then(Value::as_str)
            && let Ok(parsed) = url::Url::parse(url)
            && let Some(host) = parsed.host_str()
        {
            names.insert(
                format!("host:{host}"),
                format!("{}{}{}", entry.slug, '\u{1f}', name),
            );
        }
    }
    Ok(names)
}

fn source_of(
    row: &Value,
    struct_value: Option<&Value>,
    names: &BTreeMap<String, String>,
) -> (String, String) {
    let direct = row["sourceId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let labels = row["labels"].as_object()?;
            labels
                .get("source")
                .or_else(|| labels.get("sourceId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    if let Some(source) = direct {
        let name = names
            .get(&source)
            .cloned()
            .unwrap_or_else(|| source.clone());
        return (source, name);
    }
    if let Some(url) = struct_value
        .and_then(|value| value.pointer("/locator/url"))
        .and_then(Value::as_str)
        .and_then(|value| url::Url::parse(value).ok())
        .and_then(|parsed| parsed.host_str().map(str::to_string))
        && let Some(indexed) = names.get(&format!("host:{url}"))
        && let Some((slug, name)) = indexed.split_once('\u{1f}')
    {
        return (slug.to_string(), name.to_string());
    }
    (String::new(), String::new())
}

/// 具名结构变体：只在已知变体存在时返回，供写回定位；未知面返回 None。
fn struct_variant(row: &Value) -> Option<&'static str> {
    NAMED_STRUCT_VARIANTS
        .iter()
        .find(|variant| row.get(&format!("struct:{variant}")).is_some())
        .map(|variant| variant_name(variant))
}

fn item_view(row: &Value, names: &BTreeMap<String, String>) -> Value {
    let (kind, struct_value) = match primary_struct(row) {
        Some((kind, value)) => (kind, Some(value)),
        None => ("struct", None),
    };
    let title = struct_value
        .and_then(|value| {
            value
                .pointer("/hints/title")
                .or_else(|| value.get("title"))
                .or_else(|| value.get("name"))
        })
        .and_then(Value::as_str)
        .unwrap_or("未命名内容");
    let published = struct_value
        .and_then(|value| {
            value
                .pointer("/hints/publishedAt")
                .or_else(|| value.get("publishedAt"))
        })
        .and_then(Value::as_str);
    let summary = struct_value
        .and_then(|value| {
            value
                .pointer("/hints/summary")
                .or_else(|| value.get("summary"))
        })
        .and_then(Value::as_str);
    let (source_id, source_name) = source_of(row, struct_value, names);
    let labels = row["labels"].as_object().cloned().unwrap_or_default();
    let tags: Vec<String> = labels
        .get("tags")
        .and_then(Value::as_str)
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let tombstone = row["tombstone"].as_bool().unwrap_or(false);
    let facets = content_facets(row);
    let facet_count = facets.len();
    let etag = util::etag(&[
        "content",
        row["rid"].as_str().unwrap_or_default(),
        &row["seq"].to_string(),
        if tombstone { "tombstoned" } else { "active" },
    ]);
    let mut view = json!({
        "id": row["rid"],
        "kind": kind,
        "title": title,
        "summary": summary,
        "sourceId": source_id,
        "sourceName": source_name,
        "status": if tombstone { "tombstoned" } else { "active" },
        "tags": tags,
        "publishedAt": published,
        "createdAt": row["createdAt"],
        "struct": struct_value.cloned().unwrap_or(Value::Null),
        "facetKinds": facets,
        "facetCount": facet_count,
        "etag": etag,
    });
    // 列表直接给可读文案：界面与 CLI/MCP 拿到的都是同一套词。
    // 主类型先查变体域（article/hotlist/discovery/page/jsonld），无名变体（struct）再按数据面类型查。
    crate::dictionary::decorate(&mut view, &[("kind", "facet.variant")]);
    crate::dictionary::decorate(
        &mut view,
        &[("kind", "facet.kind"), ("status", "content.status")],
    );
    view
}

/// 已采集内容检索的可复用入口：工具面 `search` 的 `scope=content` 与内容列表同源。
/// 与网页检索共用同一产品动词，用范围参数区分；向量开启后这里自然覆盖语义检索。
pub(crate) async fn search_items_value(
    state: &AppState,
    project_id: &str,
    args: &Value,
) -> Result<Value, ApiError> {
    let map = util::object(args)?;
    util::unknown(map, &["query", "sourceId", "limit", "scope"])?;
    let text = util::text(map, "query")?.trim().to_string();
    if text.is_empty() {
        return Err(ApiError::validation("query", "required", "关键词不能为空"));
    }
    let limit = util::limit(
        map.get("limit")
            .and_then(Value::as_u64)
            .map(|v| v.to_string())
            .as_deref(),
    )?;
    // 项目隔离与内容列表同一套规则：内容归属由自有信源派生。
    let mut ids: Vec<String> = crate::catalog::owned_source_ids(state, project_id)
        .await?
        .into_iter()
        .collect();
    ids.sort();
    let allowed: Option<Vec<String>> = Some(ids);
    if allowed.as_ref().is_some_and(|ids| ids.is_empty()) {
        return Ok(page_total(vec![], None, 0));
    }
    // 信源过滤：接受裸 slug 与带前缀两种写法。
    let source = map
        .get("sourceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(util::source_ref);
    let spec = content_query(
        Some(&text),
        source.as_deref(),
        None,
        allowed.as_deref(),
        None,
        limit,
    );
    let result = state
        .services
        .strata()
        .query(spec)
        .await
        .map_err(ApiError::from)?;
    let names = source_names(state).await?;
    let items: Vec<Value> = result
        .rows
        .iter()
        .filter(|row| has_content(row))
        .map(|row| item_view(row, &names))
        .collect();
    let total = items.len();
    Ok(page_total(items, None, total))
}

async fn list_items(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let limit = util::limit(query.limit.as_deref())?;
    let since = parse_since(query.since.as_deref())?;
    // 类型过滤：把类型解析为信源集合，再与项目可见集合取交；内容归属只能经信源派生。
    let type_ids = match query
        .source_type
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "all")
    {
        Some(kind) => {
            if config::source_type::SourceType::parse(kind).is_none() {
                return Err(ApiError::validation(
                    "sourceType",
                    "closedSet",
                    format!(
                        "未知类型: {kind}（应为 {}）",
                        config::source_type::SourceType::closed_set_text()
                    ),
                ));
            }
            Some(crate::catalog::source_ids_of_type(&state, kind).await?)
        }
        None => None,
    };
    // 项目隔离：内容归属由自有信源派生；共享信源只放开信源声明，不把内容带到其他项目。
    let allowed_sources: Option<Vec<String>> = if query.scope.as_deref() == Some("all") {
        None
    } else {
        let mut ids: Vec<String> = crate::catalog::owned_source_ids(&state, project.id())
            .await?
            .into_iter()
            .collect();
        ids.sort();
        Some(ids)
    };
    let allowed_sources = match (allowed_sources, type_ids) {
        (Some(visible), Some(typed)) => Some(
            visible
                .into_iter()
                .filter(|id| typed.contains(id))
                .collect::<Vec<_>>(),
        ),
        (None, Some(typed)) => {
            let mut ids: Vec<String> = typed.into_iter().collect();
            ids.sort();
            Some(ids)
        }
        (allowed, None) => allowed,
    };
    if allowed_sources.as_ref().is_some_and(|ids| ids.is_empty()) {
        return Ok(util::ok(&page_total(vec![], None, 0)));
    }
    let filter = format!(
        "content:{}:{}:{}:{}:{}:{}",
        query.query.clone().unwrap_or_default(),
        query.source_id.clone().unwrap_or_default(),
        query.status.clone().unwrap_or_default(),
        query.scope.clone().unwrap_or_default(),
        allowed_sources
            .as_ref()
            .map(|v| v.join(","))
            .unwrap_or_default(),
        since.clone().unwrap_or_default(),
    );
    let offset = util::page_offset(query.offset.as_deref(), query.cursor.as_deref(), &filter)?;
    let search = query
        .query
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let status = query
        .status
        .as_deref()
        .filter(|value| !value.is_empty() && *value != "all");
    // 内容行按 `source/<slug>` 存归属；接口同时接受裸 slug 与带前缀两种写法。
    let source = query
        .source_id
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(util::source_ref);
    let spec = content_query(
        search,
        source.as_deref(),
        status,
        allowed_sources.as_deref(),
        since.as_deref(),
        limit + offset + 1,
    );
    let result = state
        .services
        .strata()
        .query(spec)
        .await
        .map_err(ApiError::from)?;
    let names = source_names(&state).await?;
    let mut rows: Vec<Value> = result
        .rows
        .iter()
        .filter(|row| has_content(row))
        .map(|row| item_view(row, &names))
        .collect();
    let window = rows.len();
    rows = rows.into_iter().skip(offset).take(limit + 1).collect();
    let more = rows.len() > limit;
    let items: Vec<Value> = rows.into_iter().take(limit).collect();
    let next = if more || offset + items.len() < window {
        Some(cursor(&filter, offset + limit))
    } else {
        None
    };
    // 只在明确要求时算精确总数：它要扫全部 facet 去重，是这个接口唯一的重活。
    let total = if query.with_total.unwrap_or(false) {
        item_count(
            &state,
            search,
            source.as_deref(),
            status,
            allowed_sources.as_deref(),
            since.as_deref(),
        )
        .await?
    } else {
        // 不算总数时给出下限：已取到的条数。页面用 `nextCursor` 判断是否还有更多，
        // 不靠这个数字，因此不需要它精确。
        offset + items.len() + usize::from(more)
    };
    Ok(util::ok(&page_total(items, next, total)))
}

fn rid_of(content_id: &str) -> Result<Rid, ApiError> {
    Rid::parse(content_id).map_err(|_| ApiError::validation("contentId", "format", "内容标识无效"))
}

fn facet_ref(rid: &Rid, kind: FacetKind, variant: Option<&str>) -> FacetRef {
    FacetRef {
        rid: rid.clone(),
        kind,
        variant: variant.map(str::to_string),
        version: VersionSel::Latest,
    }
}

async fn read_row(state: &AppState, rid: &Rid, project_id: &str) -> Result<Value, ApiError> {
    let row = row_of(state, rid)
        .await?
        .ok_or_else(|| ApiError::not_found(rid.as_str()))?;
    assert_content_visible(state, &row, project_id).await?;
    Ok(row)
}

/// 内容详情的可复用读取：工具面 `tool.read` 与 `GET /content/items/{id}` 共用。
pub(crate) async fn detail_value(
    state: &AppState,
    content_id: &str,
    project_id: &str,
) -> Result<Value, ApiError> {
    let rid = rid_of(content_id)?;
    let row = read_row(state, &rid, project_id).await?;
    let names = source_names(state).await?;
    let mut item = item_view(&row, &names);
    item["body"] = body_of(state, &rid).await?;
    let kinds = state
        .services
        .strata()
        .kinds(&rid, true)
        .await
        .map_err(ApiError::from)?;
    item["facets"] = json!(
        kinds
            .iter()
            .map(|summary| json!({
                "kind": summary.kind.as_str(),
                "variant": summary.variant,
                "version": summary.latest,
                "versions": summary.versions,
                "mediaType": summary.media_type,
                "size": summary.size,
            }))
            .collect::<Vec<_>>()
    );
    Ok(item)
}

/// 按 rid 取内容行，不做项目过滤；不存在返回 None。
/// 某个已保存内容归属的信源编号。供重新识别确认「条目是否属于所给信源」。
pub(crate) async fn row_source_id(state: &AppState, rid: &Rid) -> Result<Option<String>, ApiError> {
    let Some(row) = row_of(state, rid).await? else {
        return Ok(None);
    };
    Ok(row["sourceId"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let labels = row["labels"].as_object()?;
            labels
                .get("source")
                .or_else(|| labels.get("sourceId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        }))
}

/// 某信源下已保存的内容清单，供「只给信源」的重新识别确定加工范围。
///
/// 只返回当前项目可见的条目：跨项目不可见的内容不应被本项目的任务加工到。
///
/// 必须分页取完。单页只取一批会把大信源的余下内容静默漏掉，而调用方看到的
/// 是「已完成」——漏掉的正是它以为处理过的那些。`MAX_PAGES` 只是防失控的
/// 上限，命中时明确报错，不静默截断。
/// 按信源取「有已保存原文」的资源，供重新识别解析范围。
///
/// 按原文判据（struct 或原始面）过滤，不要求具名结构面。重新识别的对象恰恰
/// 包括「已保存原文、尚未识别成内容」的资源——只存了 raw 的行被当成空壳
/// 跳过，范围就永远解析不到，请求被误判为未就绪。
///
/// 必须分页取完。单页只取一批会把大信源的余下内容静默漏掉，而调用方看到的
/// 是「已完成」——漏掉的正是它以为处理过的那些。`MAX_PAGES` 只是防失控的
/// 上限，命中时明确报错，不静默截断。
pub(crate) async fn raw_items(
    state: &AppState,
    source: &str,
    project_id: &str,
) -> Result<Vec<Value>, ApiError> {
    const PAGE: u32 = 500;
    const MAX_PAGES: usize = 200;
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        let spec = StrataQuery {
            from: QueryFrom::Resources,
            r#where: serde_json::from_value::<Expr>(json!({"eq": ["sourceId", source]})).ok(),
            has_facets: Vec::new(),
            select: content_select(),
            expand: Vec::new(),
            search: None,
            as_of: None,
            order_by: Vec::new(),
            limit: Some(PAGE),
            cursor: cursor.clone(),
            include_tombstoned: false,
        };
        let page = state
            .services
            .strata()
            .query(spec)
            .await
            .map_err(ApiError::from)?;
        for row in page.rows.into_iter().filter(has_saved_raw) {
            if assert_content_visible(state, &row, project_id)
                .await
                .is_err()
            {
                continue;
            }
            out.push(json!({"id": row["rid"]}));
        }
        pages += 1;
        match page.next_cursor {
            Some(next) if pages < MAX_PAGES => cursor = Some(next),
            Some(_) => {
                // 到达遍历上限：明确报错，而不是把未处理的部分当成已完成。
                return Err(ApiError::validation(
                    "scope",
                    "tooLarge",
                    format!(
                        "信源 {source} 的已保存原文超过单次可处理上限（{} 页 × {PAGE} 条），请改用 contentIds 分批指定",
                        MAX_PAGES
                    ),
                ));
            }
            None => break,
        }
    }
    Ok(out)
}

async fn row_of(state: &AppState, rid: &Rid) -> Result<Option<Value>, ApiError> {
    let spec = StrataQuery {
        from: QueryFrom::Resources,
        r#where: serde_json::from_value::<Expr>(json!({"eq": ["rid", rid.as_str()]})).ok(),
        has_facets: Vec::new(),
        select: content_select(),
        expand: Vec::new(),
        search: None,
        as_of: None,
        order_by: Vec::new(),
        limit: Some(1),
        cursor: None,
        include_tombstoned: true,
    };
    let page = state
        .services
        .strata()
        .query(spec)
        .await
        .map_err(ApiError::from)?;
    let row = page.rows.into_iter().find(|row| has_content(row));
    Ok(row)
}

/// 同 `row_of`，但不要求具名结构面。
///
/// 重新识别的目标可以是只存了原文、尚未识别成内容的资源；
/// 按 `row_of` 读取会把这类行判成「不存在」，加工在执行阶段整条失败。
async fn row_of_saved(state: &AppState, rid: &Rid) -> Result<Option<Value>, ApiError> {
    let spec = StrataQuery {
        from: QueryFrom::Resources,
        r#where: serde_json::from_value::<Expr>(json!({"eq": ["rid", rid.as_str()]})).ok(),
        has_facets: Vec::new(),
        select: content_select(),
        expand: Vec::new(),
        search: None,
        as_of: None,
        order_by: Vec::new(),
        limit: Some(1),
        cursor: None,
        include_tombstoned: true,
    };
    let page = state
        .services
        .strata()
        .query(spec)
        .await
        .map_err(ApiError::from)?;
    Ok(page.rows.into_iter().next())
}

/// 内容可见性门禁：项目隔离下，仅归属可见信源（本项目或共享）的内容可读；
/// 无法归属（无 sourceId 或信源已删）的历史内容仅默认项目可见。
async fn assert_content_visible(
    state: &AppState,
    row: &Value,
    project_id: &str,
) -> Result<(), ApiError> {
    let source_id = row["sourceId"].as_str().unwrap_or("");
    if source_id.is_empty() {
        return if project_id == crate::projects::DEFAULT_PROJECT_ID {
            Ok(())
        } else {
            Err(ApiError::not_found("内容"))
        };
    }
    // 内容行里的 sourceId 可能是 collect 侧的 source/<slug> 形式，信源清单用裸 slug，
    // 两侧归一再比较，否则跨项目切换后详情会被误判为不可见。
    let slug = source_id.strip_prefix("source/").unwrap_or(source_id);
    let rows = crate::catalog::source_rows(state).await?;
    match rows.iter().find(|item| item["id"].as_str() == Some(slug)) {
        Some(source) if crate::catalog::source_editable(source, project_id) => Ok(()),
        Some(_) => Err(ApiError::not_found("内容")),
        // 信源已删除：视为历史内容，仅默认项目可见。
        None => {
            if project_id == crate::projects::DEFAULT_PROJECT_ID {
                Ok(())
            } else {
                Err(ApiError::not_found("内容"))
            }
        }
    }
}

async fn get_item(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
) -> Result<Response, ApiError> {
    let item = detail_value(&state, &content_id, project.id()).await?;
    let mut response = util::ok(&item);
    if let Ok(value) = item["etag"].as_str().unwrap_or("").parse() {
        response
            .headers_mut()
            .insert(axum::http::header::ETAG, value);
    }
    Ok(response)
}

/// 数据面明细：这条内容由哪些面组成。
async fn list_facets(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
) -> Result<Response, ApiError> {
    let rid = rid_of(&content_id)?;
    read_row(&state, &rid, project.id()).await?;
    let kinds = state
        .services
        .strata()
        .kinds(&rid, true)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = kinds
        .iter()
        .map(|summary| {
            json!({
                "kind": summary.kind.as_str(),
                "variant": summary.variant,
                "version": summary.latest,
                "versions": summary.versions,
                "mediaType": summary.media_type,
                "size": summary.size,
            })
        })
        .collect();
    Ok(util::ok(&json!({ "items": items, "total": items.len() })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FacetQuery {
    #[serde(default)]
    version: Option<u64>,
}

async fn get_facet_kind(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path((content_id, kind)): Path<(String, String)>,
    Query(query): Query<FacetQuery>,
) -> Result<Response, ApiError> {
    read_facet(&state, &content_id, &kind, None, project.id(), query).await
}

async fn get_facet_variant(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path((content_id, kind, variant)): Path<(String, String, String)>,
    Query(query): Query<FacetQuery>,
) -> Result<Response, ApiError> {
    read_facet(
        &state,
        &content_id,
        &kind,
        Some(variant.as_str()),
        project.id(),
        query,
    )
    .await
}

/// 单个数据面：文本、结构化值或附件引用。项目可见性沿用详情同一门禁。
async fn read_facet(
    state: &AppState,
    content_id: &str,
    kind: &str,
    variant: Option<&str>,
    project_id: &str,
    query: FacetQuery,
) -> Result<Response, ApiError> {
    let payload = facet_value(state, content_id, kind, variant, project_id, query.version).await?;
    Ok(util::ok(&payload))
}

/// 单面内容的可复用读取：工具面 `tool.read` 与 facet 端点共用同一实现。
pub(crate) async fn facet_value(
    state: &AppState,
    content_id: &str,
    kind: &str,
    variant: Option<&str>,
    project_id: &str,
    version: Option<u64>,
) -> Result<Value, ApiError> {
    let rid = rid_of(content_id)?;
    read_row(state, &rid, project_id).await?;
    let kind = FacetKind::parse(kind)
        .map_err(|_| ApiError::validation("kind", "format", "未知的数据面类型"))?;
    let reference = FacetRef {
        rid: rid.clone(),
        kind: kind.clone(),
        variant: variant.map(str::to_string),
        version: version.map(VersionSel::Exact).unwrap_or(VersionSel::Latest),
    };
    let facet = state
        .services
        .strata()
        .get(&reference, false)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("{} 的 {} 面", rid.as_str(), kind.as_str())))?;
    Ok(json!({
        "kind": kind.as_str(),
        "variant": reference.variant.clone(),
        "version": facet.version,
        "contentHash": facet.content_hash,
        "mediaType": facet.media_type,
        "size": facet.size,
        "text": facet.text,
        "value": facet.value,
        "blob": facet.blob,
    }))
}

async fn get_blob_kind(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path((content_id, kind)): Path<(String, String)>,
    Query(query): Query<FacetQuery>,
) -> Result<Response, ApiError> {
    read_blob(&state, &content_id, &kind, None, project.id(), query).await
}

async fn get_blob_variant(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path((content_id, kind, variant)): Path<(String, String, String)>,
    Query(query): Query<FacetQuery>,
) -> Result<Response, ApiError> {
    read_blob(
        &state,
        &content_id,
        &kind,
        Some(variant.as_str()),
        project.id(),
        query,
    )
    .await
}

/// 附件字节：图片/音视频/文件的原始内容，带真实媒体类型。
/// 文本面同样可按字节取，避免前端为「可下载」再造一条路径。
async fn read_blob(
    state: &AppState,
    content_id: &str,
    kind: &str,
    variant: Option<&str>,
    project_id: &str,
    query: FacetQuery,
) -> Result<Response, ApiError> {
    let rid = rid_of(content_id)?;
    read_row(state, &rid, project_id).await?;
    let kind = FacetKind::parse(kind)
        .map_err(|_| ApiError::validation("kind", "format", "未知的数据面类型"))?;
    let reference = FacetRef {
        rid: rid.clone(),
        kind: kind.clone(),
        variant: variant.map(str::to_string),
        version: query
            .version
            .map(VersionSel::Exact)
            .unwrap_or(VersionSel::Latest),
    };
    let facet = state
        .services
        .strata()
        .get(&reference, false)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("{} 的 {} 面", rid.as_str(), kind.as_str())))?;
    let bytes = match (facet.bytes, facet.text) {
        (Some(bytes), _) => bytes.to_vec(),
        (None, Some(text)) => text.into_bytes(),
        (None, None) => {
            return Err(ApiError::not_found(format!(
                "{} 的 {} 面没有二进制内容",
                rid.as_str(),
                kind.as_str()
            )));
        }
    };
    let summary = state
        .services
        .strata()
        .kinds(&rid, true)
        .await
        .map_err(ApiError::from)?;
    let media_type = summary
        .iter()
        .find(|item| item.kind == kind && (variant.is_none() || item.variant.as_deref() == variant))
        .and_then(|item| item.media_type.clone())
        .unwrap_or_else(|| "application/octet-stream".to_string());
    let mut response = Response::new(axum::body::Body::from(bytes));
    if let Ok(value) = media_type.parse() {
        response
            .headers_mut()
            .insert(axum::http::header::CONTENT_TYPE, value);
    }
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, max-age=300"),
    );
    Ok(response)
}

async fn body_of(state: &AppState, rid: &Rid) -> Result<Value, ApiError> {
    for (kind, variant) in [
        (FacetKind::Md, Some("readable")),
        (FacetKind::Html, None),
        (FacetKind::Text, None),
        (FacetKind::Md, None),
    ] {
        let kind_text = kind.as_str().to_string();
        let reference = facet_ref(rid, kind, variant);
        if let Some(facet) = state
            .services
            .strata()
            .get(&reference, false)
            .await
            .map_err(ApiError::from)?
        {
            if let Some(text) = facet.text {
                return Ok(json!({
                    "kind": kind_text,
                    "variant": variant,
                    "version": facet.version,
                    "mediaType": facet.media_type,
                    "text": text,
                }));
            }
            if let Some(value) = facet.value {
                return Ok(json!({
                    "kind": kind_text,
                    "variant": variant,
                    "version": facet.version,
                    "value": value,
                }));
            }
        }
    }
    Ok(Value::Null)
}

/// 投递用的内容快照：标题、摘要、来源与正文摘录。项目可见性沿用详情同一门禁。
pub(crate) async fn delivery_snapshot(
    state: &AppState,
    content_id: &str,
    project_id: &str,
) -> Result<Value, ApiError> {
    let names = source_names(state).await?;
    delivery_snapshot_with(state, content_id, project_id, &names).await
}

/// 同上，但信源名表由调用方给：批量场景下一次取好，不必每条重读配置目录。
pub(crate) async fn delivery_snapshot_with(
    state: &AppState,
    content_id: &str,
    project_id: &str,
    names: &BTreeMap<String, String>,
) -> Result<Value, ApiError> {
    snapshot_core(state, content_id, project_id, names, false, 8000).await
}

/// 同 `delivery_snapshot_with`，但正文不截断：AI 抽取（人物/结论等）的输入
/// 必须基于完整原文，截断会丢长文尾部信息。仅用于加工输入，不用于送达包。
pub(crate) async fn delivery_snapshot_full(
    state: &AppState,
    content_id: &str,
    project_id: &str,
    names: &BTreeMap<String, String>,
) -> Result<Value, ApiError> {
    snapshot_core(state, content_id, project_id, names, false, usize::MAX).await
}

/// 同 `delivery_snapshot_with`，但行读取不要求具名结构面。
///
/// 重新识别的目标可以是只存了原文的资源，读取时按「有已保存原文」判定。
/// 正文不截断：加工的输入必须基于完整原文，8000 字符截断只用于送达包展示。
pub(crate) async fn delivery_snapshot_saved(
    state: &AppState,
    content_id: &str,
    project_id: &str,
    names: &BTreeMap<String, String>,
) -> Result<Value, ApiError> {
    snapshot_core(state, content_id, project_id, names, true, usize::MAX).await
}

async fn snapshot_core(
    state: &AppState,
    content_id: &str,
    project_id: &str,
    names: &BTreeMap<String, String>,
    saved_only: bool,
    max_text: usize,
) -> Result<Value, ApiError> {
    let rid = rid_of(content_id)?;
    let row = if saved_only {
        let row = row_of_saved(state, &rid)
            .await?
            .ok_or_else(|| ApiError::not_found(rid.as_str()))?;
        assert_content_visible(state, &row, project_id).await?;
        row
    } else {
        read_row(state, &rid, project_id).await?
    };
    let item = item_view(&row, names);
    let mut body = body_of(state, &rid).await?;
    // 只存了原始面（raw）的资源：正文即原文本身。这类行正是重新识别的
    // 主要对象——还没有识别出任何派生面，但原文已经落地。
    if body.is_null() {
        let reference = facet_ref(&rid, FacetKind::Raw, None);
        if let Some(facet) = state
            .services
            .strata()
            .get(&reference, false)
            .await
            .map_err(ApiError::from)?
        {
            if let Some(text) = facet.text {
                body = json!({"kind": "raw", "text": text});
            } else if let Some(value) = facet.value {
                body = json!({"kind": "raw", "value": value});
            }
        }
    }
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            body.get("value")
                .filter(|value| !value.is_null())
                .map(|value| value.to_string())
        })
        .unwrap_or_default();
    // 原文链接的形态随来源而变：页面抓取在 `struct.url`，
    // 订阅源与接口在 `struct.locator.url`。两处都认，否则订阅源条目的
    // `sourceUrl` 为空，送达包会被使用方整批拒绝。
    let link = struct_link(&item["struct"]);
    Ok(json!({
        "contentId": content_id,
        "title": item["title"],
        "summary": item["summary"],
        "sourceId": item["sourceId"],
        "sourceName": item["sourceName"],
        "url": link,
        "text": text.chars().take(max_text).collect::<String>(),
        // 结构化提示：订阅源与接口条目的标题、发布时间都在这里，
        // 加工时按字段声明从这里取值，不必依赖正文。
        "struct": item["struct"].clone(),
    }))
}

/// 从结构化数据里取原文链接。
///
/// 三种写法都出现过：`url`（页面抓取）、`locator.url`（订阅源与接口）、
/// `hints.url`（适配器把它当提示字段写进去时）。任一为空即视为没有链接——
/// 没有链接的条目不该被送达：使用方按来源网址判重，缺了会让同一内容反复入库。
fn struct_link(struct_value: &Value) -> Value {
    for path in ["/url", "/locator/url", "/hints/url"] {
        if let Some(value) = struct_value.pointer(path) {
            if value.as_str().is_some_and(|text| !text.trim().is_empty()) {
                return value.clone();
            }
        }
    }
    Value::Null
}

async fn get_body(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
) -> Result<Response, ApiError> {
    let rid = rid_of(&content_id)?;
    read_row(&state, &rid, project.id()).await?;
    let body = body_of(&state, &rid).await?;
    Ok(util::ok(&json!({"contentId": content_id, "body": body})))
}

async fn list_versions(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let rid = rid_of(&content_id)?;
    read_row(&state, &rid, project.id()).await?;
    let kinds = state
        .services
        .strata()
        .kinds(&rid, true)
        .await
        .map_err(ApiError::from)?;
    let mut items = Vec::new();
    for summary in kinds {
        let reference = FacetRef {
            rid: rid.clone(),
            kind: summary.kind.clone(),
            variant: summary.variant.clone(),
            version: VersionSel::Latest,
        };
        let versions = state
            .services
            .strata()
            .history(&reference)
            .await
            .map_err(ApiError::from)?;
        for version in versions {
            items.push(json!({
                "id": format!("{}:{}:{}", content_id, summary.kind.as_str(), version.version),
                "kind": summary.kind.as_str(),
                "variant": summary.variant,
                "version": version.version,
                "contentHash": version.content_hash,
                "createdAt": version.created_at.to_rfc3339().unwrap_or_default(),
            }));
        }
    }
    items.sort_by(|left, right| {
        right["createdAt"]
            .as_str()
            .unwrap_or("")
            .cmp(left["createdAt"].as_str().unwrap_or(""))
    });
    let limit = util::limit(query.limit.as_deref())?;
    let filter = format!("versions:{content_id}");
    let offset = util::page_offset(query.offset.as_deref(), query.cursor.as_deref(), &filter)?;
    let total = items.len();
    let items: Vec<Value> = items.into_iter().skip(offset).take(limit + 1).collect();
    let more = items.len() > limit;
    let items: Vec<Value> = items.into_iter().take(limit).collect();
    let next = if more || offset + items.len() < total {
        Some(cursor(&filter, offset + limit))
    } else {
        None
    };
    Ok(util::ok(&page_total(items, next, total)))
}

async fn get_lineage(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
) -> Result<Response, ApiError> {
    let rid = rid_of(&content_id)?;
    read_row(&state, &rid, project.id()).await?;
    let reference = facet_ref(&rid, FacetKind::Struct, Some("article"));
    let graph = match state
        .services
        .strata()
        .lineage(&reference, LineageDir::Up, 3)
        .await
    {
        Ok(graph) => graph,
        Err(_) => {
            let fallback = facet_ref(&rid, FacetKind::Struct, Some("discovery"));
            state
                .services
                .strata()
                .lineage(&fallback, LineageDir::Up, 3)
                .await
                .map_err(ApiError::from)?
        }
    };
    let nodes: Vec<Value> = graph
        .nodes
        .iter()
        .map(|node| {
            json!({
                "rid": node.facet.rid.as_str(),
                "kind": node.facet.kind.as_str(),
                "variant": node.facet.variant,
                "module": node.module,
                "version": node.version,
                "paramsHash": node.params_hash,
            })
        })
        .collect();
    let edges: Vec<Value> = graph
        .edges
        .iter()
        .map(|edge| {
            json!({
                "from": {"rid": edge.from.rid.as_str(), "kind": edge.from.kind.as_str(), "variant": edge.from.variant},
                "to": {"rid": edge.to.rid.as_str(), "kind": edge.to.kind.as_str(), "variant": edge.to.variant},
            })
        })
        .collect();
    Ok(util::ok(
        &json!({"contentId": content_id, "nodes": nodes, "edges": edges}),
    ))
}

async fn list_relations(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let rid = rid_of(&content_id)?;
    read_row(&state, &rid, project.id()).await?;
    let mut items = Vec::new();
    for direction in [EdgeDir::Out, EdgeDir::In] {
        let edges = state
            .services
            .strata()
            .related(&rid, None, direction)
            .await
            .map_err(ApiError::from)?;
        for edge in edges {
            items.push(json!({
                "id": format!("{}:{}:{}", edge.src.as_str(), edge.rel, edge.dst.as_str()),
                "direction": if direction == EdgeDir::Out { "out" } else { "in" },
                "relation": edge.rel,
                "sourceId": edge.src.as_str(),
                "targetId": edge.dst.as_str(),
                "attrs": edge.attrs,
            }));
        }
    }
    let limit = util::limit(query.limit.as_deref())?;
    let filter = format!("relations:{content_id}");
    let offset = util::page_offset(query.offset.as_deref(), query.cursor.as_deref(), &filter)?;
    let total = items.len();
    let items: Vec<Value> = items.into_iter().skip(offset).take(limit + 1).collect();
    let more = items.len() > limit;
    let items: Vec<Value> = items.into_iter().take(limit).collect();
    let next = if more || offset + items.len() < total {
        Some(cursor(&filter, offset + limit))
    } else {
        None
    };
    Ok(util::ok(&page_total(items, next, total)))
}

async fn patch_item(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let map = util::object(&body)?;
    util::unknown(map, &["tags", "title"])?;
    let rid = rid_of(&content_id)?;
    let row = read_row(&state, &rid, project.id()).await?;
    let names = source_names(&state).await?;
    let current = item_view(&row, &names);
    util::if_match(&headers, current["etag"].as_str().unwrap_or(""))?;
    if let Some(tags) = util::optional_strings(map, "tags")? {
        let mut set = BTreeMap::new();
        if tags.is_empty() {
            state
                .services
                .content_label(std::slice::from_ref(&rid), &set, &["tags".to_string()])
                .await
                .map_err(ApiError::from)?;
        } else {
            set.insert("tags".to_string(), tags.join(", "));
            state
                .services
                .content_label(std::slice::from_ref(&rid), &set, &[])
                .await
                .map_err(ApiError::from)?;
        }
        set.clear();
    }
    if let Some(title) = util::optional_text(map, "title")?
        && let Some(value) = current["struct"].as_object().cloned()
        && let Some(variant) = struct_variant(&row)
    {
        let mut next = value;
        if let Some(hints) = next.get_mut("hints").and_then(Value::as_object_mut) {
            hints.insert("title".into(), Value::String(title.clone()));
        }
        next.insert("title".into(), Value::String(title));
        let ops = vec![Op::PutFacet {
            target: Target::Rid(rid.clone()),
            kind: FacetKind::Struct,
            variant: Some(variant.into()),
            body: Body::Struct {
                value: Value::Object(next),
            },
            media_type: Some("application/json".into()),
            lineage: LineageInput {
                inputs: Vec::new(),
                params_hash: "content-api/metadata".into(),
            },
        }];
        let changeset = ChangeSet {
            producer: Producer {
                module: "content-api".into(),
                version: "1".into(),
                config_generation: state.services.config_generation(),
            },
            idempotency_key: None,
            ack: None,
            ops,
        };
        state
            .services
            .strata()
            .apply(changeset, ApplyOpts::default())
            .await
            .map_err(ApiError::from)?;
        state
            .services
            .committer_flush()
            .await
            .map_err(ApiError::from)?;
    }
    crate::observe::append_audit(
        &state,
        "content.update",
        "succeeded",
        "修改内容元数据",
        json!({"contentId": content_id}),
        Some(crate::observe::Refs::content(&content_id)),
    )
    .await?;
    let row = read_row(&state, &rid, project.id()).await?;
    let item = item_view(&row, &names);
    let mut response = util::ok(&item);
    if let Ok(value) = item["etag"].as_str().unwrap_or("").parse() {
        response
            .headers_mut()
            .insert(axum::http::header::ETAG, value);
    }
    Ok(response)
}

async fn delete_item(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Path(content_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rid = rid_of(&content_id)?;
    let row = read_row(&state, &rid, project.id()).await?;
    let names = source_names(&state).await?;
    let current = item_view(&row, &names);
    util::if_match(&headers, current["etag"].as_str().unwrap_or(""))?;
    let operation = crate::operations::start(
        &state,
        "content.batch",
        vec![json!({"kind": "content", "id": content_id})],
        json!({"kind": "content.batch", "ids": [content_id], "action": "delete"}),
    )
    .await?;
    Ok(accepted(&operation))
}

fn content_time(
    value: Option<String>,
    field: &str,
) -> Result<Option<assembly::domain::Timestamp>, ApiError> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(None);
    };
    assembly::domain::Timestamp::parse(text.trim())
        .map(Some)
        .map_err(|_| ApiError::validation(field, "format", "时间需为 RFC3339"))
}

/// 按筛选物理删除内容；单批上限由存储层控制，`truncated` 为真时继续调用。
async fn purge_items(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let map = util::object(&body)?;
    util::unknown(map, &["source", "before", "after", "dryRun"])?;
    let requested = util::optional_text(map, "source")?.filter(|value| !value.trim().is_empty());
    let before = content_time(util::optional_text(map, "before")?, "before")?;
    let after = content_time(util::optional_text(map, "after")?, "after")?;
    let dry_run = matches!(map.get("dryRun"), Some(Value::Bool(true)));
    // 项目隔离：不传来源时按当前项目自有信源逐个清空，绝不跨项目删除。
    let mut visible: Vec<String> = crate::catalog::owned_source_ids(&state, project.id())
        .await?
        .into_iter()
        .collect();
    visible.sort();
    let scopes: Vec<String> = match requested.clone() {
        Some(source) => {
            if !visible.iter().any(|id| id == &source) {
                return Err(ApiError::not_found(format!("信源 {source}")));
            }
            vec![source]
        }
        None => visible,
    };
    let mut matched = 0u64;
    let mut deleted = 0u64;
    let mut truncated = false;
    for source in scopes {
        let filter = assembly::ContentFilter {
            source: Some(source),
            before,
            after,
        };
        let report = state
            .services
            .content_delete(&filter, dry_run)
            .await
            .map_err(ApiError::from)?;
        matched = matched.saturating_add(report.matched);
        deleted = deleted.saturating_add(report.deleted);
        truncated |= report.truncated;
    }
    if !dry_run {
        crate::observe::append_audit(
            &state,
            "content.purge",
            "succeeded",
            "按筛选删除内容",
            json!({
                "source": requested,
                "matched": matched,
                "deleted": deleted,
                "truncated": truncated,
            }),
            None,
        )
        .await?;
    }
    Ok(util::ok(&json!({
        "matched": matched,
        "deleted": deleted,
        "truncated": truncated,
        "dryRun": dry_run,
    })))
}

async fn batch_items(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let map = util::object(&body)?;
    util::unknown(map, &["ids", "action", "tags"])?;
    let ids = util::strings(map, "ids")?;
    if ids.is_empty() || ids.len() > 1000 {
        return Err(ApiError::validation(
            "ids",
            "outOfRange",
            "数量需要在 1 到 1000 之间",
        ));
    }
    // 项目隔离：已存在的内容必须当前项目可见；不存在的 rid 交给作业层按无匹配处理。
    for id in &ids {
        let rid = rid_of(id)?;
        if let Some(row) = row_of(&state, &rid).await? {
            assert_content_visible(&state, &row, project.id()).await?;
        }
    }
    let action = util::text(map, "action")?;
    if !matches!(action.as_str(), "delete" | "addTags" | "removeTags") {
        return Err(ApiError::validation(
            "action",
            "enum",
            "内容批量动作不支持该值",
        ));
    }
    let tags = util::optional_strings(map, "tags")?.unwrap_or_default();
    if matches!(action.as_str(), "addTags" | "removeTags") && tags.is_empty() {
        return Err(ApiError::validation(
            "tags",
            "required",
            "打标动作需要 tags",
        ));
    }
    let operation = crate::operations::start(
        &state,
        "content.batch",
        vec![json!({"kind": "contentBatch", "id": new_id("batch")})],
        json!({"kind": "content.batch", "ids": ids, "action": action, "tags": tags}),
    )
    .await?;
    Ok(accepted(&operation))
}

pub async fn execute_batch(
    state: &AppState,
    operation_id: &str,
    action: &Value,
) -> Result<Value, ApiError> {
    let ids = action["ids"].as_array().cloned().unwrap_or_default();
    let decision = action["action"].as_str().unwrap_or("delete");
    let tags = action["tags"].as_array().cloned().unwrap_or_default();
    let mut succeeded = Vec::new();
    let mut failed = Vec::new();
    for id in ids {
        let Some(id) = id.as_str() else { continue };
        let Ok(rid) = Rid::parse(id) else {
            failed.push(json!({"id": id, "code": "validationFailed", "message": "内容标识无效"}));
            continue;
        };
        let outcome = match decision {
            "delete" => state
                .services
                .content_delete_rids(std::slice::from_ref(&rid))
                .await
                .map(|_| ()),
            "addTags" => {
                let mut set = BTreeMap::new();
                set.insert(
                    "tags".into(),
                    tags.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                );
                state
                    .services
                    .content_label(std::slice::from_ref(&rid), &set, &[])
                    .await
                    .map(|_| ())
            }
            "removeTags" => {
                let unset: Vec<String> = tags
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                state
                    .services
                    .content_label(std::slice::from_ref(&rid), &BTreeMap::new(), &unset)
                    .await
                    .map(|_| ())
            }
            _ => Err(assembly::Error::new("不支持的内容动作")),
        };
        match outcome {
            Ok(()) => succeeded.push(json!({"id": id})),
            Err(error) => failed.push(json!({
                "id": id,
                "code": "conflict",
                "message": error.to_string(),
            })),
        }
    }
    crate::observe::append_audit(
        state,
        "content.batch",
        if failed.is_empty() {
            "succeeded"
        } else {
            "partiallySucceeded"
        },
        "批量内容动作",
        json!({"action": decision, "succeeded": succeeded.len(), "failed": failed.len()}),
        Some(crate::observe::Refs::op(operation_id)),
    )
    .await?;
    Ok(json!({
        "partial": !failed.is_empty() && !succeeded.is_empty(),
        "succeeded": succeeded,
        "failed": failed,
    }))
}

/// 已发布快照列表。
///
/// 快照是存储层的库级版本（整个数据集的一次提交），不属于任何项目的资源：
/// 项目层级是「项目 → 信源 → 内容/任务/计划」，快照在这条链之上。
/// 因此这里如实列出库快照，只读元数据；真正会写数据的是重放，重放必须在项目范围内封口。
async fn list_snapshots(
    State(state): State<Shared>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    let limit = util::limit(query.limit.as_deref())?;
    let filter = "snapshots";
    let offset = util::page_offset(query.offset.as_deref(), query.cursor.as_deref(), filter)?;
    let changes = state
        .services
        .strata()
        .changes(0, Some(2_000))
        .await
        .map_err(ApiError::from)?;
    let mut items: Vec<Value> = changes
        .into_iter()
        .map(|change| {
            json!({
                "id": change.snapshot.to_string(),
                "snapshot": change.snapshot,
                "publishedAt": change.published_at.to_rfc3339().unwrap_or_default(),
                "commitCount": change.commit_ids.len(),
                "commits": change.commit_ids.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            })
        })
        .collect();
    items.sort_by(|left, right| right["snapshot"].as_i64().cmp(&left["snapshot"].as_i64()));
    let total = items.len();
    let items: Vec<Value> = items.into_iter().skip(offset).take(limit + 1).collect();
    let more = items.len() > limit;
    let items: Vec<Value> = items.into_iter().take(limit).collect();
    let next = if more || offset + items.len() < total {
        Some(cursor(filter, offset + limit))
    } else {
        None
    };
    Ok(util::ok(&page_total(items, next, total)))
}

/// 阶段 09：对已保存原文重新识别。
///
/// 只做「请求是否具备执行条件」的检查：范围是否给出、范围内是否确实存在已保存
/// 原文、指定的条目是否属于所给信源。任一不满足即按未就绪拒绝，不创建操作、
/// 不发起采集、不改写任何采集位置。
async fn create_process(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let request = crate::content_process::parse(&body)?;

    // 按范围查已保存原文。查不到就视为未就绪：没有原文可加工，也无从重新识别。
    let resolved = resolve_process_targets(&state, &request, project.id()).await?;
    if resolved.is_empty() {
        return Err(ApiError::validation(
            "scope",
            "notReady",
            "范围内没有已保存的原文，重新识别不执行",
        ));
    }

    let run_id = crate::new_id("process");
    let mut action = crate::content_process::action(&request, &run_id);
    action["targets"] = json!(resolved);
    action["project"] = json!(project.id());
    // 结果送达地址随请求走：它与启用数据来源时登记的是同一处接收口，
    // 不在这里另配一份，否则「谁在收结果」会有两个答案。
    if let Some(url) = body
        .get("ingestUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        action["ingestUrl"] = json!(url);
    }
    if let Some(token) = body
        .get("ingestToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        action["ingestToken"] = json!(token);
    }
    let operation = crate::operations::start(
        &state,
        "content.process",
        vec![json!({"kind": "contentProcess", "id": run_id})],
        action,
    )
    .await?;
    Ok(accepted(&operation))
}

/// 阶段 09 / 07 的执行：对已保存原文抽取、判定并送达。
///
/// 与 `create_process` 的分工：那个只检查「请求是否具备执行条件并创建操作」，
/// 这里做实际加工。两者分开是因为创建时不应阻塞在模型调用上。
///
/// 不重新采集、不改写任何采集位置：本函数只读已保存原文。
pub(crate) async fn execute_process(
    state: &AppState,
    operation_id: &str,
    action: &Value,
) -> Result<Value, ApiError> {
    if crate::operations::check_cancel(state, operation_id)
        .await
        .is_err()
    {
        return Err(ApiError::conflict("操作已取消"));
    }
    let project_id = action["project"].as_str().unwrap_or_default();
    let caller_task_id = action["callerTaskId"].as_str().unwrap_or_default();
    let data_source_id = action["dataSourceId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let plans = process_plans(action)?;
    if plans.is_empty() {
        return Err(ApiError::validation(
            "types",
            "required",
            "未给出字段说明，无法按该类型抽取",
        ));
    }
    let requirements = process_requirements(&plans);
    let input = crate::process::ProcessInput {
        operation_id: operation_id.to_string(),
        caller_task_id: caller_task_id.to_string(),
        data_source_id,
        plans,
        requirements,
    };

    let targets = action["targets"].as_array().cloned().unwrap_or_default();
    // 信源名表只取一次：`delivery_snapshot` 内部每条都重读配置目录，
    // 一次 50 条就要读 50 次，耗时随批量线性上涨。
    let names = crate::content::source_names(state).await?;
    let mut raws = Vec::with_capacity(targets.len());
    for target in &targets {
        if let Some(raw) = load_raw_content(state, target, project_id, &names).await? {
            raws.push(raw);
        }
    }
    if raws.is_empty() {
        return Err(ApiError::validation(
            "scope",
            "notReady",
            "范围内没有已保存的原文",
        ));
    }

    let results = crate::process::run(state, &input, &raws).await;

    // 识别结果以不可变版本追加到原文资源上：同一条原文的多次加工各自留档，
    // 旧快照保留。写回不推进、不回退任何采集位置，也不碰已获取标记。
    let mut applied = 0usize;
    for (raw, result) in raws.iter().zip(results.iter()) {
        let Some(package) = &result.package else {
            continue;
        };
        let Some(gate) = &result.gate else {
            continue;
        };
        let mut ops = Vec::new();
        for (index, item) in package.items.iter().enumerate() {
            let Some(verdict) = gate.items.get(index) else {
                continue;
            };
            if !verdict.eligible {
                continue;
            }
            let Some(data) = &item.data else {
                continue;
            };
            ops.push(Op::PutFacet {
                target: Target::Rid(rid_of(&raw.content_id)?),
                kind: FacetKind::Struct,
                variant: Some(item.item_type.clone().unwrap_or_else(|| "article".into())),
                body: Body::Struct {
                    value: data.clone(),
                },
                media_type: Some("application/json".into()),
                lineage: LineageInput {
                    inputs: Vec::new(),
                    params_hash: format!("content-process/{operation_id}"),
                },
            });
        }
        if ops.is_empty() {
            continue;
        }
        let changeset = ChangeSet {
            producer: Producer {
                module: "content-process".into(),
                version: "1".into(),
                config_generation: state.services.config_generation(),
            },
            idempotency_key: Some(format!("process-{operation_id}-{}", raw.content_id)),
            ack: None,
            ops,
        };
        state
            .services
            .strata()
            .apply(changeset, ApplyOpts::default())
            .await
            .map_err(ApiError::from)?;
        applied += 1;
    }
    if applied > 0 {
        state
            .services
            .committer_flush()
            .await
            .map_err(ApiError::from)?;
    }

    // 送达地址取 action 里的接收口：它与启用数据来源时登记的是同一处，
    // 不在此另配一份，否则「谁在收结果」会有两个答案。
    let delivered = deliver_results(state, action, operation_id, &results).await;
    Ok(json!({
        "summary": crate::process::summarize(&results),
        "applied": applied,
        "delivery": delivered,
    }))
}

/// 从请求里取出各类型的抽取声明。
fn process_plans(action: &Value) -> Result<Vec<crate::extraction::ExtractionPlan>, ApiError> {
    let Some(items) = action["types"].as_array() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(fields) = object.get("fields") else {
            continue;
        };
        let plan: crate::extraction::ExtractionPlan = serde_json::from_value(json!({
            "itemType": object.get("type").cloned().unwrap_or(Value::Null),
            "schemaVersion": object.get("schemaVersion").cloned().unwrap_or(Value::Null),
            "fields": fields,
        }))
        .map_err(|error| {
            ApiError::validation("types", "format", format!("fields 无法解析: {error}"))
        })?;
        out.push(plan);
    }
    Ok(out)
}

/// 由抽取声明推出必要字段：声明里出现的键即为该类型本次要求的数据结构。
///
/// 必要字段的最终判定仍在使用方一侧；这里只保证「声明了什么就校验什么」，
/// 不替使用方决定哪些字段是必要的。
fn process_requirements(
    plans: &[crate::extraction::ExtractionPlan],
) -> Vec<crate::processing::ItemRequirement> {
    plans
        .iter()
        .map(|plan| crate::processing::ItemRequirement {
            item_type: plan.item_type.clone(),
            schema_version: plan.schema_version.clone(),
            required_fields: plan.fields.iter().map(|f| f.key.clone()).collect(),
        })
        .collect()
}

/// 读一份已保存原文，转成抽取用的视图。
///
/// 原文有两种形态：页面抓取的 `raw`（正文在 `text`），订阅源与接口的 `struct`
/// （标题与发布时间在 `hints`，摘要在 `summary`）。详情未跟进时 `text` 为空，
/// 加工缺正文留在待审，不得把摘要写入 `text` 冒充全文。
///
/// `names` 由调用方一次取好传入：信源名表对整批是同一份，
/// 每条各自去读配置目录会让耗时随批量线性上涨。
async fn load_raw_content(
    state: &AppState,
    target: &Value,
    project_id: &str,
    names: &std::collections::BTreeMap<String, String>,
) -> Result<Option<crate::process::RawContent>, ApiError> {
    let Some(content_id) = target["contentId"].as_str() else {
        return Ok(None);
    };
    let snapshot =
        crate::content::delivery_snapshot_saved(state, content_id, project_id, names).await?;
    // 结构化条目的原文是它的结构化数据本身：标题、发布时间在 `struct.hints`，
    // 摘要是取到的最完整文字。字段声明里的路径按「提示对象的直接键」书写
    // （`title`、`publishedAt`），因此这里把 `hints` 提到视图的顶层。
    let hints = if target["hints"].is_null() {
        let struct_value = &snapshot["struct"];
        let inner = struct_value.pointer("/hints");
        inner.cloned().unwrap_or_else(|| struct_value.clone())
    } else {
        target["hints"].clone()
    };
    // 正文只取已保存的全文，不把摘要填进 text：否则加工会把摘要标成高确定度正文。
    let text = snapshot["text"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_default();
    Ok(Some(crate::process::RawContent {
        content_id: content_id.to_string(),
        snapshot_id: snapshot["contentId"]
            .as_str()
            .unwrap_or(content_id)
            .to_string(),
        source_id: snapshot["sourceId"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        source_url: snapshot["url"].as_str().unwrap_or_default().to_string(),
        fingerprint: String::new(),
        view: crate::extraction::RawView {
            hints: if hints.is_null() { json!({}) } else { hints },
            body: json!({
                "text": text,
                "title": snapshot["title"],
                "summary": snapshot["summary"],
            }),
            source_url: snapshot["url"].as_str().unwrap_or_default().to_string(),
        },
    }))
}

/// 把加工结果送到使用方接收口。
///
/// 逐条送达：一条失败不影响其它条。接收口返回 2xx 才算成功（阶段 08）；
/// 无论成败都不改动采集位置与已获取标记。
async fn deliver_results(
    state: &AppState,
    action: &Value,
    operation_id: &str,
    results: &[crate::process::ContentResult],
) -> Value {
    let Some(url) = action["ingestUrl"]
        .as_str()
        .filter(|value| !value.is_empty())
    else {
        // 未配置接收口时不假装送达：如实说明，交给调用方补配置。
        return json!({"status": "skipped", "reason": "未配置结果接收口"});
    };
    let endpoint = crate::ingest_delivery::IngestEndpoint {
        url: url.to_string(),
        service_token: action["ingestToken"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    };
    let proxy = state.services.proxy_setting();
    let mut accepted = 0usize;
    let mut failed = Vec::new();
    let total = results.len();
    for (index, result) in results.iter().enumerate() {
        let (Some(package), Some(gate)) = (&result.package, &result.gate) else {
            continue;
        };
        // 全部项都不可送达时跳过请求：发出去也只会被拒，还会让使用方看到无意义的失败。
        if !gate.items.iter().any(|item| item.eligible) {
            failed.push(json!({
                "contentId": result.content_id,
                "reason": result.reason,
            }));
            continue;
        }
        // 幂等键按「任务编号 + 快照 + 项」派生：同一次任务的重试与补取必须命中同一个键，
        // 接收侧才不会把重试当成新的一批。快照编号在同一次任务内可由多条内容共享，
        // 缺了内容维度两个不同的结果包会撞键，第二个被接收侧当成重放丢弃。
        let key = format!(
            "ingest:{}:{}:{}",
            package.caller_task_id, package.snapshot_id, result.content_id
        );
        let headers = crate::ingest_delivery::DeliveryHeaders::for_attempt(
            Some(&package.data_source_id),
            Some(&key),
        );
        match crate::ingest_delivery::deliver(&endpoint, &headers, package, gate, &proxy).await {
            crate::ingest_delivery::DeliveryOutcome::Accepted { .. } => accepted += 1,
            crate::ingest_delivery::DeliveryOutcome::NothingToSend => {
                failed.push(json!({
                    "contentId": result.content_id,
                    "reason": "没有可送达的结果项",
                }));
            }
            crate::ingest_delivery::DeliveryOutcome::Failed { status, reason } => {
                failed.push(json!({
                    "contentId": result.content_id,
                    "status": status,
                    "reason": reason,
                }));
            }
        }
        // 送达阶段占总耗时的大头（每次一次 HTTP 往返），进度按条推进。
        if index % crate::process::PROCESS_CONCURRENCY == 0 {
            let ratio = 0.5 + 0.5 * (index as f64 / total.max(1) as f64);
            crate::operations::progress(state, &operation_id, ratio).await;
        }
    }
    json!({"status": if failed.is_empty() { "accepted" } else { "partial" }, "accepted": accepted, "failed": failed})
}
///
/// 同时给出 `sourceId` 与条目/快照编号时，这些编号必须属于该信源；有不属于的
/// 即整次拒绝，而不是「只做能做的那些」——半途执行会让调用方以为全部生效。
///

/// 有已保存原文的全部内容编号。
///
/// 一次查询取全量，供批量加工时做 O(1) 判断：逐条查每次都要加载一份完整视图，
/// 一批 50 条就是 150 次，在调用方看来就是「点了没反应」。
///
/// 「有已保存原文」包含两种形态：页面抓取落的 `raw` 数据面，
/// 与订阅源/接口落的 `struct` 数据面（`discovery` 变体）。
/// 这批内容里哪些有已保存原文。
///
/// 只查被点名的那几条，不拉全量：库里 facet 已有上万条，每次请求重建一个全集
/// 会让提交耗时随库存增长——调用方看到的是「点了要等半分钟」，而其实只处理几十条。
///
/// 「有已保存原文」包含两种形态：页面抓取落的 `raw` 数据面，
/// 与订阅源/接口落的 `struct` 数据面。只认前者会让订阅源条目全部被判没有原文。
async fn saved_raw_ids(
    state: &AppState,
    wanted: &[Rid],
    source: Option<&str>,
    allowed_sources: Option<&[String]>,
) -> Result<std::collections::HashSet<String>, ApiError> {
    if wanted.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    // 按 rid 集合过滤：一次查询、索引命中，代价与库大小无关。
    // 逐条查每条都要加载一份完整状态视图，几十条就会让提交涨到几十秒。
    let wanted_ids: Vec<Value> = wanted
        .iter()
        .map(|rid| Value::String(rid.to_string()))
        .collect();
    // 归属与项目隔离一并下推到查询里：不属于所给信源、或不在项目可见信源
    // 集合内的条目不在结果里，对调用方表现为「没有已保存原文」——
    // 整批拒绝的语义由此实现，也避免跨项目内容的存在性通过报错泄露。
    let mut predicates = vec![json!({"in": ["rid", wanted_ids]})];
    if let Some(source) = source {
        predicates.push(json!({"eq": ["sourceId", source]}));
    }
    if let Some(sources) = allowed_sources {
        predicates.push(json!({"in": ["sourceId", sources]}));
    }
    let where_expr = if predicates.len() == 1 {
        predicates.remove(0)
    } else {
        json!({"all": predicates})
    };
    let mut ids = std::collections::HashSet::new();
    for kind in [FacetKind::Struct, FacetKind::Raw] {
        let mut query = content_count_query(None, None, None, None, None, kind, None);
        query.r#where = serde_json::from_value(where_expr.clone()).ok();
        let result = state
            .services
            .strata()
            .query(query)
            .await
            .map_err(ApiError::from)?;
        for row in &result.rows {
            let raw = row["rid"].as_str().unwrap_or_default();
            if !raw.is_empty() {
                ids.insert(raw.to_string());
            }
        }
        if ids.len() == wanted.len() {
            break;
        }
    }
    Ok(ids)
}

async fn resolve_process_targets(
    state: &Shared,
    request: &crate::content_process::ProcessRequest,
    project_id: &str,
) -> Result<Vec<Value>, ApiError> {
    let scope = &request.scope;
    let mut out = Vec::new();

    // 先把点名的编号解析成 rid，再按集合查「哪些有已保存原文」。
    // 逐条查每条都要加载一份完整状态视图，一批几十条就会让提交涨到几十秒。
    let mut parsed: Vec<(String, Rid)> = Vec::with_capacity(scope.content_ids.len());
    for content_id in &scope.content_ids {
        let rid = Rid::parse(content_id)
            .map_err(|_| ApiError::validation("contentIds", "format", "内容标识无效"))?;
        parsed.push((content_id.clone(), rid));
    }
    let rids: Vec<Rid> = parsed.iter().map(|(_, rid)| rid.clone()).collect();
    // 项目隔离：点名的条目必须落在当前项目可见的信源集合内，跨项目内容的
    // 存在性不得通过校验报错泄露。
    let owned_sources: Option<Vec<String>> = if parsed.is_empty() {
        None
    } else {
        Some(
            crate::catalog::owned_source_ids(state, project_id)
                .await?
                .into_iter()
                .collect(),
        )
    };
    let saved = saved_raw_ids(
        state,
        &rids,
        scope.source_id.as_deref(),
        owned_sources.as_deref(),
    )
    .await?;

    // 指定条目：逐个确认存在，并在给出信源时确认归属。
    //
    // 指定的条目里只要有一条没有已保存原文，就整次拒绝而不是「只加工能找到的」：
    // 调用方指定的是精确清单，静默少做几条会让它以为全部生效，而漏掉的那几条
    // 恰恰是最需要加工的内容（原文可能写入失败）。
    let mut missing = Vec::new();
    for (content_id, rid) in &parsed {
        // 已保存原文有两种形态：页面抓取落 raw 数据面，订阅源与接口落结构化数据面。
        // 只认 raw 会让订阅源的条目被判「没有已保存原文」——而那恰恰是资讯最主要的来源。
        if !saved.contains(rid.as_str()) {
            missing.push(content_id.clone());
            continue;
        }
        // 归属由信源推导：归属校验已在 saved_raw_ids 的查询过滤里完成
        // （不属于所给信源的条目不在结果集中，即整批拒绝），这里不逐条读。
        let mut target = json!({"contentId": rid.to_string()});
        if let Some(source) = &scope.source_id {
            target["sourceId"] = json!(source);
        }
        out.push(target);
    }
    if !missing.is_empty() {
        return Err(ApiError::validation(
            "contentIds",
            "noSavedRaw",
            format!(
                "以下内容没有已保存的原文，整次不执行：{}（已保存原文共 {} 条）",
                missing.join(", "),
                saved.len()
            ),
        ));
    }

    // 指定快照：快照编号只作为加工依据记录，实际仍读已保存原文。
    let mut missing_snapshots = Vec::new();
    for snapshot_id in &scope.snapshot_ids {
        // 快照须真实存在，否则没有可加工的原文。
        let Ok(version) = snapshot_id.parse::<u64>() else {
            return Err(ApiError::validation(
                "snapshotIds",
                "format",
                "快照标识无效",
            ));
        };
        match snapshot_exists(state, version).await? {
            // 未给出 sourceId 时省略该键：null 的归属字段会被送达包契约整批拒绝。
            true => {
                let mut target = json!({"snapshotId": snapshot_id});
                if let Some(source) = &scope.source_id {
                    target["sourceId"] = json!(source);
                }
                out.push(target);
            }
            false => missing_snapshots.push(snapshot_id.clone()),
        }
    }
    if !missing_snapshots.is_empty() {
        return Err(ApiError::validation(
            "snapshotIds",
            "notFound",
            format!(
                "以下快照不存在，整次不执行：{}",
                missing_snapshots.join(", ")
            ),
        ));
    }

    // 只给信源：对该信源已保存的原文加工（含尚未识别成内容的原始面）。
    if out.is_empty()
        && let Some(source) = &scope.source_id
    {
        for row in crate::content::raw_items(state, source, project_id).await? {
            out.push(json!({"contentId": row["id"], "sourceId": source}));
        }
    }

    Ok(out)
}

/// 快照是否存在。
///
/// 按 seq 分页扫到目标或到底，而不是只扫最近一批：只扫最近若干条会把更早的
/// 快照误判成「不存在」，而调用方据此会以为原文丢了。
async fn snapshot_exists(state: &Shared, version: u64) -> Result<bool, ApiError> {
    const PAGE: u32 = 2_000;
    let mut after = 0u64;
    loop {
        let changes = state
            .services
            .strata()
            .changes(after, Some(PAGE))
            .await
            .map_err(ApiError::from)?;
        if changes.is_empty() {
            return Ok(false);
        }
        if let Some(last) = changes.last() {
            // 目标在本次页内。
            if changes.iter().any(|change| change.snapshot == version) {
                return Ok(true);
            }
            // 本页最后一条已越过目标：目标不存在。
            if last.snapshot >= version {
                return Ok(false);
            }
            after = last.snapshot;
        }
    }
}

async fn create_replay(
    State(state): State<Shared>,
    project: crate::ActiveProject,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let map = util::object(&body)?;
    util::unknown(map, &["snapshotId", "scope", "contentIds"])?;
    let snapshot = util::text(map, "snapshotId")?;
    let scope = util::text(map, "scope")?;
    if !matches!(scope.as_str(), "all" | "failed" | "selected") {
        return Err(ApiError::validation(
            "scope",
            "enum",
            "只支持 all、failed 或 selected",
        ));
    }
    let content_ids = util::optional_strings(map, "contentIds")?.unwrap_or_default();
    if scope == "selected" && content_ids.is_empty() {
        return Err(ApiError::validation(
            "contentIds",
            "required",
            "selected 需要 contentIds",
        ));
    }
    let snapshot_value = snapshot
        .parse::<u64>()
        .map_err(|_| ApiError::validation("snapshotId", "format", "快照标识无效"))?;
    // 快照不存在就没有可回放的版本，直接拒掉，避免后台任务空跑。
    let exists = state
        .services
        .strata()
        .changes(0, Some(2_000))
        .await
        .map_err(ApiError::from)?
        .iter()
        .any(|change| change.snapshot == snapshot_value);
    if !exists {
        return Err(ApiError::not_found(format!("快照 {snapshot_value}")));
    }
    let operation = crate::operations::start(
        &state,
        "content.replay",
        vec![json!({"kind": "snapshot", "id": snapshot})],
        json!({
            "kind": "content.replay",
            "project": project.id(),
            "snapshot": snapshot_value,
            "scope": scope,
            "contentIds": content_ids,
        }),
    )
    .await?;
    Ok(accepted(&operation))
}

pub async fn execute_replay(
    state: &AppState,
    operation_id: &str,
    action: &Value,
) -> Result<Value, ApiError> {
    let snapshot = action["snapshot"].as_u64().unwrap_or(0);
    let scope = action["scope"].as_str().unwrap_or("all");
    let selected: Vec<String> = action["contentIds"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect();
    // 项目隔离：重放只作用于本项目自有信源产出的内容。
    // 项目 → 信源 → 内容 是唯一的归属链，共享信源的内容仍归它所属的那个项目，
    // 所以这里不能用“可见信源”口径，必须用自有口径，否则会跨项目回写。
    let project_id = action["project"]
        .as_str()
        .unwrap_or(crate::projects::DEFAULT_PROJECT_ID);
    let mut allowed: Vec<String> = crate::catalog::owned_source_ids(state, project_id)
        .await?
        .into_iter()
        .collect();
    allowed.sort();
    if allowed.is_empty() {
        return Ok(json!({
            "partial": false,
            "snapshot": snapshot,
            "scope": scope,
            "applied": 0,
            "skipped": 0,
            "note": "当前项目没有自有信源，未重放任何内容。",
        }));
    }
    let spec = StrataQuery {
        from: QueryFrom::Resources,
        r#where: content_where(None, None, Some(&allowed), None),
        has_facets: Vec::new(),
        select: vec![
            SelectItem::Field("rid".into()),
            SelectItem::Field("sourceId".into()),
            SelectItem::Facet(FacetSelector {
                kind: FacetKind::Struct,
                variant: Some("article".into()),
                fields: Vec::new(),
            }),
            SelectItem::Facet(FacetSelector {
                kind: FacetKind::Struct,
                variant: Some("hotlist".into()),
                fields: Vec::new(),
            }),
            SelectItem::Facet(FacetSelector {
                kind: FacetKind::Struct,
                variant: Some("discovery".into()),
                fields: Vec::new(),
            }),
        ],
        expand: Vec::new(),
        search: None,
        as_of: Some(AsOf::Snapshot(snapshot)),
        order_by: Vec::new(),
        limit: Some(200),
        cursor: None,
        include_tombstoned: false,
    };
    let page = state
        .services
        .strata()
        .query(spec)
        .await
        .map_err(ApiError::from)?;
    let mut applied = 0usize;
    let mut skipped = 0usize;
    for row in page.rows {
        // 双保险：即便查询层没跟上，也不会把其他项目的内容写回去。
        let row_source = row["sourceId"].as_str().unwrap_or("");
        if !allowed.iter().any(|id| id == row_source) {
            continue;
        }
        let Some(rid) = row["rid"].as_str().and_then(|value| Rid::parse(value).ok()) else {
            skipped += 1;
            continue;
        };
        if scope == "selected" && !selected.contains(&rid.as_str().to_string()) {
            continue;
        }
        let (variant, value) = if let Some(value) = row.pointer("/struct:article/value") {
            ("article", value.clone())
        } else if let Some(value) = row.pointer("/struct:hotlist/value") {
            ("hotlist", value.clone())
        } else if let Some(value) = row.pointer("/struct:discovery/value") {
            ("discovery", value.clone())
        } else {
            skipped += 1;
            continue;
        };
        let changeset = ChangeSet {
            producer: Producer {
                module: "content-replay".into(),
                version: "1".into(),
                config_generation: state.services.config_generation(),
            },
            idempotency_key: Some(format!("replay-{snapshot}-{}", rid.as_str())),
            ack: None,
            ops: vec![Op::PutFacet {
                target: Target::Rid(rid.clone()),
                kind: FacetKind::Struct,
                variant: Some(variant.into()),
                body: Body::Struct { value },
                media_type: Some("application/json".into()),
                lineage: LineageInput {
                    inputs: Vec::new(),
                    params_hash: format!("replay/{snapshot}"),
                },
            }],
        };
        state
            .services
            .strata()
            .apply(changeset, ApplyOpts::default())
            .await
            .map_err(ApiError::from)?;
        applied += 1;
        if crate::operations::check_cancel(state, operation_id)
            .await
            .is_err()
        {
            break;
        }
    }
    state
        .services
        .committer_flush()
        .await
        .map_err(ApiError::from)?;
    crate::observe::append_event(
        state,
        "content.replay",
        "快照重放完成",
        json!({"snapshot": snapshot, "project": project_id, "applied": applied, "skipped": skipped}),
        crate::observe::Refs::op(operation_id),
    )
    .await?;
    Ok(json!({
        "partial": false,
        "snapshot": snapshot,
        "scope": scope,
        "applied": applied,
        "skipped": skipped,
        "note": "按快照重放当前项目自有信源的结构化字段；未通过的项保留原版本。",
    }))
}

#[cfg(test)]
mod tests {
    use super::{content_where, parse_since};
    use serde_json::json;

    #[test]
    fn since_uses_created_at_gt_and_defaults_to_unfiltered() {
        assert!(content_where(None, None, None, None).is_none());
        let since = "2026-01-02T03:04:05Z";
        let expr = content_where(None, None, None, Some(since)).unwrap();
        assert_eq!(
            serde_json::to_value(expr).unwrap(),
            json!({"gt": ["createdAt", since]})
        );
    }

    #[test]
    fn since_rejects_a_non_rfc3339_value() {
        let error = parse_since(Some("yesterday")).unwrap_err();
        assert_eq!(error.code, "validationFailed");
        assert_eq!(error.field_errors[0].field, "since");
        assert_eq!(error.field_errors[0].code, "format");
        assert!(parse_since(Some("")).is_err());
        assert!(parse_since(Some("   ")).is_err());
        assert!(parse_since(None).unwrap().is_none());
        assert_eq!(
            parse_since(Some(" 2026-01-02T03:04:05Z "))
                .unwrap()
                .as_deref(),
            Some("2026-01-02T03:04:05Z")
        );
    }
}
