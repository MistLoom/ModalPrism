//! 执行已租约的任务，并把游标、回执和确认放进同一个变更集。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use strata_model::{ChangeSet, ErrorClass, FacetKind, Op, Producer, TaskId, Timestamp};

use crate::cadence::{CadenceInput, signal_of};
use crate::error::PlannerError;
use crate::health::{Health, Thresholds, consecutive, counts_toward_health};
use crate::persist::Persist;
use crate::planner::{
    Db, Planner, SourcePlan, SourceRow, day_of, millis, new_row, stamp, yield_sum,
};
use crate::queue::Queue;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Ok,
    Thin,
    Blocked,
    Empty,
}

#[derive(Clone, Debug)]
pub struct ReceiptBody {
    pub id: String,
    pub service: String,
    pub logical_key: String,
}

#[derive(Clone, Debug)]
pub struct TaskSuccess {
    pub ops: Vec<Op>,
    pub cursor: Option<Value>,
    pub receipt: Option<ReceiptBody>,
    pub quality: Quality,
    pub selector_miss: bool,
    pub blocked: bool,
    pub ttl: Option<Duration>,
    pub retry_after: Option<Duration>,
    pub cache_max_age: Option<Duration>,
    pub expires: Option<Duration>,
    pub new_resources: u64,
    pub render_level: Option<String>,
    pub cost: u64,
    pub adapters: Vec<String>,
    pub follows: Vec<strata_model::AccessTask>,
    /// 批式路径已逐批提交（每页 apply + 游标）：`ops` 为空，`succeed` 只记账不再重复提交。
    pub ops_committed: bool,
    /// 本次执行是否走到了区间上界（补历史用）。
    ///
    /// 判据见 `adapters::Compiled::range_complete`：给了 `until` 且本批确有更新
    /// 的条目。为真表示这一区间已取完，可以把补齐标为完成；为假不得显示为已补齐
    /// ——接口分页上限、单次条目上限或来源侧截断都会让一次任务只覆盖部分区间。
    pub range_complete: bool,
}

#[derive(Clone, Debug)]
pub struct Classified {
    pub class: ErrorClass,
    pub message: String,
    pub retry_after: Option<Duration>,
    pub retry_at: Option<Timestamp>,
}

#[async_trait]
pub trait Handler: Send + Sync {
    async fn execute(
        &self,
        task: &strata_model::AccessTask,
        cursor: Option<Value>,
    ) -> Result<TaskSuccess, Classified>;

    /// 按批流式执行：每完成一页（批）即经 `sink.commit` 提交 ops 与该批游标，
    /// 返回的 `TaskSuccess.ops_committed` 为 true、`ops` 为空。
    /// 缺省回退到一次性 `execute`（不提交任何批），未改造的 handler 行为不变。
    async fn execute_batched(
        &self,
        task: &strata_model::AccessTask,
        cursor: Option<Value>,
        sink: &(dyn BatchCommit + Send + Sync),
    ) -> Result<TaskSuccess, Classified> {
        let _ = sink;
        self.execute(task, cursor).await
    }
}

/// 本批是否写入了原文快照（raw facet）。采集位置的推进条件是「该条原文已成功追加
/// 写入」：没有原文落库的批次（识别产物、空页等）不得携带游标推进。
fn has_raw_write(ops: &[Op]) -> bool {
    ops.iter().any(|op| {
        matches!(
            op,
            Op::PutFacet {
                kind: FacetKind::Raw,
                ..
            }
        )
    })
}

/// 剥掉 handler 自带的 cursor/backfillCursor SetState：采集位置由 runner 按
/// 轨道决定，不让执行侧绕过轨道直接写另一套。批式提交与一次性结算两条路径
/// 共用，保证对同一契约表现一致。
fn strip_cursor_ops(ops: &mut Vec<Op>) {
    ops.retain(|op| {
        !matches!(
            op,
            Op::SetState { scope, .. }
                if scope == "cursor" || scope == "backfillCursor"
        )
    });
}

/// 批式执行的提交口：runner 侧实现，逐批 `apply` ops 并写入该批结束时的
/// `accepted_cursor`（带 config_hash 戳）。一批失败不回滚之前已提交的批。
#[async_trait]
pub trait BatchCommit: Send + Sync {
    async fn commit(&self, ops: Vec<Op>, cursor: Option<Value>) -> Result<(), PlannerError>;
}

