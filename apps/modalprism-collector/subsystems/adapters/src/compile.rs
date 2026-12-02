//! 把适配器输出收成变更集。适配器本身不调用写入。

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Map, Value};
use strata_model::{
    Body, ChangeSet, FacetKind, LineageInput, Locator, Op, Producer, Rid, Target, Timestamp,
};

use crate::error::AdapterError;
use crate::model::{Discovery, DraftBody, FacetDraft, LinkDraft, LinkTarget, RenderMode};
use crate::textutil::locator_text;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityHit {
    Absent,
    Live(Rid),
    Tombstone(Rid),
}

pub trait IdentityView: Send + Sync {
    fn lookup(&self, key: &str) -> IdentityHit;
}

#[derive(Debug, Default)]
pub struct MapIdentities {
    pub hits: BTreeMap<String, IdentityHit>,
}

impl IdentityView for MapIdentities {
    fn lookup(&self, key: &str) -> IdentityHit {
        self.hits.get(key).cloned().unwrap_or(IdentityHit::Absent)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Admission {
    pub allow_prefixes: Vec<String>,
    pub deny_prefixes: Vec<String>,
    pub published_after: Option<Duration>,
    pub backfill_limit: Option<u64>,
    pub backfill_max_age: Option<Duration>,
    /// 本次执行的业务时间下界（含）。来自补历史任务的 `since`。
    pub since: Option<Timestamp>,
    /// 本次执行的业务时间上界（含）。来自补历史任务的 `until`。
    pub until: Option<Timestamp>,
    /// 每轮上限：首轮之后每轮只能产出这么多条。
    pub per_run: Option<u64>,
    /// 每日上限：由调度器在派发前检查，这里只做解析。
    pub daily: Option<u64>,
    pub noise: Vec<String>,
}

impl Admission {
    pub fn from_value(value: &Value) -> Result<Self, AdapterError> {
        let allow_prefixes = string_array(value.get("allowUrlPrefixes"))?;
        let deny_prefixes = string_array(value.get("denyUrlPrefixes"))?;
        let noise = string_array(value.get("noise"))?;
        let published_after = optional_duration(value.get("publishedAfter"))?;
        let backfill = value.get("initialBackfill");
        let (backfill_limit, backfill_max_age) = match backfill {
            None => (None, None),
            Some(object) => (
                object
                    .get("limit")
                    .map(|item| {
                        item.as_u64()
                            .ok_or_else(|| AdapterError::config("limit 必须是整数"))
                    })
                    .transpose()?,
                optional_duration(object.get("maxAge"))?,
            ),
        };
        Ok(Self {
            allow_prefixes,
            deny_prefixes,
            published_after,
            backfill_limit,
            backfill_max_age,
            since: optional_timestamp(value.get("since"))?,
            until: optional_timestamp(value.get("until"))?,
            per_run: cap(value.get("perRun"))?,
            daily: cap(value.get("daily"))?,
            noise,
        })
    }
}

/// 可选的业务时间边界（RFC3339）。
///
/// 边界给错时按配置错误拒绝，不做「忽略这一侧」的降级：补历史的范围是操作者
/// 明确给出的，静默放宽会让「按区间取」变成「按默认额度取」——条件看起来生效，
/// 实际没有，而这正是补历史最需要避免的失败形态。
fn optional_timestamp(value: Option<&Value>) -> Result<Option<Timestamp>, AdapterError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let Some(text) = raw.as_str().map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    Timestamp::parse(text)
        .map(Some)
        .map_err(|_| AdapterError::config("since/until 必须是 RFC3339 时间"))
}

/// `{ limit: n }` 形态的上限。未配置时返回 `None`，也就是不限。
fn cap(value: Option<&Value>) -> Result<Option<u64>, AdapterError> {
    let Some(object) = value else {
        return Ok(None);
    };
    let limit = object
        .get("limit")
        .ok_or_else(|| AdapterError::config("limit 必须是整数"))?
        .as_u64()
        .ok_or_else(|| AdapterError::config("limit 必须是整数"))?;
    Ok(Some(limit))
}

#[derive(Clone, Debug)]
pub struct Emitted {
    pub params_hash: String,
    pub draft: FacetDraft,
}

#[derive(Clone, Debug)]
pub struct EmittedDiscovery {
    pub params_hash: String,
    pub item: Discovery,
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub discoveries: Vec<EmittedDiscovery>,
    pub facets: Vec<Emitted>,
    pub links: Vec<(String, LinkDraft)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FollowRequest {
    pub locator: Locator,
    pub accessor: String,
    pub spec: Value,
    pub render: RenderMode,
    pub priority: i32,
    pub identity: String,
    pub needs: Vec<String>,
}

pub struct Compiled {
    pub changeset: ChangeSet,
    pub follows: Vec<FollowRequest>,
    /// 本批是否走到了区间边界。
    ///
    /// 判据：给了 `until` 且本批有被区间排除的条目（有更新的条目）。为真时说明
    /// 这一段已经取完，可以把补齐标记为完成；为假时说明仍可能有余下内容，
    /// 不得显示为已补齐。
    ///
    /// 没有 `until` 时恒为 false：没有上界就没有「走到头」这件事，
    /// 只能靠走到空页判断，而那由取数侧决定。
    pub range_complete: bool,
}

pub struct CompileInput<'a> {
    pub producer: Producer,
    pub batch: Batch,
    pub admission: &'a Admission,
    pub now: Timestamp,
    pub initial: bool,
    pub resource: Option<&'a Rid>,
    /// 没有 rid 时把内容面落到变更集别名上（调用方已先 `Ensure`）。
    pub resource_alias: Option<&'a str>,
    pub origin: Option<&'a Rid>,
    pub identities: &'a dyn IdentityView,
}

pub fn compile(input: CompileInput<'_>) -> Result<Compiled, AdapterError> {
    let CompileInput {
        producer,
        batch,
        admission,
        now,
        initial,
        resource,
        resource_alias,
        origin,
        identities,
    } = input;
    // 内容面的落点：已有资源用 rid，首次采集用别名；两者都没有就是调用方漏了。
    let target = match (resource, resource_alias) {
        (Some(rid), _) => Some(Target::Rid(rid.clone())),
        (None, Some(alias)) => Some(Target::Alias(alias.to_string())),
        (None, None) => None,
    };
    let admitted = admit(&batch.discoveries, admission, now, initial);
    // 区间是否走到边界：给了 `until` 且本批确有被它排除（更新）的条目时成立。
    // 没有 `until` 就没有上界，只能靠取数侧走到空页判断，这里如实返回 false。
    let range_complete = admission.until.is_some_and(|until| {
        batch
            .discoveries
            .iter()
            .any(|item| item.item.hints.published_at.is_some_and(|at| at > until))
    });
    let mut ops = Vec::new();
    let mut follows = Vec::new();
    let mut kept = 0u64;
    let mut new_index = 0u64;
    let limit = if initial {
        admission.backfill_limit.or(admission.per_run)
    } else {
        admission.per_run
    };
    for emitted in admitted {
        if limit.is_some_and(|limit| kept >= limit) {
            break;
        }
        let discovery = &emitted.item;
        match classify(&discovery.identity, identities) {
            Class::Tombstone => continue,
            Class::Existing(rid) => {
                kept += 1;
                ops.push(put_facet(
                    Target::Rid(rid.clone()),
                    &struct_draft(discovery),
                    emitted.params_hash.clone(),
                )?);
                if let Some(dst) = origin.or(resource) {
                    ops.push(Op::Link {
                        src: Target::Rid(rid),
                        rel: "discovered_by".into(),
                        dst: Target::Rid(dst.clone()),
                        attrs: None,
                    });
                }
                record_follow(&mut follows, discovery);
            }
            Class::New => {
                kept += 1;
                let alias = format!("d{new_index}");
                new_index += 1;
                let identity = discovery
                    .identity
                    .first()
                    .cloned()
                    .ok_or_else(|| AdapterError::config("发现缺少身份键"))?;
                ops.push(Op::Ensure {
                    identity,
                    ns: None,
                    labels: BTreeMap::new(),
                    r#as: alias.clone(),
                });
                ops.push(put_facet(
                    Target::Alias(alias.clone()),
                    &struct_draft(discovery),
                    emitted.params_hash.clone(),
                )?);
                for draft in &discovery.materialize {
                    ops.push(put_facet(
                        Target::Alias(alias.clone()),
                        draft,
                        emitted.params_hash.clone(),
                    )?);
                }
                if let Some(dst) = origin.or(resource) {
                    ops.push(Op::Link {
                        src: Target::Alias(alias),
                        rel: "discovered_by".into(),
                        dst: Target::Rid(dst.clone()),
                        attrs: None,
                    });
                }
                record_follow(&mut follows, discovery);
            }
        }
    }
    if (!batch.facets.is_empty() || !batch.links.is_empty()) && target.is_none() {
        return Err(AdapterError::config("内容适配器缺少目标资源"));
    }
    if let Some(target) = target {
        for emitted in &batch.facets {
            ops.push(put_facet(
                target.clone(),
                &emitted.draft,
                emitted.params_hash.clone(),
            )?);
        }
        let mut url_links: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for (hash, link) in &batch.links {
            match &link.target {
                LinkTarget::Url(url) => {
                    url_links
                        .entry(hash.clone())
                        .or_default()
                        .push(serde_json::json!({
                            "rel": link.rel,
                            "target": url,
                            "attrs": link.attrs,
                        }));
                }
                LinkTarget::Rid(dst) => {
                    ops.push(Op::Link {
                        src: target.clone(),
                        rel: link.rel.clone(),
                        dst: Target::Rid(dst.clone()),
                        attrs: link.attrs.clone(),
                    });
                }
            }
        }
        for (hash, links) in url_links {
            ops.push(put_facet(
                target.clone(),
                &FacetDraft {
                    kind: FacetKind::Links,
                    variant: None,
                    body: DraftBody::Struct(Value::Object(Map::from_iter([(
                        "links".into(),
                        Value::Array(links),
                    )]))),
                    media_type: Some("application/json".into()),
                    derived_from: Vec::new(),
                },
                hash,
            )?);
        }
    }
    let changeset = ChangeSet {
        producer,
        idempotency_key: None,
        ack: None,
        ops,
    };
    changeset.validate()?;
    Ok(Compiled {
        changeset,
        follows,
        range_complete,
    })
}

fn record_follow(follows: &mut Vec<FollowRequest>, discovery: &crate::model::Discovery) {
    let crate::model::Follow::Yes {
        accessor,
        accessor_spec,
        render,
        priority,
        needs,
    } = &discovery.follow
    else {
        return;
    };
    let Some(identity) = discovery.identity.first() else {
        return;
    };
    follows.push(FollowRequest {
        locator: discovery.locator.clone(),
        accessor: accessor.clone(),
        spec: accessor_spec.clone(),
        render: *render,
        priority: *priority,
        identity: identity.clone(),
        needs: needs.clone(),
    });
}

enum Class {
    New,
    Existing(Rid),
    Tombstone,
}

fn classify(keys: &[String], identities: &dyn IdentityView) -> Class {
    let mut live = None;
    for key in keys {
        match identities.lookup(key) {
            IdentityHit::Tombstone(_) => return Class::Tombstone,
            IdentityHit::Live(rid) if live.is_none() => live = Some(rid),
            IdentityHit::Live(_) | IdentityHit::Absent => {}
        }
    }
    match live {
        Some(rid) => Class::Existing(rid),
        None => Class::New,
    }
}

fn admit(
    items: &[EmittedDiscovery],
    admission: &Admission,
    now: Timestamp,
    initial: bool,
) -> Vec<EmittedDiscovery> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for emitted in items {
        let item = &emitted.item;
        let text = locator_text(&item.locator);
        if !admission.allow_prefixes.is_empty()
            && !admission
                .allow_prefixes
                .iter()
                .any(|prefix| text.starts_with(prefix))
        {
            continue;
        }
        if admission
            .deny_prefixes
            .iter()
            .any(|prefix| text.starts_with(prefix))
        {
            continue;
        }
        if admission.noise.iter().any(|word| noisy(item, word)) {
            continue;
        }
        if let Some(window) = admission.published_after {
            if let Some(published) = item.hints.published_at {
                if older_than(published, now, window) {
                    continue;
                }
            }
        }
        if initial {
            if let Some(window) = admission.backfill_max_age {
                if let Some(published) = item.hints.published_at {
                    if older_than(published, now, window) {
                        continue;
                    }
                }
            }
        }
        // 区间边界：补历史给出的 since/until 决定本次取哪些条目。
        //
        // 缺业务时间的条目在给了边界时一律不取：无法判断它是否落在区间内，
        // 收下来会让「这一区间已补齐」变成不可核对的结论。没有边界的日常追加
        // 不受影响——订阅源里的条目本来就以发布时间为主序。
        if admission.since.is_some() || admission.until.is_some() {
            let Some(published) = item.hints.published_at else {
                continue;
            };
            if admission.since.is_some_and(|since| published < since) {
                continue;
            }
            if admission.until.is_some_and(|until| published > until) {
                continue;
            }
        }
        let Some(key) = item.identity.first() else {
            continue;
        };
        if seen.contains(key) {
            continue;
        }
        seen.push(key.clone());
        out.push(emitted.clone());
    }
    out
}

