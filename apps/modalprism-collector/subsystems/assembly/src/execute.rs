//! 执行一个已租约的任务。访问器产出信封，空 pipeline 写成 raw facet。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use accessors::{
    AccessContext, AccessError, AccessHints, AccessRequest, Accessor, Session, SessionPool,
};
use accessors_builtin::{BrowserAccessor, MoliCommand, by_id};
use adapters::processor as processors;
use adapters::{
    Admission, DetectorChoice, FollowRequest, Mount, PartBytes, Registry, empty_identities,
    parse_pipeline, run, source_view,
};
use async_trait::async_trait;
use bytes::Bytes;
use config::Snapshot;
use planner::{Classified, Quality, ReceiptBody, TaskSuccess};
use serde_json::{Map, Value};
use strata_model::{
    AccessTask, Body, ErrorClass, FacetKind, IdentityKey, LineageInput, Locator, Op, PartRole,
    Producer, QueueName, RawEnvelope, Rid, SourceId, Target, TaskId, TaskReason, Timestamp,
};

use crate::stage::{DiskStaging, read_part};
use crate::transport::{EgressGw, PaidGw};

pub struct FetchState {
    pub snapshot: Arc<Snapshot>,
    pub egress: Arc<EgressGw>,
    pub paid: Arc<PaidGw>,
    pub staging_dir: PathBuf,
    pub proxy: String,
    pub browser: PathBuf,
    pub timeout: std::time::Duration,
    /// 结构化识别引擎（RawPrism）。未装载时采集按基础检测降级。
    pub prism: Option<Arc<dyn adapters::Prism>>,
    /// 作业事件出口：原文/规整就绪、失败与取消在此广播。
    pub events: crate::events::EventBus,
}

pub(crate) struct NoSession;

#[async_trait]
impl SessionPool for NoSession {
    async fn get(&self, _profile: &str) -> Result<Session, accessors::AccessError> {
        Err(accessors::AccessError::new(ErrorClass::Config, "session"))
    }
}

pub(crate) struct FollowWork {
    pub task: AccessTask,
    pub identity: String,
    pub needs: Vec<String>,
}

pub(crate) struct Fetched {
    pub success: TaskSuccess,
    pub follows: Vec<FollowWork>,
    pub max_fetches: usize,
}

/// `fetch` 与 `fetch_batched` 共用的准备段：解析访问器、管道与出站策略，构造请求上下文。
pub(crate) struct PreparedFetch {
    pub module: Value,
    pub pipeline: Value,
    pub initial: bool,
    pub max_fetches: usize,
    pub request: AccessRequest,
    pub context: AccessContext,
    pub accessor: Box<dyn Accessor>,
    pub source_proxy: egress::ProxySetting,
    pub egress_policy: egress::Policy,
}