/// runner 内部把 `BatchCommit` 落到队列：与 `succeed` 同一条 changeset 路径。
struct RunCommits<'a, Q: Queue, P: Persist> {
    planner: &'a Planner<Q, P>,
    plan: &'a SourcePlan,
    committed: &'a std::sync::atomic::AtomicUsize,
    last_had_raw: &'a AtomicBool,
    /// 按指定地址取一次（singleLocator）不推进该信源的已确认采集位置。
    advance_cursor: bool,
    /// 本次执行推进的轨道：日常追加或补历史，两者互不改写。
    track: strata_model::Track,
}

#[async_trait]
impl<Q: Queue, P: Persist> BatchCommit for RunCommits<'_, Q, P> {
    async fn commit(&self, mut ops: Vec<Op>, cursor: Option<Value>) -> Result<(), PlannerError> {
        // 逐批提交不带 ack：任务确认只在 succeed 结算时随最终游标提交一次，
        // 同一 ack 重复 apply 会被队列以「任务不存在/已完成」拒绝。
        crate::storage::materialize(self.plan, &ops);
        let had_raw = has_raw_write(&ops);
        self.last_had_raw.store(had_raw, Ordering::Release);
        // 只动本次任务所属轨道：日常追加写 cursor，补历史写 backfillCursor，
        // 另一套位置原样保留。handler 若自带别的 scope 游标，一律剥掉——
        // 采集位置由 runner 按轨道决定，不让执行侧绕过轨道直接写另一套。
        let own_scope = self.track.cursor_scope();
        strip_cursor_ops(&mut ops);
        // 原文本批未成功写入时不推进采集位置；识别产物照常入库，游标留给
        // 下一次真正写入原文的批次。
        if let Some(cursor) = cursor {
            if had_raw && self.advance_cursor {
                ops.push(Op::SetState {
                    scope: own_scope.into(),
                    key: String::new(),
                    value: stamp_hash(cursor, &self.plan.config_hash),
                    expect_version: None,
                });
            }
        }
        self.planner
            .queue()
            .apply(changeset(self.plan, None, ops))
            .await?;
        self.committed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

#[async_trait]
pub trait Receipts: Send + Sync {
    async fn complete(&self, receipt_id: &str) -> Result<(), PlannerError>;
}

#[async_trait]
impl Receipts for () {
    async fn complete(&self, _receipt_id: &str) -> Result<(), PlannerError> {
        Ok(())
    }
}

impl<Q: Queue, P: Persist> Planner<Q, P> {
    pub async fn run<H: Handler, R: Receipts>(
        &self,
        plan: &SourcePlan,
        task: strata_model::AccessTask,
        handler: &H,
        receipts: &R,
        now: Timestamp,
        deadline: Timestamp,
    ) -> Result<Vec<strata_model::AccessTask>, PlannerError> {
        // 锁只保护计划状态的读改写：抓取是长 I/O，绝不能持锁执行，否则
        // `source_statuses`（信源页、内容页的项目过滤都依赖它）会排在采集之后。
        // 按本次任务的轨道取已确认位置：日常追赶新、补历史追更早，各读各的。
        // 混用会让补历史从日常位置开始，或让日常覆盖掉补历史走到的位置。
        let track = task.track;
        let cursor = self
            .queue()
            .accepted_cursor_on(plan.source_id.as_str(), track)
            .await?;
        let cursor = if plan.migration_generation {
            // 迁移代：保留既有游标，不因 config_hash 翻转而清空回填进度（R11.3）。
            cursor
        } else {
            strip_cursor(cursor, &plan.config_hash)
        };
        let committed = std::sync::atomic::AtomicUsize::new(0);
        let last_had_raw = AtomicBool::new(false);
        // 按指定位置取一次（singleLocator）：本次被接受的执行显式给出了取数地址。
        // 这次执行即使成功写入原文，也不得推进该信源的已确认日常采集位置；
        // 判断只看本次执行本身是否 singleLocator，与指定地址是否恰好等于信源
        // 平时的取数位置无关。日常追加（手动或定时）仍照常推进。
        let advance_cursor = !task.single_locator;
        let first = handler
            .execute_batched(
                &task,
                cursor.clone(),
                &RunCommits {
                    planner: self,
                    plan,
                    committed: &committed,
                    last_had_raw: &last_had_raw,
                    advance_cursor,
                    track,
                },
            )
            .await;
        let outcome = match first {
            Err(error)
                if error.class == ErrorClass::Transient
                    && now < deadline
                    && counts_toward_health(error.class, &error.message)
                    && committed.load(std::sync::atomic::Ordering::Relaxed) == 0 =>
            {
                // 只有尚未提交任何批（游标未推进）才允许整任务重试；
                // 已有批提交则不回滚、不重跑，交给下一轮从已接受游标续取。
                handler
                    .execute_batched(
                        &task,
                        cursor,
                        &RunCommits {
                            planner: self,
                            plan,
                            committed: &committed,
                            last_had_raw: &last_had_raw,
                            advance_cursor,
                            track,
                        },
                    )
                    .await
            }
            other => other,
        };
        match outcome {
            Ok(mut success) => {
                // 结算游标同样只在原文已写入时推进：批式路径看最后一批是否写入
                // 原文（最终游标即最后一批游标）；一次性路径看 ops 里是否有原文。
                let advance = if success.ops_committed {
                    last_had_raw.load(Ordering::Acquire)
                } else {
                    has_raw_write(&success.ops)
                };
                if !advance || !advance_cursor {
                    success.cursor = None;
                }
                self.succeed(plan, &task, success, receipts, now).await
            }
            Err(error) => {
                self.fail(plan, &task, error, now).await?;
                Ok(Vec::new())
            }
        }
    }

    async fn succeed<R: Receipts>(
        &self,
        plan: &SourcePlan,
        task: &strata_model::AccessTask,
        success: TaskSuccess,
        receipts: &R,
        now: Timestamp,
    ) -> Result<Vec<strata_model::AccessTask>, PlannerError> {
        let _guard = self.lock().await;
        if task.reason != strata_model::TaskReason::Schedule {
            // 批式路径已逐批提交，这里不再重复 apply（避免双写）。
            // 补历史的补齐结论必须随这次结算一并写入：只靠「跑过一次」判补齐
            // 会把未走到边界的区间显示成已完成。
            let mut ops = if success.ops_committed {
                Vec::new()
            } else {
                let mut ops = success.ops.clone();
                // 一次性路径与批式路径的游标治理保持一致：handler 自带的
                // cursor/backfillCursor 一律剥掉，采集位置由 runner 按轨道决定。
                strip_cursor_ops(&mut ops);
                ops
            };
            ops.extend(backfill_state_ops(task, &success));
            if !ops.is_empty() {
                self.queue()
                    .apply(changeset(plan, Some(task.task_id.clone()), ops))
                    .await?;
            } else {
                // 无 ops 也要结算任务本身：`ack` 随 ChangeSet 一起送达，
                // 只在「有数据变更」时才 apply 会让任务永远停在租用中。
                //
                // 实际撞到的是：详情页跟进的批式路径已逐批提交 ops，这里的
                // ops 为空，于是 ack 从未发出——任务状态一直是 leased、
                // attempt 恒为 0，每轮被重新租出却从不完成，队列越积越多。
                self.queue()
                    .apply(changeset(plan, Some(task.task_id.clone()), Vec::new()))
                    .await?;
            }
            // 向量写入阶段：只在任务显式开启 vectorize 时触发；once 默认不等
            // 向量写完（嵌入走派生任务，本调用只入队即返回）。
            self.maybe_vectorize(task).await?;
            return Ok(Vec::new());
        }
        let follows = success.follows.clone();
        let mut db = self.load().await?;
        let signal = signal_of(&[
            success.ttl,
            success.retry_after,
            success.cache_max_age,
            success.expires,
        ]);
        let today = day_of(now);
        if success.new_resources > 0 {
            *db.yields
                .entry(plan.source_id.as_str().to_string())
                .or_default()
                .entry(today.clone())
                .or_insert(0) += success.new_resources;
        }
        let yield_7d = yield_sum(&db.yields, plan.source_id.as_str(), &today, 0, 7);
        let interval = next_interval_for(plan, yield_7d, signal);
        let row = db
            .sources
            .entry(plan.source_id.as_str().to_string())
            .or_insert_with(|| fresh_row(plan));
        row.interval_ms = millis(interval);
        let next = now
            .checked_add(interval)
            .map_err(|source| PlannerError::with_source("节奏", source))?;
        row.next_at = Some(stamp(next)?);
        if success.new_resources > 0 {
            row.last_yield_at = Some(stamp(now)?);
        }
        record_success(&mut db, plan, &success, now);
        let cursor = success
            .cursor
            .clone()
            .map(|value| stamp_hash(value, &plan.config_hash));
        let ops = {
            let mut ops = changeset_ops(&success, cursor, task.track);
            // 补齐结论对两条结算路径都要写：补历史当前只由人工下达，
            // 但「按周期补历史」如果将来打开，结论同样不能缺。
            ops.extend(backfill_state_ops(task, &success));
            ops
        };
        crate::storage::materialize(plan, &ops);
        self.save(&db).await?;
        self.queue()
            .apply(changeset(plan, Some(task.task_id.clone()), ops))
            .await?;
        // 向量写入阶段：提交成功后按内容哈希增量入队嵌入派生任务。
        self.maybe_vectorize(task).await?;
        if let Some(receipt) = &success.receipt {
            receipts.complete(&receipt.id).await?;
        }
        if !follows.is_empty() {
            self.queue().enqueue(&follows).await?;
        }
        Ok(follows)
    }

    /// 向量写入阶段门控：任务显式开启 `vectorize` 才触发；缺省 false 时
    /// 什么都不做——不写索引、不派生、不因内部便利偷偷写入。
    /// 范围以任务信源为界（不是全局快照）；嵌入由派生任务异步写入
    /// （复用 planner 租约/截止/重试/幂等），本调用只入队。
    async fn maybe_vectorize(&self, task: &strata_model::AccessTask) -> Result<(), PlannerError> {
        if !task.vectorize {
            return Ok(());
        }
        self.queue()
            .trigger_vectorize(task.source_id.as_str())
            .await
    }

    async fn fail(
        &self,
        plan: &SourcePlan,
        task: &strata_model::AccessTask,
        error: Classified,
        now: Timestamp,
    ) -> Result<(), PlannerError> {
        let _guard = self.lock().await;
        tracing::warn!(
            source = plan.source_id.as_str(),
            task = task.task_id.as_str(),
            class = ?error.class,
            message = error.message,
            "任务失败"
        );
        if task.reason != strata_model::TaskReason::Schedule {
            let retry_at = error.retry_at.unwrap_or(now);
            return self
                .queue()
                .nack(&task.task_id, retry_at, &error.message)
                .await;
        }
        let mut db = self.load().await?;
        let soft = matches!(error.message.as_str(), "robots" | "unknown-receipt");
        let wait = error.message == "unknown-wait";
        let budget = error.class == ErrorClass::Budget;
        if counts_toward_health(error.class, &error.message) {
            record_failure(&mut db, plan, &error, now);
        }
        if error.class == ErrorClass::Config {
            if let Some(row) = db.sources.get_mut(plan.source_id.as_str()) {
                row.next_at = None;
            }
            self.save(&db).await?;
            return self
                .queue()
                .apply(changeset(plan, Some(task.task_id.clone()), Vec::new()))
                .await;
        }
        if soft {
            let interval = Duration::from_millis(
                db.sources
                    .get(plan.source_id.as_str())
                    .map(|row| row.interval_ms)
                    .unwrap_or_else(|| millis(plan.interval)),
            );
            if let Some(row) = db.sources.get_mut(plan.source_id.as_str()) {
                let next = now
                    .checked_add(interval)
                    .map_err(|source| PlannerError::with_source("节奏", source))?;
                row.next_at = Some(stamp(next)?);
            }
            self.save(&db).await?;
            return self
                .queue()
                .apply(changeset(plan, Some(task.task_id.clone()), Vec::new()))
                .await;
        }
        let retry_at = if budget || wait {
            error.retry_at.unwrap_or(now)
        } else if error.class == ErrorClass::Permanent {
            let ceiling = plan.ceiling;
            if let Some(row) = db.sources.get_mut(plan.source_id.as_str()) {
                row.interval_ms = millis(ceiling);
            }
            now.checked_add(Duration::from_secs(24 * 60 * 60))
                .map_err(|source| PlannerError::with_source("探测", source))?
        } else {
            let attempt = task.attempt.saturating_add(1);
            let interval = Duration::from_millis(
                db.sources
                    .get(plan.source_id.as_str())
                    .map(|row| row.interval_ms)
                    .unwrap_or_else(|| millis(plan.interval)),
            );
            let delay = backoff(interval, attempt, error.retry_after);
            now.checked_add(delay)
                .map_err(|source| PlannerError::with_source("退避", source))?
        };
        if let Some(row) = db.sources.get_mut(plan.source_id.as_str()) {
            row.next_at = Some(stamp(retry_at)?);
        }
        self.save(&db).await?;
        self.queue()
            .nack(&task.task_id, retry_at, &error.message)
            .await
    }
}

pub fn backoff(interval: Duration, attempt: u32, retry_after: Option<Duration>) -> Duration {
    let cap = Duration::from_secs(6 * 60 * 60);
    let shift = attempt.min(16);
    let scaled = interval.saturating_mul(1u32.checked_shl(shift).unwrap_or(u32::MAX));
    let bounded = scaled.min(cap);
    match retry_after {
        Some(after) => bounded.max(after),
        None => bounded,
    }
}

fn record_success(db: &mut Db, plan: &SourcePlan, success: &TaskSuccess, now: Timestamp) {
    let thresholds = thresholds(plan);
    let today = day_of(now);
    let yield_7d = yield_sum(&db.yields, plan.source_id.as_str(), &today, 0, 7);
    let prev = yield_sum(&db.yields, plan.source_id.as_str(), &today, 7, 28);
    let last_yield = db
        .sources
        .get(plan.source_id.as_str())
        .and_then(|row| row.last_yield_at.clone());
    for subject in subjects(plan, &success.adapters) {
        let health = db.health.entry(subject).or_default();
        health.transient = 0;
        health.permanent = 0;
        health.config = 0;
        health.last_ok_at = stamp(now).ok();
        health.last_error = None;
        health.alert = false;
        if let Some(level) = &success.render_level {
            health.render_level = Some(level.clone());
        }
        health.cost_7d = health.cost_7d.saturating_add(success.cost);
        if success.blocked {
            health.blocked_hits = health.blocked_hits.saturating_add(1);
        }
        health.blocked_total = health.blocked_total.saturating_add(1);
        if success.selector_miss {
            health.selector_miss = health.selector_miss.saturating_add(1);
        }
        let status = success_status(
            health,
            success,
            &thresholds,
            yield_7d,
            prev,
            last_yield.clone(),
            now,
        );
        // v3 R18：维护连续空命中轮数；产出条目即清零。
        if success.quality == Quality::Empty {
            health.empty_streak = health.empty_streak.saturating_add(1);
        } else {
            health.empty_streak = 0;
        }
        health.status = status.to_string();
        // 已判 suspect 且空命中持续到该计划类型的阈值，升级为告警（不改判定，只加强信号）。
        if status == "suspect"
            && success.quality == Quality::Empty
            && plan
                .stagnation_cycles
                .is_some_and(|cycles| health.empty_streak >= cycles)
        {
            health.alert = true;
        }
    }
}

fn success_status(
    health: &Health,
    success: &TaskSuccess,
    thresholds: &Thresholds,
    yield_7d: u64,
    prev: u64,
    last_yield: Option<String>,
    now: Timestamp,
) -> &'static str {
    if matches!(
        success.quality,
        Quality::Thin | Quality::Blocked | Quality::Empty
    ) || success.selector_miss
    {
        return "suspect";
    }
    if health.blocked_total >= 5 && health.blocked_hits * 2 >= health.blocked_total {
        return "suspect";
    }
    if let (Some(period), Some(last)) = (thresholds.expected_period_ms, last_yield) {
        if let Ok(last) = Timestamp::parse(&last) {
            if let Ok(limit) = last.checked_add(Duration::from_millis(period)) {
                if limit < now {
                    return "suspect";
                }
            }
        }
    }
    if prev > 0 {
        let mean = prev as f64 / 28.0;
        if mean > 0.0 && (yield_7d as f64 / 7.0) / mean < thresholds.yield_drop_ratio {
            return "suspect";
        }
    }
    "ok"
}