fn noisy(item: &Discovery, word: &str) -> bool {
    let word = word.to_ascii_lowercase();
    let title = item
        .hints
        .title
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let summary = item
        .hints
        .summary
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    title.contains(&word) || summary.contains(&word)
}

fn older_than(published: Timestamp, now: Timestamp, window: Duration) -> bool {
    match published.checked_add(window) {
        Ok(limit) => limit < now,
        Err(_) => false,
    }
}

fn struct_draft(discovery: &Discovery) -> FacetDraft {
    let mut hints = Map::new();
    if let Some(title) = &discovery.hints.title {
        hints.insert("title".into(), Value::String(title.clone()));
    }
    if let Some(published) = discovery.hints.published_at {
        if let Ok(value) = serde_json::to_value(published) {
            hints.insert("publishedAt".into(), value);
        }
    }
    if let Some(author) = &discovery.hints.author {
        hints.insert("author".into(), Value::String(author.clone()));
    }
    if let Some(summary) = &discovery.hints.summary {
        hints.insert("summary".into(), Value::String(summary.clone()));
    }
    if let Some(rank) = discovery.hints.rank {
        hints.insert("rank".into(), Value::from(rank));
    }
    if !discovery.hints.extra.is_empty() {
        hints.insert("extra".into(), Value::Object(discovery.hints.extra.clone()));
    }
    FacetDraft {
        kind: FacetKind::Struct,
        variant: Some("discovery".into()),
        body: DraftBody::Struct(serde_json::json!({
            "locator": discovery.locator,
            "identity": discovery.identity,
            "hints": hints,
        })),
        media_type: Some("application/json".into()),
        derived_from: discovery.span.clone().into_iter().collect(),
    }
}

