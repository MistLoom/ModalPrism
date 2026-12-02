//! Planner、Runner、节奏与健康。任务租约在控制存储的队列上。

mod cadence;
mod error;
mod health;
mod persist;
mod planner;
mod queue;
mod runner;
mod storage;

pub use cadence::{CadenceInput, next_interval};
pub use error::PlannerError;
pub use health::{Health, Thresholds, counts_toward_health};
pub use persist::{MemoryPersist, Persist};
pub use planner::{Capacities, Planner, SourcePlan, SourceStatus, make_task};
pub use queue::{MemoryQueue, Queue};
pub use runner::{
    BatchCommit, Classified, Handler, Quality, ReceiptBody, Receipts, TaskSuccess, backoff,
};
