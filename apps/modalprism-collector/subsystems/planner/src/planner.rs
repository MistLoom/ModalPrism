//! 到期扫描、成组入队和租约。

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use strata_model::{AccessTask, Locator, Op, QueueName, SourceId, TaskId, TaskReason, Timestamp};
use tokio::sync::Mutex;

use crate::cadence::{CadenceInput, next_interval};
use crate::error::PlannerError;
use crate::health::Health;
use crate::persist::Persist;
use crate::queue::Queue;

#[derive(Clone, Debug)]
pub struct SourcePlan {
    pub source_id: SourceId,
    /// 所属采集计划 id（`plan/<slug>`）。去重与预算按此维度归组。
    pub plan_id: Option<String>,
    pub locator: Locator,
    pub accessor: String,
    pub queue: QueueName,
    pub spec: Value,
    pub generation: u64,
    pub config_hash: String,
    /// 迁移代标记（R11.3 / H1）。为真时本轮跳过「config_hash 变化 → 丢弃回填游标」的
    /// 重置，避免拆文件那一代把全体游标清空；成功后游标会以新哈希重新落戳，后续代一致。
    pub migration_generation: bool,
    pub timeout: Duration,
    pub paid: bool,
    pub budget_requests: Option<u64>,
    pub budget_window: Duration,
    pub adaptive: bool,
    pub interval: Duration,
    pub floor: Duration,
    pub ceiling: Duration,
    pub batch_key: Option<String>,
    pub enabled: bool,
    /// 计划级主动中断（切片 2）：只在 enabled 为 true 时有意义。暂停期间不再派发
    /// 新任务；已开始的任务允许做完并提交游标，不回滚已提交数据、不杀进程。
    pub paused: bool,
    pub expected_period: Option<Duration>,
    pub yield_drop_ratio: f64,
    pub failure_threshold: u32,
    /// 每日产出上限；未配置时不限制。
    pub daily_limit: Option<u64>,
    /// 计划级管道覆盖（第一期第一步）。`None` 或空数组沿用信源默认路径。
    pub pipeline: Option<Value>,
    /// 是否要求向量化（第一期第一步只预留与透传）。
    pub vectorize: bool,
    /// 触发形态：一次性计划（oneShot）首轮到期派发后即转 completed，不再排下次。
    pub one_shot: bool,
    /// 单次每信源产出上限（来自计划 quota.perRunItems）。
    pub per_run_items: Option<u64>,
    /// 计划累计产出上限（来自计划 quota.totalItems）；命中后按 stopPolicy 处理。
    pub total_items: Option<u64>,
    /// 预算/额度耗尽时的停止策略：`pause`（停派发）或 `skip`（跳过本轮，默认）。
    pub on_budget_exhausted: String,
    /// 连续空命中升级为告警的周期数（v3 R18，来自信源类型）；`None` 表示不做停滞升级。
    pub stagnation_cycles: Option<u32>,
    /// 计划级存储根（M-05）：设置后该计划接受的条目按
    /// `{effectiveRoot}/{sourceId}/{kind}/{itemId}{ext}` 落一份可读文件树。
    pub storage_root: Option<String>,
    /// 是否按约定目录分类落盘（M-05）：缺省 false。
    pub storage_classify: bool,
    /// 引用的策略身份（`strategy/<slug>@<内容哈希>`）；None = 计划自带行为定义。
    /// run 与观测按此判定「这个任务当时为什么这么跑」，策略改动即翻版本。
    pub strategy: Option<String>,
}