fn put_facet(target: Target, draft: &FacetDraft, params_hash: String) -> Result<Op, AdapterError> {
    let body = match &draft.body {
        DraftBody::Text(text) => Body::Text { text: text.clone() },
        DraftBody::Struct(value) => Body::Struct {
            value: value.clone(),
        },
    };
    Ok(Op::PutFacet {
        target,
        kind: draft.kind.clone(),
        variant: draft.variant.clone(),
        body,
        media_type: draft.media_type.clone(),
        lineage: LineageInput {
            inputs: draft.derived_from.clone(),
            params_hash,
        },
    })
}

fn string_array(value: Option<&Value>) -> Result<Vec<String>, AdapterError> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| AdapterError::config("列表项必须是字符串"))
            })
            .collect(),
        Some(_) => Err(AdapterError::config("字段必须是字符串列表")),
    }
}

fn optional_duration(value: Option<&Value>) -> Result<Option<Duration>, AdapterError> {
    match value {
        None => Ok(None),
        Some(Value::String(text)) => crate::textutil::parse_duration(text)
            .map(Some)
            .ok_or_else(|| AdapterError::config(format!("时长无效: {text}"))),
        Some(_) => Err(AdapterError::config("时长必须是字符串")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Discovery, DiscoveryHints, Follow};

    /// 构造一条带业务时间的发现项，用于验证区间过滤。
    fn emitted(url: &str, published_at: Option<&str>) -> EmittedDiscovery {
        EmittedDiscovery {
            params_hash: "sha256:test".into(),
            item: Discovery {
                locator: Locator::Url {
                    url: url.to_string(),
                },
                identity: vec![format!("url:{url}")],
                hints: DiscoveryHints {
                    title: Some(url.to_string()),
                    published_at: published_at.map(|raw| Timestamp::parse(raw).unwrap()),
                    ..DiscoveryHints::default()
                },
                span: None,
                follow: Follow::No,
                materialize: Vec::new(),
            },
        }
    }

    fn admitted_urls(items: &[EmittedDiscovery], admission: &Admission, now: &str) -> Vec<String> {
        admit(items, admission, Timestamp::parse(now).unwrap(), false)
            .into_iter()
            .map(|item| match &item.item.locator {
                Locator::Url { url } => url.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    /// 给了 `since` 时早于下界的条目不得进入本批。
    ///
    /// 这是补历史「按区间取」的可执行判据：区间条件必须真的参与准入，
    /// 只记进操作动作会让「带了区间、跑了、按默认额度取」看起来正常。
    #[test]
    fn since_excludes_earlier_items() {
        let items = vec![
            emitted("https://example.com/a", Some("2025-01-01T00:00:00Z")),
            emitted("https://example.com/b", Some("2026-01-01T00:00:00Z")),
        ];
        let admission = Admission {
            since: Some(Timestamp::parse("2025-06-01T00:00:00Z").unwrap()),
            ..Admission::default()
        };
        assert_eq!(
            admitted_urls(&items, &admission, "2026-06-01T00:00:00Z"),
            vec!["https://example.com/b"]
        );
    }

    /// 给了 `until` 时晚于上界的条目不得进入本批。
    #[test]
    fn until_excludes_later_items() {
        let items = vec![
            emitted("https://example.com/a", Some("2025-01-01T00:00:00Z")),
            emitted("https://example.com/b", Some("2026-01-01T00:00:00Z")),
        ];
        let admission = Admission {
            until: Some(Timestamp::parse("2025-06-01T00:00:00Z").unwrap()),
            ..Admission::default()
        };
        assert_eq!(
            admitted_urls(&items, &admission, "2026-06-01T00:00:00Z"),
            vec!["https://example.com/a"]
        );
    }

    /// 边界本身取到（闭区间）：补一段「到某日为止」的历史时，
    /// 恰好落在边界那天的条目不能被漏掉。
    #[test]
    fn range_bounds_are_inclusive() {
        let items = vec![
            emitted("https://example.com/start", Some("2025-01-01T00:00:00Z")),
            emitted("https://example.com/end", Some("2025-12-31T00:00:00Z")),
        ];
        let admission = Admission {
            since: Some(Timestamp::parse("2025-01-01T00:00:00Z").unwrap()),
            until: Some(Timestamp::parse("2025-12-31T00:00:00Z").unwrap()),
            ..Admission::default()
        };
        assert_eq!(
            admitted_urls(&items, &admission, "2026-06-01T00:00:00Z").len(),
            2
        );
    }

    /// 给了边界时，缺业务时间的条目不取：无法判断它是否落在区间内，
    /// 收下来会让「这一区间已补齐」变成不可核对的结论。
    #[test]
    fn items_without_business_time_are_excluded_when_range_given() {
        let items = vec![
            emitted("https://example.com/a", None),
            emitted("https://example.com/b", Some("2025-08-01T00:00:00Z")),
        ];
        let admission = Admission {
            since: Some(Timestamp::parse("2025-01-01T00:00:00Z").unwrap()),
            ..Admission::default()
        };
        assert_eq!(
            admitted_urls(&items, &admission, "2026-06-01T00:00:00Z"),
            vec!["https://example.com/b"]
        );
    }

    /// 没有区间时，缺业务时间的条目照常进入日常追加。
    #[test]
    fn no_range_keeps_items_without_published_at() {
        let items = vec![
            emitted("https://example.com/a", None),
            emitted("https://example.com/b", Some("2025-08-01T00:00:00Z")),
        ];
        assert_eq!(
            admitted_urls(&items, &Admission::default(), "2026-06-01T00:00:00Z").len(),
            2
        );
    }

    /// 区间从声明里读出来；空串与缺省等价，不当作边界。
    #[test]
    fn admission_reads_since_and_until() {
        let admission = Admission::from_value(&serde_json::json!({
            "since": "2025-01-01T00:00:00Z",
            "until": "2025-12-31T00:00:00Z",
        }))
        .unwrap();
        assert!(admission.since.is_some());
        assert!(admission.until.is_some());

        let blank = Admission::from_value(&serde_json::json!({
            "since": "  ",
            "until": "",
        }))
        .unwrap();
        assert!(blank.since.is_none(), "空白不是边界");
        assert!(blank.until.is_none());
    }

    /// 边界格式不对时按配置错误拒绝，不做「忽略这一侧」的降级：
    /// 静默放宽会把「按区间取」变成「按默认额度取」。
    #[test]
    fn malformed_bounds_are_rejected() {
        let error = Admission::from_value(&serde_json::json!({"since": "2025-01-01"}))
            .expect_err("非 RFC3339 应拒绝");
        assert!(error.to_string().contains("RFC3339"), "{error}");
    }

    /// limit 走准入的回填额度：本次任务给的条数上限要压过声明里的默认值。
    #[test]
    fn admission_limit_comes_from_initial_backfill() {
        let admission = Admission::from_value(&serde_json::json!({
            "initialBackfill": {"limit": 5},
        }))
        .unwrap();
        assert_eq!(admission.backfill_limit, Some(5));
    }

    fn compiled_range_complete(items: &[EmittedDiscovery], admission: &Admission) -> bool {
        let identities = MapIdentities::default();
        compile(CompileInput {
            producer: Producer {
                module: "adapter/test".into(),
                version: "1".into(),
                config_generation: 1,
            },
            batch: Batch {
                discoveries: items.to_vec(),
                facets: Vec::new(),
                links: Vec::new(),
            },
            admission,
            now: Timestamp::parse("2026-06-01T00:00:00Z").unwrap(),
            initial: false,
            resource: None,
            resource_alias: None,
            origin: None,
            identities: &identities,
        })
        .expect("编译成功")
        .range_complete
    }

    /// 给了 `until` 且本批有更新的条目时，这一段已走到边界。
    #[test]
    fn range_complete_when_batch_has_items_beyond_until() {
        let items = vec![
            emitted("https://example.com/a", Some("2025-06-01T00:00:00Z")),
            emitted("https://example.com/b", Some("2026-01-01T00:00:00Z")),
        ];
        let admission = Admission {
            until: Some(Timestamp::parse("2025-12-31T00:00:00Z").unwrap()),
            ..Admission::default()
        };
        assert!(compiled_range_complete(&items, &admission));
    }

    /// 全批都在区间内时不算走完：可能还有更新的条目没取到。
    #[test]
    fn range_incomplete_when_every_item_is_inside() {
        let items = vec![emitted(
            "https://example.com/a",
            Some("2025-06-01T00:00:00Z"),
        )];
        let admission = Admission {
            until: Some(Timestamp::parse("2025-12-31T00:00:00Z").unwrap()),
            ..Admission::default()
        };
        assert!(!compiled_range_complete(&items, &admission));
    }

    /// 没有 `until` 就没有「走到头」可言：恒为 false，不冒充已补齐。
    #[test]
    fn range_complete_is_false_without_until() {
        let items = vec![emitted(
            "https://example.com/a",
            Some("2025-06-01T00:00:00Z"),
        )];
        let admission = Admission {
            since: Some(Timestamp::parse("2025-01-01T00:00:00Z").unwrap()),
            ..Admission::default()
        };
        assert!(!compiled_range_complete(&items, &admission));
    }
}