fn record_failure(db: &mut Db, plan: &SourcePlan, error: &Classified, _now: Timestamp) {
    let subject = format!("source/{}", plan.source_id);
    let (status, last_error) = {
        let health = db.health.entry(subject).or_default();
        health.last_error = Some(error.message.clone());
        match error.class {
            ErrorClass::Transient => {
                health.transient = health.transient.saturating_add(1);
                health.status = "degraded".into();
            }
            ErrorClass::Permanent => {
                health.permanent = health.permanent.saturating_add(1);
                health.status = "failing".into();
            }
            ErrorClass::Config => {
                health.config = health.config.saturating_add(1);
                health.status = "misconfigured".into();
            }
            ErrorClass::Budget => {}
        }
        health.alert = consecutive(health) >= plan.failure_threshold;
        (health.status.clone(), health.last_error.clone())
    };
    let accessor = db
        .health
        .entry(format!("accessor/{}", plan.accessor))
        .or_default();
    accessor.status = status;
    accessor.last_error = last_error;
}

fn subjects(plan: &SourcePlan, adapters: &[String]) -> Vec<String> {
    let mut out = vec![
        format!("source/{}", plan.source_id),
        format!("accessor/{}", plan.accessor),
    ];
    out.extend(adapters.iter().map(|id| format!("adapter/{id}")));
    out
}

