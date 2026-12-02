//! 调度器交给 Runner 的访问任务。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::envelope::Locator;
use crate::error::ModelError;
use crate::id::{SourceId, TaskId, Timestamp};

/// 任务进入队列的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskReason {
    Schedule,
    Follow,
    RenderUpgrade,
    Detail,
    Manual,
    Replay,
}

/// 队列。各队列独立计算并发、速率和预算。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueName {
    Free,
    Paid,
    Render,
    Push,
}

/// 采集进度的轨道：同一信源上日常追加与补历史各记一套，互不改写。
///
/// 两套进度分开存放，而不是用同一个位置兼记两种含义——日常追加从上次结束处
/// 继续往前追新，补历史往更早的区间走，两者方向相反，混用会让其中一类把
/// 另一类的位置覆盖掉。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Track {
    /// 日常追加。沿用 `acceptedCursor`，从已确认位置继续，不重置。
    #[default]
    Forward,
    /// 补历史。使用 `backfillCursor`，只由补历史任务推进。
    Backfill,
}

impl Track {
    /// 该轨道在存储状态里的 scope 名。
    ///
    /// 日常追加沿用既有 `cursor`，使升级前已确认的位置继续有效；补历史用单独
    /// 的 scope，两者不会互相读到或覆盖。
    pub fn cursor_scope(self) -> &'static str {
        match self {
            Track::Forward => "cursor",
            Track::Backfill => "backfillCursor",
        }
    }

    /// 接口与日志里的名字。
    pub fn label(self) -> &'static str {
        match self {
            Track::Forward => "forward",
            Track::Backfill => "backfill",
        }
    }
}

impl QueueName {
    /// 队列在存储与接口上的名字。
    pub fn label(self) -> &'static str {
        match self {
            QueueName::Free => "free",
            QueueName::Paid => "paid",
            QueueName::Render => "render",
            QueueName::Push => "push",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessTask {
    pub task_id: TaskId,
    pub source_id: SourceId,
    /// 所属采集计划。去重键带上计划维度，使「一信源多计划/多策略」互不吞并。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    pub accessor: String,
    pub locator: Locator,
    pub spec: Value,
    pub reason: TaskReason,
    pub priority: i32,
    pub queue: QueueName,
    pub lease_until: Timestamp,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_key: Option<String>,
    /// 任务级管道覆盖（第一期第一步）：`None` 或空数组沿用信源默认路径。
    /// 项形与信源/计划 pipeline 一致（when/run/run_if_accepts/binding/for/after/spec）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<Value>,
    /// 是否要求向量化（第一期第一步只预留与透传，不写向量索引）。
    #[serde(default)]
    pub vectorize: bool,
    /// 按指定位置取一次（singleLocator）：本次被接受的执行显式给出了取数地址。
    /// 这类执行即使成功写入原文，也不得推进该信源的已确认日常采集位置；
    /// 与指定地址是否恰好等于信源平时的取数位置无关。
    #[serde(default)]
    pub single_locator: bool,
    /// 本次执行使用的进度轨道。日常追加与补历史各记一套，互不改写。
    #[serde(default)]
    pub track: Track,
    /// 本次执行的业务时间下界（含），RFC3339。来自补历史任务的范围条件。
    ///
    /// 区间是「这次取哪一段」，与进度是两件事：进度决定从哪继续，区间决定本次
    /// 接受哪些条目。缺业务时间的条目在给了边界时不取——无法判断它是否落在
    /// 区间内，收下来会让「这一区间已补齐」不可核对。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// 本次执行的业务时间上界（含），RFC3339。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// 本次执行接受的条目数上限。覆盖计划额度，只对本次生效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    pub generation: u64,
}

/// 计划维度 + 定位符合成为队列去重键。计划为空时退化为纯定位符 JSON（历史兼容）。
pub fn compose_locator_key(plan_id: Option<&str>, locator: &Locator) -> String {
    let body = serde_json::to_string(locator).unwrap_or_default();
    match plan_id {
        Some(plan) if !plan.is_empty() => format!("{plan}\u{1}{body}"),
        _ => body,
    }
}

impl AccessTask {
    /// 队列去重键：同信源、同计划、同定位符视为同一活跃任务。
    pub fn locator_key(&self) -> String {
        compose_locator_key(self.plan_id.as_deref(), &self.locator)
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        self.locator.validate()?;
        if self.accessor.is_empty() || self.batch_key.as_ref().is_some_and(|key| key.is_empty()) {
            return Err(ModelError::InvalidTask);
        }
        if !self.spec.is_object() && !self.spec.is_null() {
            return Err(ModelError::InvalidTask);
        }
        Ok(())
    }
}