impl SourcePlan {
    /// 队列去重键：带计划维度，使一信源多计划互不吞并。
    pub fn dedup_key(&self) -> String {
        strata_model::compose_locator_key(self.plan_id.as_deref(), &self.locator)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceStatus {
    pub next_at: Option<String>,
    pub interval_ms: u64,
    pub health_status: String,
    pub alert: bool,
    pub skip_reason: Option<String>,
    pub budget_used: u64,
    pub last_error: Option<String>,
    pub last_ok_at: Option<String>,
    pub last_yield_at: Option<String>,
    pub yields_7d: u64,
    /// 今日已产出条数，对上每日上限。
    pub today_yield: u64,
}

pub struct Capacities {
    pub free: usize,
    pub paid: usize,
    pub render: usize,
    pub push: usize,
}

impl Capacities {
    fn room(&self, queue: QueueName) -> usize {
        match queue {
            QueueName::Free => self.free,
            QueueName::Paid => self.paid,
            QueueName::Render => self.render,
            QueueName::Push => self.push,
        }
    }

    /// 队列的并发上限，供控制台展示。
    pub fn capacity(&self, queue: QueueName) -> usize {
        self.room(queue)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Db {
    pub sources: BTreeMap<String, SourceRow>,
    pub health: BTreeMap<String, Health>,
    pub yields: BTreeMap<String, BTreeMap<String, u64>>,
    pub last_snapshot: Option<String>,
    /// 被暂停的队列：暂停后定时扫描不再往该队列派发。
    #[serde(default)]
    pub paused: BTreeSet<String>,
    /// 已派发完成的一次性计划 id：oneShot 首轮派发后写入，后续轮次不再重复触发。
    #[serde(default)]
    pub completed_plans: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SourceRow {
    pub next_at: Option<String>,
    pub interval_ms: u64,
    pub generation: u64,
    pub last_yield_at: Option<String>,
    pub last_recompute: Option<String>,
    #[serde(default)]
    pub paid_window_start: i64,
    #[serde(default)]
    pub paid_used: u64,
    #[serde(default)]
    pub skip_reason: Option<String>,
}

pub struct Planner<Q, P> {
    queue: Q,
    persist: P,
    lock: Mutex<()>,
}

impl<Q: Queue, P: Persist> Planner<Q, P> {
    pub fn new(queue: Q, persist: P) -> Self {
        Self {
            queue,
            persist,
            lock: Mutex::new(()),
        }
    }

    pub fn queue(&self) -> &Q {
        &self.queue
    }

    pub async fn tick(
        &self,
        plans: &[SourcePlan],
        capacities: &Capacities,
        now: Timestamp,
    ) -> Result<Vec<AccessTask>, PlannerError> {
        let _guard = self.lock.lock().await;
        let mut db = load_db(&self.persist).await?;
        let today = day_of(now);
        for plan in plans {
            prepare_source(&mut db, plan, &today, now);
        }
        let due = due_ids(&db, plans, now);
        let mut chosen = Vec::new();
        for plan in plans {
            if !due.contains(plan.source_id.as_str()) || !plan.enabled || plan.paused {
                continue;
            }
            // 一次性计划派发完成后不再进入本轮选择。
            if plan.one_shot
                && plan
                    .plan_id
                    .as_ref()
                    .is_some_and(|id| db.completed_plans.contains(id))
            {
                continue;
            }
            chosen.push(plan);
        }
        chosen.sort_by(|left, right| {
            let left_key = dispatch_key(&db, left);
            let right_key = dispatch_key(&db, right);
            right_key
                .0
                .cmp(&left_key.0)
                .then_with(|| left_key.1.cmp(&right_key.1))
        });
        let mut tasks = Vec::new();
        let mut used = [0usize; 4];
        for plan in chosen {
            let slot = queue_slot(plan.queue);
            let occupied = self.queue.leased_count(plan.queue, now).await?;
            if occupied.saturating_add(used[slot]) >= capacities.room(plan.queue) {
                continue;
            }
            let lease_for = lease_span(plan.timeout);
            let key = plan.dedup_key();
            let leased = if self.queue.active(plan.source_id.as_str(), &key).await? {
                let Some(task) = self
                    .queue
                    .lease_ready(plan.source_id.as_str(), &key, lease_for, now)
                    .await?
                else {
                    continue;
                };
                task
            } else if charge_budget(&mut db, plan, now)? {
                let task = make_task(plan, TaskReason::Schedule, now)?;
                self.queue.enqueue(std::slice::from_ref(&task)).await?;
                self.queue.lease_id(&task.task_id, lease_for, now).await?
            } else {
                continue;
            };
            used[slot] += 1;
            if let Some(row) = db.sources.get_mut(plan.source_id.as_str()) {
                let until = now
                    .checked_add(lease_for)
                    .map_err(|source| PlannerError::with_source("租约时间", source))?;
                row.next_at = Some(stamp(until)?);
            }
            if plan.one_shot {
                if let Some(id) = plan.plan_id.as_ref() {
                    db.completed_plans.insert(id.clone());
                }
            }
            tasks.push(leased);
        }
        let follow_occupied = self.queue.leased_count(QueueName::Free, now).await?;
        let follow_room = capacities
            .room(QueueName::Free)
            .saturating_sub(follow_occupied);
        if follow_room > 0 {
            let lease_for = plans
                .iter()
                .filter(|plan| plan.enabled && plan.queue == QueueName::Free)
                .map(|plan| lease_span(plan.timeout))
                .max()
                .unwrap_or_else(|| lease_span(Duration::from_secs(45)));
            let follows = self
                .queue
                .lease_follows(QueueName::Free, follow_room, lease_for, now)
                .await?;
            tasks.extend(follows);
        }
        save_db(&self.persist, &db).await?;
        Ok(tasks)
    }

    pub async fn source_status(&self, source: &str) -> Result<SourceStatus, PlannerError> {
        let _guard = self.lock.lock().await;
        let db = load_db(&self.persist).await?;
        Ok(status_of(&db, source, Timestamp::now()))
    }

    /// 所有已有调度状态的信号源，按 id 排序。
    pub async fn source_statuses(&self) -> Result<Vec<(String, SourceStatus)>, PlannerError> {
        let _guard = self.lock.lock().await;
        let db = load_db(&self.persist).await?;
        let now = Timestamp::now();
        Ok(db
            .sources
            .keys()
            .map(|source| (source.clone(), status_of(&db, source, now)))
            .collect())
    }

    /// 某信源跨全部日桶的累计产出条数（计划 `totalItems` 上限判定的同源口径）。
    pub async fn cumulative_yield(&self, source: &str) -> Result<u64, PlannerError> {
        let _guard = self.lock.lock().await;
        let db = load_db(&self.persist).await?;
        Ok(cumulative_yield(&db.yields, source))
    }

    /// 全部信源的累计产出，一次读取。
    ///
    /// 与逐个 `cumulative_yield` 的区别同游标：逐键查每次加载一份完整计划状态，
    /// 调用方按信源数量付代价；这里一次读完，供计划详情这类批量场景使用。
    pub async fn cumulative_yields(&self) -> Result<BTreeMap<String, u64>, PlannerError> {
        let _guard = self.lock.lock().await;
        let db = load_db(&self.persist).await?;
        Ok(db
            .yields
            .iter()
            .map(|(source, days)| {
                let total = days.values().sum();
                (
                    source.strip_prefix("source/").unwrap_or(source).to_string(),
                    total,
                )
            })
            .collect())
    }

    pub async fn make_due(&self, source: &str, now: Timestamp) -> Result<(), PlannerError> {
        if source.is_empty() {
            return Err(PlannerError::new("信源为空"));
        }
        let _guard = self.lock.lock().await;
        let mut db = load_db(&self.persist).await?;
        let row = db
            .sources
            .entry(source.to_string())
            .or_insert_with(|| new_row(0, 0));
        row.next_at = Some(stamp(now)?);
        // 自动节律碰到声明类失败会停在 misconfigured，直到声明代变化。
        // 操作者显式要求立即执行时清掉这一次，让修好的实现能再跑；
        // 声明仍然非法会在本轮再次标回。
        if let Some(health) = db.health.get_mut(&format!("source/{source}")) {
            if health.status == "misconfigured" {
                health.status = "ok".into();
                health.config = 0;
            }
        }
        save_db(&self.persist, &db).await
    }

    /// 读取被暂停的队列。
    pub async fn paused(&self) -> Result<BTreeSet<String>, PlannerError> {
        let _guard = self.lock.lock().await;
        Ok(load_db(&self.persist).await?.paused)
    }

    /// 暂停或恢复一个队列，返回修改后的暂停集合。
    pub async fn set_paused(
        &self,
        queue: QueueName,
        paused: bool,
    ) -> Result<BTreeSet<String>, PlannerError> {
        let _guard = self.lock.lock().await;
        let mut db = load_db(&self.persist).await?;
        if paused {
            db.paused.insert(queue.label().to_string());
        } else {
            db.paused.remove(queue.label());
        }
        save_db(&self.persist, &db).await?;
        Ok(db.paused)
    }

    pub async fn shutdown(&self, now: Timestamp) -> Result<Vec<AccessTask>, PlannerError> {
        let _guard = self.lock.lock().await;
        let released = self.queue.release_leases().await?;
        let mut db = load_db(&self.persist).await?;
        for task in &released {
            if let Some(row) = db.sources.get_mut(task.source_id.as_str()) {
                row.next_at = Some(stamp(now)?);
            }
        }
        save_db(&self.persist, &db).await?;
        Ok(released)
    }

    pub async fn note_yield(
        &self,
        source: &str,
        now: Timestamp,
        count: u64,
    ) -> Result<(), PlannerError> {
        let _guard = self.lock.lock().await;
        let mut db = load_db(&self.persist).await?;
        *db.yields
            .entry(source.to_string())
            .or_default()
            .entry(day_of(now))
            .or_insert(0) += count;
        if let Some(row) = db.sources.get_mut(source) {
            row.last_yield_at = Some(stamp(now)?);
        }
        save_db(&self.persist, &db).await
    }

    pub async fn snapshot(
        &self,
        now: Timestamp,
        interval: Duration,
    ) -> Result<Vec<Op>, PlannerError> {
        let _guard = self.lock.lock().await;
        let db = load_db(&self.persist).await?;
        if let Some(last) = db.last_snapshot.as_deref() {
            let last = Timestamp::parse(last)
                .map_err(|source| PlannerError::with_source("快照时间", source))?;
            if let Ok(next) = last.checked_add(interval) {
                if next > now {
                    return Ok(Vec::new());
                }
            }
        }
        let mut ops = Vec::new();
        for (key, health) in &db.health {
            ops.push(Op::SetState {
                scope: "health".into(),
                key: key.clone(),
                value: serde_json::to_value(health)
                    .map_err(|source| PlannerError::with_source("健康", source))?,
                expect_version: None,
            });
        }
        for (key, row) in &db.sources {
            ops.push(Op::SetState {
                scope: "cadence".into(),
                key: key.clone(),
                value: json!({
                    "nextAt": row.next_at,
                    "intervalMs": row.interval_ms,
                }),
                expect_version: None,
            });
        }
        Ok(ops)
    }

    pub async fn commit_snapshot(&self, now: Timestamp) -> Result<(), PlannerError> {
        let _guard = self.lock.lock().await;
        let mut db = load_db(&self.persist).await?;
        db.last_snapshot = Some(stamp(now)?);
        save_db(&self.persist, &db).await
    }

    pub(crate) async fn load(&self) -> Result<Db, PlannerError> {
        load_db(&self.persist).await
    }

    pub(crate) async fn save(&self, db: &Db) -> Result<(), PlannerError> {
        save_db(&self.persist, db).await
    }

    pub(crate) async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }
}

/// 新的计划任务消耗一次窗口内的付费请求。次数用尽则记 `budget`，并把下次时间推到下一窗口。
fn charge_budget(db: &mut Db, plan: &SourcePlan, now: Timestamp) -> Result<bool, PlannerError> {
    let Some(limit) = plan.budget_requests else {
        return Ok(true);
    };
    let window_ms = i64::try_from(plan.budget_window.as_millis()).unwrap_or(0);
    if window_ms <= 0 {
        return Err(PlannerError::new("预算窗口为空"));
    }
    let now_ms = now
        .unix_millis()
        .map_err(|source| PlannerError::with_source("预算窗口", source))?;
    let start = now_ms.div_euclid(window_ms) * window_ms;
    let row = db
        .sources
        .get_mut(plan.source_id.as_str())
        .ok_or_else(|| PlannerError::new("信源缺少节奏"))?;
    if row.paid_window_start != start {
        row.paid_window_start = start;
        row.paid_used = 0;
        row.skip_reason = None;
    }
    if row.paid_used >= limit {
        row.skip_reason = Some("budget".into());
        let end = start.saturating_add(window_ms);
        let until = Timestamp::from_unix_millis(end)
            .map_err(|source| PlannerError::with_source("预算窗口", source))?;
        row.next_at = Some(stamp(until)?);
        return Ok(false);
    }
    row.paid_used = row.paid_used.saturating_add(1);
    row.skip_reason = None;
    Ok(true)
}

pub(crate) fn new_row(interval_ms: u64, generation: u64) -> SourceRow {
    SourceRow {
        next_at: None,
        interval_ms,
        generation,
        last_yield_at: None,
        last_recompute: None,
        paid_window_start: 0,
        paid_used: 0,
        skip_reason: None,
    }
}

fn dispatch_key(db: &Db, plan: &SourcePlan) -> (i32, String) {
    let at = db
        .sources
        .get(plan.source_id.as_str())
        .and_then(|row| row.next_at.clone())
        .unwrap_or_default();
    (priority(TaskReason::Schedule), at)
}

fn queue_slot(queue: QueueName) -> usize {
    match queue {
        QueueName::Free => 0,
        QueueName::Paid => 1,
        QueueName::Render => 2,
        QueueName::Push => 3,
    }
}

pub fn priority(reason: TaskReason) -> i32 {
    match reason {
        TaskReason::Manual | TaskReason::Replay => 30,
        TaskReason::Follow | TaskReason::Detail | TaskReason::RenderUpgrade => 20,
        TaskReason::Schedule => 10,
    }
}

/// 按计划构造一条任务。定时扫描与人工新建共用这一个构造，避免两套字段。
pub fn make_task(
    plan: &SourcePlan,
    reason: TaskReason,
    now: Timestamp,
) -> Result<AccessTask, PlannerError> {
    Ok(AccessTask {
        task_id: TaskId::new(format!("t_{}", ulid::Ulid::new()))
            .map_err(|source| PlannerError::with_source("任务 ID", source))?,
        source_id: plan.source_id.clone(),
        plan_id: plan.plan_id.clone(),
        accessor: plan.accessor.clone(),
        locator: plan.locator.clone(),
        spec: plan.spec.clone(),
        reason,
        priority: priority(reason),
        queue: plan.queue,
        lease_until: now,
        attempt: 0,
        batch_key: plan.batch_key.clone(),
        pipeline: plan
            .pipeline
            .clone()
            .filter(|value| value.as_array().is_some_and(|items| !items.is_empty())),
        vectorize: plan.vectorize,
        single_locator: false,
        // 定时扫描与人工新建都走日常追加；补历史由下达侧显式改轨道。
        track: strata_model::Track::Forward,
        since: None,
        until: None,
        limit: None,
        generation: plan.generation,
    })
}

fn prepare_source(db: &mut Db, plan: &SourcePlan, today: &str, now: Timestamp) {
    let id = plan.source_id.as_str().to_string();
    let yield_7d = yield_sum(&db.yields, &id, today, 0, 7);
    let today_yield = yield_sum(&db.yields, &id, today, 0, 1);
    let paused = db.paused.contains(plan.queue.label());
    let capped = plan.daily_limit.is_some_and(|limit| today_yield >= limit);
    let total_exhausted = plan
        .total_items
        .is_some_and(|limit| cumulative_yield(&db.yields, plan.source_id.as_str()) >= limit);
    let row = db
        .sources
        .entry(id)
        .or_insert_with(|| new_row(millis(plan.interval), plan.generation));
    let subject = format!("source/{}", plan.source_id);
    if let Some(health) = db.health.get_mut(&subject) {
        if health.status == "misconfigured" && row.generation != plan.generation {
            health.status = "ok".into();
            health.config = 0;
            row.next_at = stamp(now).ok();
            row.generation = plan.generation;
        }
    }
    row.generation = plan.generation;
    if paused {
        row.skip_reason = Some("queue-paused".into());
    } else if plan.paused {
        // 计划级主动中断：不再派发新任务；已开始的任务不受影响，做完即停。
        row.skip_reason = Some("plan-paused".into());
    } else if total_exhausted {
        // 计划累计额度耗尽：按 stopPolicy 记 pause / skip，派发侧凭 total_items 门槛停派。
        row.skip_reason = Some(if plan.on_budget_exhausted == "pause" {
            "quota-paused".into()
        } else {
            "quota-exhausted".into()
        });
    } else if capped {
        row.skip_reason = Some("daily-cap".into());
    } else if matches!(
        row.skip_reason.as_deref(),
        Some("queue-paused" | "plan-paused" | "daily-cap" | "quota-paused" | "quota-exhausted")
    ) {
        row.skip_reason = None;
    }
    if row.last_recompute.as_deref() != Some(today) {
        row.interval_ms = millis(next_interval(&CadenceInput {
            yield_7d,
            floor: plan.floor,
            ceiling: plan.ceiling,
            signal: Duration::ZERO,
            paid: plan.paid,
            adaptive: plan.adaptive,
            fixed: plan.interval,
        }));
        row.last_recompute = Some(today.to_string());
    }
}

fn due_ids(db: &Db, plans: &[SourcePlan], now: Timestamp) -> BTreeSet<String> {
    let today = day_of(now);
    let mut due = BTreeSet::new();
    for plan in plans {
        if !dispatchable(db, plan, &today) {
            continue;
        }
        let due_now = db
            .sources
            .get(plan.source_id.as_str())
            .and_then(|row| row.next_at.as_deref())
            .map(|text| Timestamp::parse(text).map(|at| at <= now).unwrap_or(true))
            .unwrap_or(true);
        if due_now {
            due.insert(plan.source_id.as_str().to_string());
        }
    }
    let keys: Vec<String> = due
        .iter()
        .filter_map(|id| {
            plans
                .iter()
                .find(|plan| plan.source_id.as_str() == id)
                .and_then(|plan| plan.batch_key.clone())
        })
        .collect();
    for plan in plans {
        if plan
            .batch_key
            .as_ref()
            .is_some_and(|key| keys.iter().any(|item| item == key))
            && dispatchable(db, plan, &today)
        {
            due.insert(plan.source_id.as_str().to_string());
        }
    }
    due
}

fn dispatchable(db: &Db, plan: &SourcePlan, today: &str) -> bool {
    let cumulative = cumulative_yield(&db.yields, plan.source_id.as_str());
    plan.enabled
        && !plan.paused
        && !db.paused.contains(plan.queue.label())
        && plan
            .daily_limit
            .is_none_or(|limit| yield_sum(&db.yields, plan.source_id.as_str(), today, 0, 1) < limit)
        && plan.total_items.is_none_or(|limit| cumulative < limit)
        && !matches!(
            db.health
                .get(&format!("source/{}", plan.source_id))
                .map(|health| health.status.as_str()),
            Some("paused" | "misconfigured")
        )
}

/// 某信源跨全部日桶的累计产出，用于计划级 `totalItems` 上限判定。
fn cumulative_yield(yields: &BTreeMap<String, BTreeMap<String, u64>>, source: &str) -> u64 {
    yields
        .get(source)
        .map(|days| days.values().sum())
        .unwrap_or(0)
}

fn status_of(db: &Db, source: &str, now: Timestamp) -> SourceStatus {
    let row = db.sources.get(source);
    let health = db.health.get(&format!("source/{source}"));
    let today = day_of(now);
    SourceStatus {
        next_at: row.and_then(|row| row.next_at.clone()),
        interval_ms: row.map(|row| row.interval_ms).unwrap_or(0),
        health_status: health
            .map(|item| item.status.clone())
            .unwrap_or_else(|| "ok".into()),
        alert: health.is_some_and(|item| item.alert),
        skip_reason: row.and_then(|row| row.skip_reason.clone()),
        budget_used: row.map(|row| row.paid_used).unwrap_or(0),
        last_error: health.and_then(|item| item.last_error.clone()),
        last_ok_at: health.and_then(|item| item.last_ok_at.clone()),
        last_yield_at: row.and_then(|row| row.last_yield_at.clone()),
        yields_7d: yield_sum(&db.yields, source, &today, 0, 7),
        today_yield: yield_sum(&db.yields, source, &today, 0, 1),
    }
}

pub(crate) fn yield_sum(
    yields: &BTreeMap<String, BTreeMap<String, u64>>,
    source: &str,
    today: &str,
    skip: i64,
    len: i64,
) -> u64 {
    let Some(days) = yields.get(source) else {
        return 0;
    };
    (skip..skip + len)
        .filter_map(|back| days_before(today, back))
        .filter_map(|day| days.get(&day).copied())
        .sum()
}

pub(crate) fn day_of(now: Timestamp) -> String {
    stamp(now).unwrap_or_default().chars().take(10).collect()
}

pub(crate) fn days_before(day: &str, back: i64) -> Option<String> {
    let format = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]").ok()?;
    let date = time::Date::parse(day, &format).ok()?;
    let shifted = date.checked_sub(time::Duration::days(back))?;
    shifted.format(&format).ok()
}

pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(crate) fn lease_span(timeout: Duration) -> Duration {
    timeout.saturating_mul(3) / 2
}

pub(crate) fn stamp(now: Timestamp) -> Result<String, PlannerError> {
    now.to_rfc3339()
        .map_err(|source| PlannerError::with_source("时间", source))
}

pub(crate) async fn load_db<P: Persist>(persist: &P) -> Result<Db, PlannerError> {
    let Some(bytes) = persist.load("state").await? else {
        return Ok(Db::default());
    };
    serde_json::from_slice(&bytes)
        .map_err(|source| PlannerError::with_source("控制热数据读写失败", source))
}

pub(crate) async fn save_db<P: Persist>(persist: &P, db: &Db) -> Result<(), PlannerError> {
    let bytes = serde_json::to_vec(db)
        .map_err(|source| PlannerError::with_source("控制热数据读写失败", source))?;
    persist.store("state", &bytes).await
}