pub(crate) async fn prepare_fetch(
    state: &FetchState,
    task: &strata_model::AccessTask,
    cursor: Option<Value>,
    _resource: Option<&Rid>,
) -> Result<PreparedFetch, Classified> {
    let module = state
        .snapshot
        .modules
        .get(task.source_id.as_str())
        .cloned()
        .ok_or_else(|| classified(ErrorClass::Config, "config"))?;
    let accessor_id = if task.reason == TaskReason::Follow {
        task.accessor.as_str()
    } else {
        module
            .pointer("/access/accessor")
            .and_then(Value::as_str)
            .unwrap_or(task.accessor.as_str())
    };
    let implementation = state
        .snapshot
        .modules
        .get(accessor_id)
        .and_then(|item| item.get("implementation"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let accessor = open_accessor(implementation, &state.browser, &state.proxy)?;
    let source_policy = module
        .get("policy")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let accessor_policy = state
        .snapshot
        .modules
        .get(accessor_id)
        .and_then(|item| item.get("policy"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let policy = config::overlay_system_policy(&state.snapshot.system, &source_policy);
    let egress_policy = crate::transport::policy_from(&state.snapshot.system, &source_policy);
    let paid_policy = crate::transport::call_policy_from(&state.snapshot.system, &accessor_policy);
    let source_proxy = egress::setting_of(&policy);
    let spec = if task.spec.is_object() {
        task.spec.clone()
    } else {
        Value::Object(Map::new())
    };
    let initial = cursor.is_none();
    let request = AccessRequest {
        task_id: task.task_id.clone(),
        source_id: task.source_id.clone(),
        locator: task.locator.clone(),
        spec,
        cursor,
        hints: AccessHints::default(),
        policy: Arc::new(policy),
        deadline: Instant::now() + state.timeout,
    };
    let context = AccessContext {
        egress: Arc::new(crate::transport::BoundEgress {
            inner: Arc::clone(&state.egress),
            policy: egress_policy.clone(),
        }),
        paid: Arc::new(crate::transport::BoundPaid {
            inner: Arc::clone(&state.paid),
            policy: paid_policy,
        }),
        sessions: Arc::new(NoSession),
        staging: Arc::new(DiskStaging {
            dir: state.staging_dir.clone(),
        }),
        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let pipeline = if let Some(override_pipeline) = task
        .pipeline
        .as_ref()
        .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
    {
        // 任务级管道覆盖（计划/once 声明）优先于信源声明。
        override_pipeline.clone()
    } else {
        module
            .get("pipeline")
            .cloned()
            .unwrap_or(Value::Array(Vec::new()))
    };
    let max_fetches = detail_budget(&module);
    // 记录一次取数的跟进预算。这是唯一计算处，因此日志也只在这里打：
    // 预算为 0 时跟进不会生成，而配置是否被读到只有这一处能回答。
    tracing::info!(
        task = %task.task_id,
        source = task.source_id.as_str(),
        max_fetches,
        "取数跟进预算"
    );
    Ok(PreparedFetch {
        module,
        pipeline,
        initial,
        max_fetches,
        request,
        context,
        accessor,
        source_proxy,
        egress_policy,
    })
}

/// 单批处理：一条（页）信封 → 管道 ops。与 `fetch` 的整批路径共用同一套回退语义。
/// 采集位置的推进界线与批内封口判断。`bound` 为最后一条实际写入原文的
/// 信封序号（遇写不进原文的条目即冻结，见 `raw_ops` / `append_raw_ops`）。
/// 返回该信封的续取游标，以及本批是否前缀完整（末尾没有写不进原文的
/// 条目）。前缀不完整时，本批界线之后的任何游标——包括后续批次的——
/// 都不得再越过本批尚未写入原文的内容。
fn bound_cursor(envelopes: &[RawEnvelope], bound: Option<usize>) -> (Option<Value>, bool) {
    let complete = match bound {
        Some(index) => index + 1 == envelopes.len(),
        None => envelopes.is_empty(),
    };
    let cursor = bound
        .and_then(|index| envelopes.get(index))
        .and_then(|envelope| envelope.cursor_candidate.clone());
    (cursor, complete)
}

async fn process_batch(
    state: &FetchState,
    task: &strata_model::AccessTask,
    module: &Value,
    pipeline: &Value,
    initial: bool,
    resource: Option<&Rid>,
    envelopes: &[RawEnvelope],
) -> Result<(Vec<Op>, Vec<FollowRequest>, Option<Value>, bool, bool), Classified> {
    if pipeline.as_array().is_some_and(Vec::is_empty) || pipeline.is_null() {
        match adapted_ops(
            state,
            task,
            module,
            envelopes,
            &default_pipeline(task.reason),
            initial,
            resource,
        )
        .await
        {
            Ok(result) => {
                let (mut ops, follows, range_complete) = result;
                // 适配成功不等于原文已落库：按批处理时，适配成功的内容同样须由程序
                // 写入原文快照；写不进原文的信封不会冒充一次成功保存。
                let last_raw = append_raw_ops(&mut ops, task, envelopes)?;
                let (cursor, complete) = bound_cursor(envelopes, last_raw);
                Ok((ops, follows, cursor, complete, range_complete))
            }
            Err(error) => {
                // 采集不因适配失败而中断：退回「只存原文」，失败原因留运行日志。
                tracing::warn!(task = %task.task_id, error = %error.message, "管道适配失败，退回只存原文");
                let (ops, last_raw) = raw_ops(envelopes)?;
                let (cursor, complete) = bound_cursor(envelopes, last_raw);
                Ok((ops, Vec::new(), cursor, complete, false))
            }
        }
    } else {
        match adapted_ops(state, task, module, envelopes, pipeline, initial, resource).await {
            Ok(result) => {
                let (mut ops, follows, range_complete) = result;
                let last_raw = append_raw_ops(&mut ops, task, envelopes)?;
                let (cursor, complete) = bound_cursor(envelopes, last_raw);
                Ok((ops, follows, cursor, complete, range_complete))
            }
            Err(error) => {
                // 适配失败退回「只存原文」，不把整次采集判为失败。
                //
                // 原文此时已经抓到：丢弃整条结果等于「因为抽不出正文而假装没采到」。
                // 实际撞到的是识别引擎用 XML 解析器处理 HTML，页面里一个裸 `&`
                // 就让整批条目消失，只留下无正文的原文占位。
                // 与未声明管道的分支保持同一行为。
                tracing::warn!(task = %task.task_id, error = %error.message, "批式适配失败，退回只存原文");
                let (ops, last_raw) = raw_ops(envelopes)?;
                let (cursor, complete) = bound_cursor(envelopes, last_raw);
                Ok((ops, Vec::new(), cursor, complete, false))
            }
        }
    }
}

/// 按批流式执行：每页信封 → ops → 立即经 `sink` 提交（apply + 该批游标）。
/// 驻留内存不超过当前页 + 固定缓冲；返回的 TaskSuccess `ops_committed=true`、
/// `ops` 为空，`succeed` 只做节奏记账，不重复提交。
pub async fn fetch_batched(
    state: &FetchState,
    task: &strata_model::AccessTask,
    cursor: Option<Value>,
    resource: Option<Rid>,
    sink: &(dyn planner::BatchCommit + Send + Sync),
) -> Result<Fetched, Classified> {
    let prepared = prepare_fetch(state, task, cursor, resource.as_ref()).await?;
    let PreparedFetch {
        module,
        pipeline,
        initial,
        max_fetches,
        request,
        context,
        accessor,
        source_proxy,
        egress_policy,
    } = prepared;
    let deadline = request.deadline;
    let mut batch_ops = BatchOpsCommit {
        state,
        task,
        module: &module,
        pipeline: &pipeline,
        initial,
        resource: resource.as_ref(),
        sink,
        new_resources: 0,
        follow_requests: Vec::new(),
        last: None,
        last_raw_cursor: None,
        sealed: false,
        range_complete: false,
    };
    crate::transport::REQUEST_DEADLINE
        .scope(
            deadline,
            crate::transport::SOURCE_PROXY.scope(
                source_proxy,
                crate::transport::EGRESS_POLICY.scope(
                    egress_policy,
                    accessor.access_batched(request, &context, &mut batch_ops),
                ),
            ),
        )
        .await
        .map_err(from_access)?;
    let BatchOpsCommit {
        new_resources,
        follow_requests,
        last,
        last_raw_cursor,
        range_complete,
        ..
    } = batch_ops;
    let follows = if allows_follow(task.reason) && max_fetches > 0 {
        follow_tasks(task, &follow_requests)?
    } else {
        Vec::new()
    };
    let success = TaskSuccess {
        ops: Vec::new(),
        // 结算游标同样以最后一条实际写入原文的信封为界，不按页末游标推进。
        cursor: last_raw_cursor,
        receipt: match &last {
            Some(envelope) => receipt_of(&state.paid, envelope).await?,
            None => None,
        },
        quality: Quality::Ok,
        selector_miss: false,
        blocked: false,
        ttl: last.as_ref().and_then(|item| item.signals.ttl),
        retry_after: last.as_ref().and_then(|item| item.signals.retry_after),
        cache_max_age: last.as_ref().and_then(|item| item.signals.cache_max_age),
        expires: None,
        new_resources,
        render_level: last
            .as_ref()
            .and_then(|item| item.transport.render_level)
            .map(render_name)
            .map(str::to_string),
        cost: 0,
        adapters: Vec::new(),
        follows: Vec::new(),
        ops_committed: true,
        range_complete,
    };
    Ok(Fetched {
        success,
        follows,
        max_fetches,
    })
}

/// 每批回调实现：一条信封即一批。适配 → 计数 → 提交，回调返回后本页内存可丢弃。
struct BatchOpsCommit<'a> {
    state: &'a FetchState,
    task: &'a strata_model::AccessTask,
    module: &'a Value,
    pipeline: &'a Value,
    initial: bool,
    resource: Option<&'a Rid>,
    sink: &'a (dyn planner::BatchCommit + Send + Sync),
    new_resources: u64,
    follow_requests: Vec<FollowRequest>,
    last: Option<RawEnvelope>,
    /// 跨批累积：最后一条实际写入原文的信封的续取游标。结算游标以此收口，
    /// 不得越过原文尚未写入的内容。
    last_raw_cursor: Option<Value>,
    /// 封口：某批内出现写不进原文的条目后，其后任何批次的游标都不得越过
    /// 该条，采集位置就此停住；原文照常只追加写入。
    sealed: bool,
    /// 跨批累积：任一批走到了区间上界即视为本次执行已走完该区间。
    range_complete: bool,
}

/// 批式提交的游标决定：返回本次应提交给 sink 的游标。`last_raw_cursor` 与
/// `sealed` 跨批累积。本批前缀不完整（批内有写不进原文的条目）时，先以本批
/// 界线游标收口，然后封口——后续批次即使写入原文，也只提交 None，不再推进。
fn batch_commit_cursor(
    last_raw_cursor: &mut Option<Value>,
    sealed: &mut bool,
    raw_cursor: Option<Value>,
    prefix_complete: bool,
) -> Option<Value> {
    if *sealed {
        return None;
    }
    if raw_cursor.is_some() {
        *last_raw_cursor = raw_cursor.clone();
    }
    if !prefix_complete {
        *sealed = true;
    }
    raw_cursor
}

#[async_trait]
impl accessors::BatchHandler for BatchOpsCommit<'_> {
    async fn batch(
        &mut self,
        envelopes: Vec<RawEnvelope>,
        // 页末续取游标不再直接采用：提交与结算游标一律以本批最后一条实际写入
        // 原文的信封为界，避免越过同批中原文尚未成功写入的内容。
        _cursor: Option<Value>,
    ) -> Result<(), AccessError> {
        self.state.events.raw_ready(self.task, envelopes.len());
        let result = process_batch(
            self.state,
            self.task,
            self.module,
            self.pipeline,
            self.initial,
            self.resource,
            &envelopes,
        )
        .await;
        self.initial = false;
        let (ops, follow_requests, raw_cursor, prefix_complete, range_complete) =
            result.map_err(|error| AccessError::new(error.class, error.message))?;
        // 任一批走到区间上界即视为本次执行已走完该区间：补历史可能分多批，
        // 只看最后一批会把「前面已经越过上界」误判为未补齐。
        self.range_complete |= range_complete;
        self.state.events.normalized_ready(self.task, ops.len());
        self.follow_requests.extend(follow_requests);
        self.new_resources += ops
            .iter()
            .filter(|op| matches!(op, Op::Ensure { .. }))
            .count() as u64;
        if let Some(envelope) = envelopes.last() {
            self.last = Some(envelope.clone());
        }
        // 提交游标以本批最后一条实际写入原文的信封为界；本批内尚有未写入
        // 原文的条目时先收口再封口，其后批次不再推进采集位置。
        let commit_cursor = batch_commit_cursor(
            &mut self.last_raw_cursor,
            &mut self.sealed,
            raw_cursor,
            prefix_complete,
        );
        self.sink
            .commit(ops, commit_cursor)
            .await
            .map_err(|error| AccessError::new(ErrorClass::Transient, error.message))
    }
}

pub async fn fetch(
    state: &FetchState,
    task: &strata_model::AccessTask,
    cursor: Option<Value>,
    resource: Option<Rid>,
) -> Result<Fetched, Classified> {
    let prepared = prepare_fetch(state, task, cursor, resource.as_ref()).await?;
    let deadline = prepared.request.deadline;
    let envelopes = crate::transport::REQUEST_DEADLINE
        .scope(
            deadline,
            crate::transport::SOURCE_PROXY.scope(
                prepared.source_proxy.clone(),
                crate::transport::EGRESS_POLICY.scope(
                    prepared.egress_policy.clone(),
                    prepared
                        .accessor
                        .access(prepared.request.clone(), &prepared.context),
                ),
            ),
        )
        .await
        .map_err(from_access)?;
    // 原文就绪：浏览器取数与详情跟页与普通任务一样在此广播 raw.ready。
    state.events.raw_ready(task, envelopes.len());
    let module = &prepared.module;
    let pipeline = &prepared.pipeline;
    let initial = prepared.initial;
    let (ops, follow_requests, last_raw_cursor, range_complete) =
        if pipeline.as_array().is_some_and(Vec::is_empty) || pipeline.is_null() {
            // 未声明管道不等于放弃解析：默认交给智能适配器（识别可用时按区域切分），
            // 失败再退回「只存原文」，采集不因适配失败而中断。
            match adapted_ops(
                state,
                task,
                module,
                &envelopes,
                &default_pipeline(task.reason),
                initial,
                resource.as_ref(),
            )
            .await
            {
                Ok(result) => (result.0, result.1, None, result.2),
                Err(_) => {
                    let (ops, last_raw) = raw_ops(&envelopes)?;
                    let cursor = last_raw
                        .and_then(|index| envelopes.get(index))
                        .and_then(|envelope| envelope.cursor_candidate.clone());
                    (ops, Vec::new(), cursor, false)
                }
            }
        } else {
            // 显式声明了管道：适配失败同样退回「只存原文」，与未声明管道的分支
            // 保持同一行为。
            //
            // 原实现用 `?` 把错误直接抛出，后果是整次采集被判失败——原文其实已经
            // 抓到并写入，却因适配器抽不出正文而丢弃整条结果。实际撞到的是：
            // 识别引擎用 XML 解析器处理 HTML，页面里一个裸 `&` 就让整批条目消失，
            // 只留下无正文的原文占位。适配失败是「这一步没做成」，不是「这次没采到」。
            match adapted_ops(
                state,
                task,
                module,
                &envelopes,
                pipeline,
                initial,
                resource.as_ref(),
            )
            .await
            {
                Ok(result) => (result.0, result.1, None, result.2),
                Err(error) => {
                    tracing::warn!(
                        task = %task.task_id,
                        error = %error.message,
                        "管道适配失败，退回只存原文"
                    );
                    let (ops, last_raw) = raw_ops(&envelopes)?;
                    let cursor = last_raw
                        .and_then(|index| envelopes.get(index))
                        .and_then(|envelope| envelope.cursor_candidate.clone());
                    (ops, Vec::new(), cursor, false)
                }
            }
        };
    // 规整就绪：管道产出数据面之后广播 normalized.ready。
    state.events.normalized_ready(task, ops.len());
    let max_fetches = prepared.max_fetches;
    // 记录预算与实际产出：跟进不生成时，需要能区分「没声明预算」
    // 与「适配器没产出」这两种完全不同的原因。
    tracing::info!(
        task = %task.task_id,
        source = task.source_id.as_str(),
        reason = ?task.reason,
        max_fetches,
        follow_requests = follow_requests.len(),
        "跟进预算与请求数"
    );
    let follows = if allows_follow(task.reason) && max_fetches > 0 {
        follow_tasks(task, &follow_requests)?
    } else {
        Vec::new()
    };
    if follow_requests.is_empty() && allows_follow(task.reason) && max_fetches > 0 {
        // 适配器没有产出任何跟进请求，而任务本身允许跟进：说明列表阶段的
        // 条目被判成「自带全文」或「视频页」。这条日志用于区分两种情况——
        // 否则只能看到「没有跟进任务」，无从判断是配置、适配器还是页面形态。
        tracing::warn!(
            task = %task.task_id,
            source = task.source_id.as_str(),
            max_fetches,
            "适配器未产出跟进请求"
        );
    }
    let new_resources = ops
        .iter()
        .filter(|op| matches!(op, Op::Ensure { .. }))
        .count() as u64;
    let last = envelopes.last();
    let success = TaskSuccess {
        ops,
        // 结算游标以最后一条实际写入原文的信封为界；本执行没有原文写入时为
        // None，runner 侧不会推进采集位置。
        cursor: last_raw_cursor,
        receipt: match last {
            Some(envelope) => receipt_of(&state.paid, envelope).await?,
            None => None,
        },
        quality: Quality::Ok,
        selector_miss: false,
        blocked: false,
        ttl: last.and_then(|item| item.signals.ttl),
        retry_after: last.and_then(|item| item.signals.retry_after),
        cache_max_age: last.and_then(|item| item.signals.cache_max_age),
        expires: None,
        new_resources,
        render_level: last
            .and_then(|item| item.transport.render_level)
            .map(render_name)
            .map(str::to_string),
        cost: 0,
        adapters: Vec::new(),
        follows: Vec::new(),
        ops_committed: false,
        range_complete,
    };
    Ok(Fetched {
        success,
        follows,
        max_fetches,
    })
}

fn render_name(level: strata_model::RenderLevel) -> &'static str {
    match level {
        strata_model::RenderLevel::L0 => "L0",
        strata_model::RenderLevel::L1 => "L1",
        strata_model::RenderLevel::L2 => "L2",
        strata_model::RenderLevel::L3 => "L3",
        strata_model::RenderLevel::L4 => "L4",
    }
}

pub(crate) fn open_accessor(
    implementation: &str,
    browser: &std::path::Path,
    proxy: &str,
) -> Result<Box<dyn Accessor>, Classified> {
    let Some(name) = implementation.strip_prefix("builtin:") else {
        return Err(classified(ErrorClass::Config, "implementation"));
    };
    if name == "browser" {
        return Ok(Box::new(BrowserAccessor::new(
            MoliCommand {
                program: browser.to_path_buf(),
            },
            proxy,
        )));
    }
    by_id(name).ok_or_else(|| classified(ErrorClass::Config, "implementation"))
}

pub(crate) async fn inbound_ops(
    state: &FetchState,
    source_id: &str,
    module: &Value,
    envelopes: &[RawEnvelope],
) -> Result<Vec<Op>, Classified> {
    let source_id =
        SourceId::new(source_id).map_err(|_| classified(ErrorClass::Config, "config"))?;
    let accessor = module
        .pointer("/access/accessor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let channel = module
        .pointer("/access/locator/channel")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let task = strata_model::AccessTask {
        task_id: TaskId::new(format!("push-{source_id}"))
            .map_err(|_| classified(ErrorClass::Config, "config"))?,
        source_id,
        plan_id: None,
        accessor,
        locator: Locator::PushChannel { channel },
        spec: Value::Object(Map::new()),
        reason: TaskReason::Manual,
        priority: 0,
        queue: QueueName::Push,
        lease_until: Timestamp::now(),
        attempt: 1,
        batch_key: None,
        pipeline: None,
        vectorize: false,
        single_locator: false,
        // 推送入口不参与信源采集位置的推进，按日常追加轨道记录。
        track: strata_model::Track::Forward,
        // 推送是外部推来的单条内容，没有区间条件。
        since: None,
        until: None,
        limit: None,
        generation: state.snapshot.generation,
    };
    let pipeline = module
        .get("pipeline")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    if pipeline.as_array().is_some_and(Vec::is_empty) || pipeline.is_null() {
        let mut ops = match adapted_ops(
            state,
            &task,
            module,
            envelopes,
            &default_pipeline(task.reason),
            false,
            None,
        )
        .await
        {
            Ok((ops, _, _)) => ops,
            Err(_) => raw_ops(envelopes)?.0,
        };
        stamp_source(&mut ops, task.source_id.as_str());
        Ok(ops)
    } else {
        adapted_ops(state, &task, module, envelopes, &pipeline, false, None)
            .await
            .map(|(ops, _, _)| ops)
    }
}

/// 未声明管道时的默认管道：发现阶段用智能发现，跟进（详情）阶段用智能拆分。
fn default_pipeline(reason: TaskReason) -> Value {
    let adapter = if reason == TaskReason::Follow {
        "adapter/smart-content"
    } else {
        "adapter/smart-discover"
    };
    serde_json::json!([{ "run": [adapter] }])
}

/// 返回 ops 与最后一条实际写入原文的信封序号：采集位置只能推进到该条为止，
/// 不得越过同批中原文尚未写入的内容。
fn raw_ops(envelopes: &[RawEnvelope]) -> Result<(Vec<Op>, Option<usize>), Classified> {
    let mut ops = Vec::new();
    // 推进界线：最后一条实际写入原文的信封序号。一旦遇到写不进原文的条目
    // （无 Document 部分或无法定位身份）即冻结：其后即使有信封写入了原文，
    // 界线也不得越过前面尚未写入原文的内容。
    let mut bound = None;
    let mut sealed = false;
    for (index, envelope) in envelopes.iter().enumerate() {
        let Some(part) = envelope
            .parts
            .iter()
            .find(|part| part.role == PartRole::Document)
        else {
            sealed = true;
            continue;
        };
        let located = envelope
            .final_locator
            .clone()
            .unwrap_or_else(|| envelope.locator.clone());
        let Some(identity) = document_identity(&located) else {
            sealed = true;
            continue;
        };
        if !sealed {
            bound = Some(index);
        }
        IdentityKey::parse(&identity).map_err(|_| classified(ErrorClass::Permanent, "identity"))?;
        let alias = format!("p{index}");
        ops.push(Op::Ensure {
            identity,
            ns: None,
            labels: BTreeMap::new(),
            r#as: alias.clone(),
        });
        ops.push(Op::PutFacet {
            target: Target::Alias(alias),
            kind: FacetKind::Raw,
            variant: None,
            body: Body::Staged {
                part: part.bytes.clone(),
            },
            media_type: Some(part.media_type.clone()),
            lineage: LineageInput {
                inputs: Vec::new(),
                params_hash: "raw".into(),
            },
        });
    }
    Ok((ops, bound))
}

/// 适配成功后补写原文：按批处理时，适配成功的内容同样须由程序写入原文快照。
/// 取文语义与 `raw_ops` 一致（Document 部分、Staged body、按定位符身份落资源），
/// 但与适配产物合入同一变更集：身份已 Ensure 的复用其别名，未 Ensure 的以独立
/// 别名补 Ensure，避免与 `p0`/`d{n}` 等别名冲突。无法定位身份的信封跳过——
/// 不编造原文，也不以派生内容代替原文；同一身份只补一份。
/// 返回推进界线：最后一条实际写入原文的信封序号。一旦遇到写不进原文的信封
/// （无 Document 部分、无法定位身份或别名冲突）即冻结，其后写入的原文不再
/// 前移界线——采集位置不得越过尚未写入原文的内容。同一身份在批内重复出现
/// 不算空隙（该内容已写入）。
fn append_raw_ops(
    ops: &mut Vec<Op>,
    task: &strata_model::AccessTask,
    envelopes: &[RawEnvelope],
) -> Result<Option<usize>, Classified> {
    let mut alias_of_identity: BTreeMap<String, String> = BTreeMap::new();
    let mut used_aliases: BTreeSet<String> = BTreeSet::new();
    let mut raw_written: BTreeSet<String> = BTreeSet::new();
    let mut bound = None;
    let mut sealed = false;
    for op in ops.iter() {
        if let Op::Ensure { identity, r#as, .. } = op {
            alias_of_identity.insert(identity.clone(), r#as.clone());
            used_aliases.insert(r#as.clone());
        }
    }
    for (index, envelope) in envelopes.iter().enumerate() {
        let Some(part) = envelope
            .parts
            .iter()
            .find(|part| part.role == PartRole::Document)
        else {
            sealed = true;
            continue;
        };
        let located = envelope
            .final_locator
            .clone()
            .unwrap_or_else(|| envelope.locator.clone());
        let Some(identity) = document_identity(&located) else {
            sealed = true;
            continue;
        };
        IdentityKey::parse(&identity).map_err(|_| classified(ErrorClass::Permanent, "identity"))?;
        let alias = match alias_of_identity.get(&identity) {
            Some(alias) => alias.clone(),
            None => {
                let alias = format!("raw{index}");
                if !used_aliases.insert(alias.clone()) {
                    sealed = true;
                    continue;
                }
                alias_of_identity.insert(identity.clone(), alias.clone());
                let mut labels = BTreeMap::new();
                labels.insert("source".to_string(), task.source_id.as_str().to_string());
                ops.push(Op::Ensure {
                    identity: identity.clone(),
                    ns: None,
                    labels,
                    r#as: alias.clone(),
                });
                alias
            }
        };
        if raw_written.insert(identity) {
            ops.push(Op::PutFacet {
                target: Target::Alias(alias),
                kind: FacetKind::Raw,
                variant: None,
                body: Body::Staged {
                    part: part.bytes.clone(),
                },
                media_type: Some(part.media_type.clone()),
                lineage: LineageInput {
                    inputs: Vec::new(),
                    params_hash: "raw".into(),
                },
            });
        }
        if !sealed {
            // 重复身份的内容已在本批写入（就是前一条本身），前缀无空隙，
            // 界线同样前移。不前移的话，最后一条若是重复项（置顶项、双发），
            // 本批被封口，下一轮从同一位置重取同一页，永久卡住。
            bound = Some(index);
        }
    }
    Ok(bound)
}

/// 文档身份键：URL 与接口按 `url:`，推送频道按 `ext:push:`。
///
/// 查询类定位器没有可用的去重键，返回 None：宁可不建资源，也不编造一个跨轮次不稳定的键。
fn document_identity(locator: &Locator) -> Option<String> {
    match locator {
        Locator::Url { url } => Some(format!("url:{url}")),
        Locator::ApiEndpoint { endpoint } => Some(format!("url:{endpoint}")),
        Locator::PushChannel { channel } => Some(format!("ext:push:{channel}")),
        Locator::Query { .. } => None,
    }
}

/// R1–R3：把 pipeline 里的 `binding: "binding/x"` 引用在运行期展开为内联步骤。
///
/// 信源只声明「用哪个绑定」，不再内嵌可执行 spec；绑定的适配器与装配参数（`params`，
/// 回退 `spec`）在此从快照取出。条件（`when`）、`for`、`after` 仍留在引用侧，绑定只承载
/// 装配。展开不改动信源字节——`config_hash` 已在 R11.1 排除 pipeline/binding，故迁移不抖动。
/// 绑定缺失 / 无 adapter 视为配置错误（`check` 已在落盘期挡住悬空引用，这里是运行期兜底）。
fn expand_pipeline_bindings(pipeline: &Value, snapshot: &Snapshot) -> Result<Value, Classified> {
    let Some(steps) = pipeline.as_array() else {
        return Ok(pipeline.clone());
    };
    // 没有绑定引用时原样返回，保证旧内联 pipeline 行为逐字节不变。
    if !steps
        .iter()
        .any(|step| step.get("binding").and_then(Value::as_str).is_some())
    {
        return Ok(pipeline.clone());
    }
    let mut out = Vec::with_capacity(steps.len());
    for step in steps {
        let Some(obj) = step.as_object() else {
            out.push(step.clone());
            continue;
        };
        let Some(binding_id) = obj.get("binding").and_then(Value::as_str) else {
            out.push(step.clone());
            continue;
        };
        let binding = snapshot
            .modules
            .get(binding_id)
            .ok_or_else(|| classified(ErrorClass::Config, format!("绑定不存在: {binding_id}")))?;
        let adapter_id = binding
            .get("adapter")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                classified(
                    ErrorClass::Config,
                    format!("绑定缺少 adapter: {binding_id}"),
                )
            })?;
        let params = binding
            .get("params")
            .filter(|value| value.is_object())
            .or_else(|| binding.get("spec").filter(|value| value.is_object()))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let mut expanded = Map::new();
        for key in ["when", "for", "after"] {
            if let Some(value) = obj.get(key) {
                expanded.insert(key.to_string(), value.clone());
            }
        }
        expanded.insert(
            "run".into(),
            Value::Array(vec![Value::String(adapter_id.to_string())]),
        );
        let mut spec = Map::new();
        spec.insert(adapter_id.to_string(), params);
        expanded.insert("spec".into(), Value::Object(spec));
        out.push(Value::Object(expanded));
    }
    Ok(Value::Array(out))
}

async fn adapted_ops(
    state: &FetchState,
    task: &strata_model::AccessTask,
    module: &Value,
    envelopes: &[RawEnvelope],
    pipeline: &Value,
    initial: bool,
    resource: Option<&Rid>,
) -> Result<(Vec<Op>, Vec<FollowRequest>, bool), Classified> {
    let pipeline = expand_pipeline_bindings(pipeline, &state.snapshot)?;
    let rules =
        parse_pipeline(&pipeline).map_err(|error| classified(error.class(), error.to_string()))?;
    let mut parts = Vec::new();
    for envelope in envelopes {
        for part in &envelope.parts {
            let bytes = read_part(&state.staging_dir, &part.bytes).map_err(from_access)?;
            parts.push(PartBytes {
                part_id: part.part_id.clone(),
                role: part.role.clone(),
                declared: part.media_type.clone(),
                charset: part.charset.clone(),
                bytes: Bytes::from(bytes),
                facet: None,
            });
        }
    }
    let mut specs = Map::new();
    for (id, item) in &state.snapshot.modules {
        if item.get("kind").and_then(Value::as_str) == Some("adapter") {
            if let Some(spec) = item.get("spec").cloned() {
                specs.insert(id.clone(), spec);
            }
        }
    }
    let admission = Admission::from_value(&merged_admission(&state.snapshot, task, module))
        .map_err(|error| classified(error.class(), error.to_string()))?;    let prism = state.prism.clone();
    let detector = if prism.is_some() {
        DetectorChoice::Prism
    } else {
        DetectorChoice::Basic
    };
    // 首次采集还没有 rid：先 Ensure 一份文档资源（别名 p0），内容面与链接面落到该别名上。
    let (resource_alias, ensure) = match (resource, document_identity(&task.locator)) {
        (Some(_), _) | (None, None) => (None, None),
        (None, Some(identity)) => (
            Some("p0".to_string()),
            Some(Op::Ensure {
                identity,
                ns: None,
                labels: BTreeMap::new(),
                r#as: "p0".into(),
            }),
        ),
    };
    // 内容处理器挂载在 run() 消耗 rules 之前抽取；只在管道声明了 content-processor
    // 挂载时运行。确定性抽取仍留在适配器层；处理器只对数据面追加派生片段，
    // 不改写原始片段与原始信封。
    let mounts = processor_mounts(&rules);
    let output = run(
        &Registry::builtins_with(prism.clone()),
        adapters::RunRequest {
            parts,
            pipeline: rules,
            reason: task.reason,
            source: source_view(task.source_id.as_str(), accessor_of(task, module).as_str())
                .map_err(|error| classified(error.class(), error.to_string()))?,
            resource: resource.cloned(),
            resource_alias,
            origin: None,
            locator: task.locator.clone(),
            detector,
            admission,
            now: strata_model::Timestamp::now(),
            initial,
            producer: Producer {
                module: "runner".into(),
                version: "1".into(),
                config_generation: task.generation,
            },
            specs,
            identities: empty_identities(),
            prism,
        },
    )
    .await
    .map_err(|error| classified(error.class(), error.to_string()))?;
    let mut ops = output.changeset.ops;
    // 别名要先于落到它上面的数据面进入变更集。
    if let Some(ensure) = ensure {
        ops.insert(0, ensure);
    }
    // 内容处理器与因子：只对数据面追加派生片段，不改写原始片段与原始信封。
    // text-filter 走文本单元，ocr 走暂存图片单元，factor 走测度；未挂载的类别不跑。
    let (factor_mounts, processor_mounts): (Vec<Mount>, Vec<Mount>) = mounts
        .into_iter()
        .partition(|mount| mount.id.starts_with("factor/"));
    if !processor_mounts.is_empty() {
        let mut memo = processors::Memo::new();
        let mut derived_count = 0usize;
        let (ocr_mounts, text_mounts): (Vec<Mount>, Vec<Mount>) = processor_mounts
            .into_iter()
            .partition(|mount| mount.id == "content-processor/ocr");
        if !text_mounts.is_empty() {
            let (derived, _) = processors::apply(&ops, &text_mounts, &mut memo)
                .map_err(|error| classified(error.class(), error.to_string()))?;
            derived_count += derived.len();
            ops.extend(derived);
        }
        if !ocr_mounts.is_empty() {
            let staging_dir = state.staging_dir.clone();
            let resolve = move |sha: &str, size: u64| -> Option<std::path::PathBuf> {
                let path = staging_dir.join(sha);
                // 与 read_part 同款校验：存在且尺寸一致才交给识别引擎。
                std::fs::metadata(&path)
                    .ok()
                    .filter(|meta| meta.len() == size)
                    .map(|_| path)
            };
            // 引擎按挂载构造：程序路径取 spec 的 `program`（缺省 PATH 上的 tesseract），
            // 找不到引擎时明确报配置错误，不静默降级。spec 先校验，工厂里不再失败。
            for mount in &ocr_mounts {
                processors::TesseractOcr::from_spec(&mount.spec)
                    .map_err(|error| classified(error.class(), error.to_string()))?;
            }
            let engine_of = |mount: &Mount| -> Box<dyn processors::OcrEngine> {
                // 校验已通过，构造不会失败。
                Box::new(
                    processors::TesseractOcr::from_spec(&mount.spec)
                        .expect("ocr 挂载 spec 已前置校验"),
                )
            };
            let (derived, _) =
                processors::apply_ocr(&ops, &ocr_mounts, &mut memo, &engine_of, &resolve)
                    .map_err(|error| classified(error.class(), error.to_string()))?;
            derived_count += derived.len();
            ops.extend(derived);
        }
        state.events.processed_ready(task, derived_count);
    }
    // 因子（测度）：只在管道显式挂载 factor/ 时运行，未挂载时热路径到此为止。
    // as-of 取信封声明取回时间（transport.started_at，RFC3339 带偏移），不读运行墙钟；
    // once 与计划任务一样内联执行确定性测度，不存在等待问题。
    if !factor_mounts.is_empty() {
        let as_of = envelopes
            .iter()
            .map(|envelope| envelope.transport.started_at)
            .max()
            .map(|timestamp| {
                timestamp
                    .to_rfc3339()
                    .map_err(|error| classified(ErrorClass::Permanent, error.to_string()))
            })
            .transpose()?;
        let factor_mounts: Vec<adapters::FactorMount> = factor_mounts
            .into_iter()
            .map(|mount| adapters::FactorMount {
                id: mount.id,
                spec: mount.spec,
            })
            .collect();
        let mut memo = adapters::FactorMemo::new();
        let (derived, _) =
            adapters::apply_factors(&ops, &factor_mounts, &mut memo, as_of.as_deref())
                .map_err(|error| classified(error.class(), error.to_string()))?;
        let factor_count = derived.len();
        ops.extend(derived);
        state.events.factor_ready(task, factor_count);
    }
    stamp_source(&mut ops, task.source_id.as_str());
    Ok((ops, output.follows, output.range_complete))
}

/// 从管道规则里抽取 content-processor 挂载：run 与 run_if_accepts 都算挂载，
/// 有效参数取规则 `spec` 里按组件 id 的覆盖（可能为空对象/缺省）。
/// 适配器调度已把这些 id 排除（见 adapters::route::push_ids），这里单独成遍。
fn processor_mounts(rules: &[adapters::Rule]) -> Vec<Mount> {
    let mut mounts = Vec::new();
    for rule in rules {
        for id in rule.run.iter().chain(rule.probe.iter()) {
            // content-processor 与 factor 都由执行层单独成遍，适配器调度已排除。
            if !id.starts_with("content-processor/") && !id.starts_with("factor/") {
                continue;
            }
            let spec = rule
                .spec
                .get(id)
                .cloned()
                .unwrap_or_else(|| Value::Object(Map::new()));
            // 同一规则内重复挂载同一组件只取一次：有效参数相同，执行期也会按输入哈希跳过。
            if mounts
                .iter()
                .any(|mount: &Mount| mount.id == *id && mount.spec == spec)
            {
                continue;
            }
            mounts.push(Mount {
                id: id.clone(),
                spec,
            });
        }
    }
    mounts
}

/// 给 `Ensure` 补 `source` 标签。
///
/// 内容身份用 url/ext，跨信源去重，来源因此不属于身份键；网关把该标签落成
/// `resources.source_id`，内容库才能按项目可见信源过滤。已有标签不覆盖：同一 URL
/// 被多个信源采集时归属首个写入者。
fn stamp_source(ops: &mut [Op], source: &str) {
    for op in ops {
        if let Op::Ensure { labels, .. } = op {
            labels
                .entry("source".to_string())
                .or_insert_with(|| source.to_string());
        }
    }
}

fn accessor_of(task: &AccessTask, module: &Value) -> String {
    if task.reason == TaskReason::Follow {
        return task.accessor.clone();
    }
    module
        .pointer("/access/accessor")
        .and_then(Value::as_str)
        .unwrap_or(task.accessor.as_str())
        .to_string()
}

/// 找到任务所属计划的 `quota`（计划化后额度不再写在信源上）。
fn plan_quota(snapshot: &Snapshot, task: &AccessTask) -> Option<Value> {
    let plan_id = task.plan_id.as_deref()?;
    snapshot
        .modules
        .get(plan_id)?
        .get("quota")
        .cloned()
        .filter(|value| !value.is_null())
}

/// 回灌计划额度到 `Admission` 输入：`quota.perRunItems → initialBackfill.limit`、
/// `quota.maxAge → initialBackfill.maxAge`，使迁出信源的回填/时间窗治理仍在执行侧生效。
/// 信源若仍自带 `initialBackfill`（未迁移），保持不变。
fn merged_admission(snapshot: &Snapshot, task: &AccessTask, module: &Value) -> Value {
    let mut admission = module
        .get("admission")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let Some(map) = admission.as_object_mut() else {
        return admission;
    };
    // 回填额度只在信源没自带时由计划额度补；本次任务的区间与上限始终生效，
    // 因为那是操作者为这一次明确给出的范围，不该被长期声明吃掉。
    if !map.contains_key("initialBackfill") {
        if let Some(quota) = plan_quota(snapshot, task) {
            let per_run = quota.get("perRunItems").cloned().filter(|v| !v.is_null());
            let max_age = quota.get("maxAge").cloned().filter(|v| !v.is_null());
            if per_run.is_some() || max_age.is_some() {
                let mut backfill = Map::new();
                if let Some(limit) = per_run {
                    backfill.insert("limit".into(), limit);
                }
                if let Some(age) = max_age {
                    backfill.insert("maxAge".into(), age);
                }
                map.insert("initialBackfill".into(), Value::Object(backfill));
            }
        }
    }
    apply_task_limit(map, task);
    apply_task_range(map, task);
    admission
}

/// 把本次任务的条目上限写进准入：`limit` 覆盖声明里的回填额度。
///
/// 区间（`since`/`until`）另由 [`apply_task_range`] 写入，因为即使在信源自带
/// `initialBackfill` 的分支里也要生效，两者分开处理。
fn apply_task_limit(map: &mut Map<String, Value>, task: &strata_model::AccessTask) {
    let Some(limit) = task.limit else {
        return;
    };
    let mut backfill = map
        .get("initialBackfill")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    backfill.insert("limit".into(), Value::from(limit));
    map.insert("initialBackfill".into(), Value::Object(backfill));
}

/// 把本次任务的业务时间区间写进准入。
///
/// 不写进 `initialBackfill`：那个字段只在首轮生效，而补历史可能连续多轮。
/// 区间对本次执行的每一批都生效，所以单独两个键。
fn apply_task_range(map: &mut Map<String, Value>, task: &strata_model::AccessTask) {
    if let Some(since) = task.since.as_deref().filter(|text| !text.trim().is_empty()) {
        map.insert("since".into(), Value::from(since));
    }
    if let Some(until) = task.until.as_deref().filter(|text| !text.trim().is_empty()) {
        map.insert("until".into(), Value::from(until));
    }
}

/// 该缘由的任务是否应生成跟进（详情页）任务。
///
/// 判据是「这次执行取回的是列表页，正文在详情页上」：
///   - `Schedule`：周期采集，列表→详情；
///   - `Manual`：使用方下达的采集（含平台的任务下达与「按指定网址取一次」），
///     同样从列表开始，正文同样在详情页。原先只认 `Schedule`，后果是
///     平台下发的手动采集**永远拿不到正文**——采集成功、入库正文只有摘要，
///     两侧都不报错。手动触发不该比周期调度拿到更差的内容；
///   - `Detail`：详情任务自身取回的页面若仍是列表（分页），继续跟进。
///
/// 补历史（backfill）任务在入队时已带 `Detail` 缘由的详情跟进，
/// 不经本函数重复展开。
///
/// `Follow` 自身不再产生下一层跟进（避免自我复制）；
/// `RenderUpgrade` / `Replay` 的目标已经是详情页或既有快照，不产生新跟进。
fn allows_follow(reason: strata_model::TaskReason) -> bool {
    matches!(
        reason,
        strata_model::TaskReason::Schedule
            | strata_model::TaskReason::Manual
            | strata_model::TaskReason::Detail
    )
}

fn detail_budget(module: &Value) -> usize {
    let Some(steps) = module.get("pipeline").and_then(Value::as_array) else {
        return 0;
    };
    let mut max = 0u64;
    for step in steps {
        let Some(spec) = step.get("spec").and_then(Value::as_object) else {
            continue;
        };
        for value in spec.values() {
            if let Some(count) = value.pointer("/detail/maxFetches").and_then(Value::as_u64) {
                max = max.max(count);
            }
        }
    }
    usize::try_from(max).unwrap_or(0)
}

fn follow_tasks(
    task: &AccessTask,
    follows: &[FollowRequest],
) -> Result<Vec<FollowWork>, Classified> {
    let mut out = Vec::new();
    for follow in follows {
        if follow.needs.is_empty() {
            continue;
        }
        let seq = FOLLOW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let task_id = TaskId::new(format!("t_follow_{seq}"))
            .map_err(|_| classified(ErrorClass::Permanent, "identity"))?;
        out.push(FollowWork {
            task: AccessTask {
                task_id,
                source_id: task.source_id.clone(),
                plan_id: task.plan_id.clone(),
                accessor: follow.accessor.clone(),
                locator: follow.locator.clone(),
                spec: follow.spec.clone(),
                reason: TaskReason::Follow,
                priority: 20,
                queue: QueueName::Free,
                lease_until: Timestamp::now(),
                attempt: 0,
                batch_key: None,
                pipeline: None,
                vectorize: false,
                single_locator: false,
                // 跟随页是同一次采集的延续，沿用父任务的轨道。
                track: task.track,
                // 区间也沿用父任务：跟随页里的条目同属本次范围，换一套边界会
                // 让同一次补历史的各页收进不同区间的条目。
                since: task.since.clone(),
                until: task.until.clone(),
                limit: None,
                generation: task.generation,
            },
            identity: follow.identity.clone(),
            needs: follow.needs.clone(),
        });
    }
    Ok(out)
}

static FOLLOW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

async fn receipt_of(
    paid: &PaidGw,
    envelope: &RawEnvelope,
) -> Result<Option<ReceiptBody>, Classified> {
    let Some(id) = envelope.transport.receipt_id.as_ref() else {
        return Ok(None);
    };
    let Some((service, logical_key)) = paid
        .stored_receipt(id.as_str())
        .await
        .map_err(from_access)?
    else {
        return Err(classified(ErrorClass::Transient, "unknown-receipt"));
    };
    Ok(Some(ReceiptBody {
        id: id.as_str().to_string(),
        service,
        logical_key,
    }))
}

fn from_access(error: accessors::AccessError) -> Classified {
    Classified {
        class: error.class,
        message: error.message,
        retry_after: None,
        retry_at: error.retry_at,
    }
}

fn classified(class: ErrorClass, message: impl Into<String>) -> Classified {
    Classified {
        class,
        message: message.into(),
        retry_after: None,
        retry_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 一条按日常追加下达的最小任务，供准入合并的用例使用。
    fn admission_task(url: &str) -> strata_model::AccessTask {
        strata_model::AccessTask {
            task_id: strata_model::TaskId::new("t_range").unwrap(),
            source_id: strata_model::SourceId::new("source/demo").unwrap(),
            plan_id: None,
            accessor: "accessor/http".into(),
            locator: strata_model::Locator::Url {
                url: url.into(),
            },
            spec: Value::Object(Map::new()),
            reason: strata_model::TaskReason::Manual,
            priority: 0,
            queue: strata_model::QueueName::Free,
            lease_until: strata_model::Timestamp::now(),
            attempt: 0,
            batch_key: None,
            pipeline: None,
            vectorize: false,
            single_locator: false,
            track: strata_model::Track::Backfill,
            since: None,
            until: None,
            limit: None,
            generation: 1,
        }
    }

    /// 区间条件必须进入准入：只记在操作动作里会让「带了区间、跑了、按默认额度取」
    /// 看起来正常，而这正是补历史最需要避免的静默失效。
    #[test]
    fn task_range_reaches_the_admission() {
        let snapshot = snapshot_with(Vec::new());
        let mut task = admission_task("https://example.com/feed");
        task.since = Some("2025-01-01T00:00:00Z".into());
        task.until = Some("2025-12-31T00:00:00Z".into());
        task.limit = Some(10);
        let module = json!({"admission": {}});
        let admission = Admission::from_value(&merged_admission(&snapshot, &task, &module))
            .expect("准入可解析");
        assert_eq!(
            admission.since,
            Some(Timestamp::parse("2025-01-01T00:00:00Z").unwrap())
        );
        assert_eq!(
            admission.until,
            Some(Timestamp::parse("2025-12-31T00:00:00Z").unwrap())
        );
        assert_eq!(admission.backfill_limit, Some(10));
    }

    /// 信源声明自带 initialBackfill 时，本次任务的区间与上限仍要生效：
    /// 那是操作者为这一次明确给出的范围，不该被长期声明吃掉。
    #[test]
    fn task_range_overrides_declared_initial_backfill() {
        let snapshot = snapshot_with(Vec::new());
        let mut task = admission_task("https://example.com/feed");
        task.since = Some("2025-06-01T00:00:00Z".into());
        task.limit = Some(3);
        let module = json!({"admission": {"initialBackfill": {"limit": 500}}});
        let admission = Admission::from_value(&merged_admission(&snapshot, &task, &module))
            .expect("准入可解析");
        assert!(admission.since.is_some());
        assert_eq!(admission.backfill_limit, Some(3), "本次上限应压过声明");
    }

    /// 没有区间时准入不带边界：日常追加不受影响。
    #[test]
    fn daily_task_has_no_range() {
        let snapshot = snapshot_with(Vec::new());
        let task = admission_task("https://example.com/feed");
        let module = json!({"admission": {}});
        let admission = Admission::from_value(&merged_admission(&snapshot, &task, &module))
            .expect("准入可解析");
        assert!(admission.since.is_none());
        assert!(admission.until.is_none());
    }

    fn snapshot_with(modules: Vec<(String, Value)>) -> Snapshot {
        Snapshot {
            generation: 1,
            system: json!({}),
            modules: modules.into_iter().collect(),
            origins: Default::default(),
        }
    }

    /// R1–R3：绑定引用被展开为对适配器的内联步骤，params 成为 spec overlay。
    #[test]
    fn expands_binding_reference() {
        let snapshot = snapshot_with(vec![(
            "binding/feed".into(),
            json!({
                "kind": "binding",
                "adapter": "adapter/json-list",
                "params": {"items": "/data", "url": "link"}
            }),
        )]);
        let pipeline = json!([{ "binding": "binding/feed", "for": "follow" }]);
        let expanded = expand_pipeline_bindings(&pipeline, &snapshot).unwrap();
        let step = &expanded[0];
        assert_eq!(
            step["run"].as_array().unwrap()[0],
            json!("adapter/json-list")
        );
        assert_eq!(step["spec"]["adapter/json-list"]["items"], json!("/data"));
        assert_eq!(step["for"], json!("follow"));
        assert!(step.get("binding").is_none(), "展开后不应残留 binding 引用");
    }

    /// 无绑定引用时原样返回，保证旧内联 pipeline 逐字节不变。
    #[test]
    fn leaves_inline_pipeline_untouched() {
        let snapshot = snapshot_with(Vec::new());
        let pipeline =
            json!([{"run": ["adapter/html-list"], "spec": {"adapter/html-list": {"item": "a"}}}]);
        let expanded = expand_pipeline_bindings(&pipeline, &snapshot).unwrap();
        assert_eq!(expanded, pipeline);
    }

    /// 悬空绑定引用是配置错误（落盘期 check 已拦截，这里是运行期兜底）。
    #[test]
    fn missing_binding_is_config_error() {
        let snapshot = snapshot_with(Vec::new());
        let pipeline = json!([{ "binding": "binding/ghost" }]);
        assert!(expand_pipeline_bindings(&pipeline, &snapshot).is_err());
    }

    /// 挂载抽取：run 与 run_if_accepts 都算挂载，spec 按组件 id 覆盖；
    /// 同一规则内重复挂载同一组件去重。adapter 组件不进挂载。
    /// content-processor 与 factor 都被抽取，由执行层分流。
    #[test]
    fn processor_mounts_extracted_from_rules() {
        let rules = parse_pipeline(&json!([
            {
                "run": ["adapter/html-list", "content-processor/text-filter"],
                "run_if_accepts": ["content-processor/text-filter"],
                "spec": {"content-processor/text-filter": {"minLength": 3}}
            },
            {"run": ["content-processor/text-filter"]},
            {"run": ["factor/text-density"], "spec": {"factor/text-density": {"band": "x"}}},
            {"run": ["factor/ghost"]}
        ]))
        .unwrap();
        let mounts = processor_mounts(&rules);
        assert_eq!(
            mounts.len(),
            4,
            "三条规则各取挂载（spec 不同）+ 未知因子挂载"
        );
        assert!(mounts.iter().any(|mount| mount.id == "factor/text-density"));
        let factor = mounts
            .iter()
            .find(|mount| mount.id == "factor/text-density")
            .expect("因子挂载应被抽取");
        assert_eq!(factor.spec["band"], "x");
        // 只有 adapter 组件时不产生挂载：未挂载不跑，不进默认热路径。
        let adapter_only = parse_pipeline(&json!([{"run": ["adapter/html-list"]}])).unwrap();
        assert!(processor_mounts(&adapter_only).is_empty());
    }

    /// 按批处理时适配成功的内容仍须写入原文快照：与适配产物合并后，
    /// 已 Ensure 的身份复用别名落 Raw；新身份补 Ensure（带 source 标签）；
    /// 没有 Document 部分就不编造原文。
    #[test]
    fn adapted_batch_still_writes_raw_snapshot() {
        use strata_model::{PartRef, RawPart, Transport};

        fn document_envelope(url: &str, bytes: &[u8]) -> RawEnvelope {
            RawEnvelope {
                envelope_id: strata_model::EnvelopeId::new("env-1").unwrap(),
                locator: Locator::Url { url: url.into() },
                final_locator: None,
                transport: Transport {
                    protocol: "https".into(),
                    status: Some(200),
                    headers: Vec::new(),
                    started_at: Timestamp::now(),
                    duration: std::time::Duration::from_secs(1),
                    bytes_in: bytes.len() as u64,
                    not_modified: false,
                    render_level: None,
                    engine: None,
                    receipt_id: None,
                },
                parts: vec![RawPart {
                    part_id: strata_model::PartId::new("part-1").unwrap(),
                    role: PartRole::Document,
                    media_type: "text/html".into(),
                    charset: None,
                    locator: None,
                    bytes: PartRef::from_bytes(bytes),
                    meta: Map::new(),
                }],
                cursor_candidate: None,
                signals: Default::default(),
            }
        }

        fn test_task(locator: &str) -> strata_model::AccessTask {
            strata_model::AccessTask {
                task_id: TaskId::new("t1").unwrap(),
                source_id: SourceId::new("src/blog").unwrap(),
                plan_id: None,
                accessor: "http".into(),
                locator: Locator::Url {
                    url: locator.into(),
                },
                spec: Value::Object(Map::new()),
                reason: TaskReason::Manual,
                priority: 0,
                queue: QueueName::Push,
                lease_until: Timestamp::now(),
                attempt: 1,
                batch_key: None,
                pipeline: None,
                vectorize: false,
                single_locator: false,
                track: strata_model::Track::Forward,
                since: None,
                until: None,
                limit: None,
                generation: 1,
            }
        }

        // 身份已被适配产物 Ensure（别名 p0）：原文落到同一资源，不重复 Ensure。
        let task = test_task("https://example.com/a");
        let mut ops = vec![Op::Ensure {
            identity: "url:https://example.com/a".into(),
            ns: None,
            labels: BTreeMap::new(),
            r#as: "p0".into(),
        }];
        append_raw_ops(
            &mut ops,
            &task,
            &[document_envelope("https://example.com/a", b"html")],
        )
        .unwrap();
        assert_eq!(ops.len(), 2, "不应重复 Ensure");
        assert!(matches!(
            &ops[1],
            Op::PutFacet {
                kind: FacetKind::Raw,
                target: Target::Alias(alias),
                body: Body::Staged { .. },
                ..
            } if alias == "p0"
        ));

        // 身份未 Ensure：补 Ensure（独立别名，避免与 p0/d{n} 冲突）后再落 Raw。
        let mut ops = Vec::new();
        let envelope = document_envelope("https://example.com/b", b"html");
        append_raw_ops(&mut ops, &task, std::slice::from_ref(&envelope)).unwrap();
        assert_eq!(ops.len(), 2);
        assert!(matches!(
            &ops[0],
            Op::Ensure { r#as, labels, .. } if r#as == "raw0"
                && labels.get("source").map(String::as_str) == Some("src/blog")
        ));
        assert!(matches!(
            &ops[1],
            Op::PutFacet {
                kind: FacetKind::Raw,
                target: Target::Alias(alias),
                ..
            } if alias == "raw0"
        ));

        // 没有 Document 部分就不编造原文。
        let mut envelope = document_envelope("https://example.com/c", b"html");
        envelope.parts.clear();
        let mut ops = Vec::new();
        append_raw_ops(&mut ops, &task, std::slice::from_ref(&envelope)).unwrap();
        assert!(ops.is_empty(), "无 Document 部分时不得写入任何内容");
    }

    /// 一批里既有已写入原文的内容、也有尚未写入原文的内容（无 Document 部分或
    /// 无法定位身份）时，采集位置的推进界线必须停在最后一条实际写入原文的信封，
    /// 不得按页末游标越过未写入的条目（阶段 04 冻结约定）。
    #[test]
    fn mixed_batch_bounds_raw_write_index() {
        use strata_model::{PartRef, RawPart, Transport};

        fn envelope_with(url: &str, document: bool, cursor: Value) -> RawEnvelope {
            let parts = if document {
                vec![RawPart {
                    part_id: strata_model::PartId::new("part-1").unwrap(),
                    role: PartRole::Document,
                    media_type: "text/html".into(),
                    charset: None,
                    locator: None,
                    bytes: PartRef::from_bytes(b"html"),
                    meta: Map::new(),
                }]
            } else {
                Vec::new()
            };
            RawEnvelope {
                envelope_id: strata_model::EnvelopeId::new("env-1").unwrap(),
                locator: Locator::Url { url: url.into() },
                final_locator: None,
                transport: Transport {
                    protocol: "https".into(),
                    status: Some(200),
                    headers: Vec::new(),
                    started_at: Timestamp::now(),
                    duration: std::time::Duration::from_secs(1),
                    bytes_in: 4,
                    not_modified: false,
                    render_level: None,
                    engine: None,
                    receipt_id: None,
                },
                parts,
                cursor_candidate: Some(cursor),
                signals: Default::default(),
            }
        }

        // 第二条无法写入（无 Document 部分）时界线停在第 0 条之后……
        let envelopes = [
            envelope_with("https://example.com/a", true, json!({"i": 0})),
            envelope_with("https://example.com/missing", false, json!({"i": 1})),
        ];
        let (ops, last_raw) = raw_ops(&envelopes).unwrap();
        assert_eq!(last_raw, Some(0), "推进界线应停在最后一条写入原文的信封");
        assert!(ops.iter().any(|op| matches!(
            op,
            Op::PutFacet {
                kind: FacetKind::Raw,
                ..
            }
        )));
        let (bounded, complete) = bound_cursor(&envelopes, last_raw);
        assert_eq!(bounded, Some(json!({"i": 0})));
        assert_ne!(
            bounded,
            envelopes.last().unwrap().cursor_candidate,
            "不得按页末游标越过尚未写入原文的条目"
        );
        assert!(!complete, "批内末尾有未写入条目时前缀不完整，应封口");

        // 情形二：中间夹着尚未写入原文的内容、其后又有写成了原文的内容。
        // 界线必须冻结在空隙之前（第 0 条），不得因其后写入成功而越过中间
        // 尚未写入原文的条目。
        let envelopes = [
            envelope_with("https://example.com/a", true, json!({"i": 0})),
            envelope_with("https://example.com/missing", false, json!({"i": 1})),
            envelope_with("https://example.com/b", true, json!({"i": 2})),
        ];
        let (_, last_raw) = raw_ops(&envelopes).unwrap();
        assert_eq!(last_raw, Some(0), "界线不得越过中间尚未写入原文的条目");
        let (bounded, complete) = bound_cursor(&envelopes, last_raw);
        assert_eq!(bounded, Some(json!({"i": 0})));
        assert!(!complete);

        // 空隙在最前：其后即使有写成了原文的，界线同样不得越过空隙。
        // （此前这里预期界线可推进到最后一条写入原文的信封，即越过尚未写入
        // 原文的第 0 条——该预期不符合阶段 04 冻结约定，已更正。）
        let envelopes = [
            envelope_with("https://example.com/missing", false, json!({"i": 0})),
            envelope_with("https://example.com/b", true, json!({"i": 1})),
        ];
        let (_, last_raw) = raw_ops(&envelopes).unwrap();
        assert_eq!(last_raw, None);
        assert_eq!(bound_cursor(&envelopes, last_raw), (None, false));

        // 整批都写不进原文：没有推进界线。
        let envelopes = [envelope_with(
            "https://example.com/missing",
            false,
            json!({"i": 0}),
        )];
        let (ops, last_raw) = raw_ops(&envelopes).unwrap();
        assert_eq!(last_raw, None);
        assert!(ops.is_empty());
        assert_eq!(bound_cursor(&envelopes, last_raw), (None, false));

        // 整批都写入原文：界线随最后一条，前缀完整，不封口。
        let envelopes = [
            envelope_with("https://example.com/a", true, json!({"i": 0})),
            envelope_with("https://example.com/b", true, json!({"i": 1})),
        ];
        let (_, last_raw) = raw_ops(&envelopes).unwrap();
        assert_eq!(last_raw, Some(1));
        assert_eq!(
            bound_cursor(&envelopes, last_raw),
            (Some(json!({"i": 1})), true)
        );
    }

    /// 批式提交的跨批封口：一批内出现未写入原文的条目后，其后批次即使写入
    /// 原文，也不得把采集位置推进到该条之后。
    #[test]
    fn sealed_batches_stop_advancing_cursor() {
        let mut last = None;
        let mut sealed = false;

        // 第一批完全写入：游标照常提交并推进 last_raw_cursor。
        assert_eq!(
            batch_commit_cursor(&mut last, &mut sealed, Some(json!({"i": 0})), true),
            Some(json!({"i": 0}))
        );
        // 第二批内夹着未写入的条目（前缀不完整）：以本批界线收口后封口。
        assert_eq!(
            batch_commit_cursor(&mut last, &mut sealed, Some(json!({"i": 1})), false),
            Some(json!({"i": 1}))
        );
        assert!(sealed);
        // 其后批次虽写入原文，但游标一律 None，且 last_raw_cursor 停在界线。
        assert_eq!(
            batch_commit_cursor(&mut last, &mut sealed, Some(json!({"i": 3})), true),
            None
        );
        assert_eq!(
            batch_commit_cursor(&mut last, &mut sealed, None, true),
            None
        );
        assert_eq!(last, Some(json!({"i": 1})), "结算游标不得越过未写入条目");

        // 整批无游标且批内本就有未写入条目：同样封口，且不清空既有界线。
        let mut last = Some(json!({"i": 0}));
        let mut sealed = false;
        assert_eq!(
            batch_commit_cursor(&mut last, &mut sealed, None, false),
            None
        );
        assert!(sealed);
        assert_eq!(last, Some(json!({"i": 0})));

        // 从未出现空隙时始终不封口，游标照常推进。
        let mut last = None;
        let mut sealed = true;
        assert_eq!(
            batch_commit_cursor(&mut last, &mut sealed, Some(json!({"i": 9})), true),
            None,
            "已封口后不得再推进"
        );
    }
}