fn thresholds(plan: &SourcePlan) -> Thresholds {
    Thresholds {
        expected_period_ms: plan.expected_period.map(millis),
        yield_drop_ratio: plan.yield_drop_ratio,
        failure_threshold: plan.failure_threshold,
    }
}

fn strip_cursor(cursor: Option<Value>, hash: &str) -> Option<Value> {
    let value = cursor?;
    if value
        .get("configHash")
        .and_then(Value::as_str)
        .is_some_and(|found| found != hash)
    {
        return None;
    }
    Some(value)
}

fn stamp_hash(value: Value, hash: &str) -> Value {
    match value {
        Value::Object(mut map) => {
            map.insert("configHash".into(), Value::String(hash.to_string()));
            Value::Object(map)
        }
        other => other,
    }
}

/// 补历史任务的补齐结论，落成一条状态。
///
/// 方案第 14.4 节：补齐的判据是「走到空页或到达指定边界」，不是「执行过一次」。
/// 只有本次拿到了 `until` 边界并且确实走到了上界，才记为已补齐；否则记为未补齐
/// 并保留本次请求的范围，供下一次按剩余区间继续。
///
/// 结论按 (source, track) 一个位置，不按任务累积：后一次补历史覆盖前一次，
/// 因为「这个区间补完了没有」只对最近一次下达的范围有意义。
///
/// 非补历史任务不产生这条状态：日常追加没有区间补齐的概念，写进去只会让
/// 数据来源视图把日常追加也显示成「未补齐」。
fn backfill_state_ops(task: &strata_model::AccessTask, success: &TaskSuccess) -> Vec<Op> {
    if task.track != strata_model::Track::Backfill {
        return Vec::new();
    }
    let complete = success.range_complete;
    vec![Op::SetState {
        scope: "backfillRange".into(),
        key: String::new(),
        value: json!({
            "complete": complete,
            "since": task.since,
            "until": task.until,
            "limit": task.limit,
            "checkedAt": stamp(Timestamp::now()).ok(),
        }),
        expect_version: None,
    }]
}

fn changeset_ops(
    success: &TaskSuccess,
    cursor: Option<Value>,
    track: strata_model::Track,
) -> Vec<Op> {
    // 批式路径：ops 已逐批提交，这里只结算最终游标（幂等重写同一位置）。
    let mut ops = if success.ops_committed {
        Vec::new()
    } else {
        success.ops.clone()
    };
    if let Some(cursor) = cursor {
        ops.push(Op::SetState {
            scope: track.cursor_scope().into(),
            key: String::new(),
            value: cursor,
            expect_version: None,
        });
    }
    if let Some(receipt) = &success.receipt {
        ops.push(Op::SetState {
            scope: "receipt".into(),
            key: receipt.id.clone(),
            value: json!({
                "status": "completed",
                "service": receipt.service,
                "logicalKey": receipt.logical_key,
            }),
            expect_version: None,
        });
    }
    ops
}

fn changeset(plan: &SourcePlan, ack: Option<TaskId>, mut ops: Vec<Op>) -> ChangeSet {
    for op in &mut ops {
        if let Op::SetState { scope, key, .. } = op {
            // 游标与补齐结论都以信源为键：日常与补历史两套位置各自成形，
            // 补齐结论也只在「哪个信源的哪个区间」上有意义。
            if (scope == "cursor" || scope == "backfillCursor" || scope == "backfillRange")
                && key.is_empty()
            {
                *key = plan.source_id.as_str().to_string();
            }
        }
    }
    ChangeSet {
        producer: Producer {
            module: "planner".into(),
            version: "1".into(),
            config_generation: plan.generation,
        },
        idempotency_key: None,
        ack,
        ops,
    }
}

pub(crate) fn next_interval_for(plan: &SourcePlan, yield_7d: u64, signal: Duration) -> Duration {
    crate::cadence::next_interval(&CadenceInput {
        yield_7d,
        floor: plan.floor,
        ceiling: plan.ceiling,
        signal,
        paid: plan.paid,
        adaptive: plan.adaptive,
        fixed: plan.interval,
    })
}

pub(crate) fn fresh_row(plan: &SourcePlan) -> SourceRow {
    new_row(millis(plan.interval), plan.generation)
}
