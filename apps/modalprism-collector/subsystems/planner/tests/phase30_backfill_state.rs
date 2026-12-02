//! 回归：补历史的轨道与区间不得因为入队去重而被丢弃。
//!
//! 缺陷形态（现场发现）：补历史任务与同一信源上仍活跃的日常追加任务
//! 共用 `source + locator` 去重键，新任务被跳过后，代码回读「真正活跃的
//! 那条」并执行它。结果本次请求的 `track` 与 `since`/`until` 被静默丢弃，
//! 表现为「补历史下达成功、实际跑的是日常追加、补齐结论永远为空」。
//!
//! 本文件固定两件事：
//!  1. 补历史的结算必须落下 `backfillRange`（判据是走到边界，不是跑过一次）；
//!  2. 该状态的键必须与信源一致，否则读取侧永远查不到（同一缺陷的另一半）。

use std::time::Duration;

use async_trait::async_trait;
use planner::{
    Classified, Handler, MemoryPersist, MemoryQueue, Planner, Quality, Queue, SourcePlan,
    TaskSuccess,
};
use serde_json::json;
use strata_model::{
    AccessTask, Body, FacetKind, LineageInput, Locator, Op, QueueName, SourceId, Target, TaskId,
    TaskReason, Timestamp, Track,
};

fn t(text: &str) -> Timestamp {
    Timestamp::parse(text).unwrap()
}

fn plan() -> SourcePlan {
    SourcePlan {
        source_id: SourceId::new("source/blog").unwrap(),
        plan_id: None,
        locator: Locator::Url {
            url: "https://example.com/feed".into(),
        },
        accessor: "accessor/http".into(),
        queue: QueueName::Free,
        spec: json!({}),
        generation: 1,
        config_hash: "hash-a".into(),
        migration_generation: false,
        timeout: Duration::from_secs(30),
        paid: false,
        budget_requests: None,
        budget_window: Duration::ZERO,
        adaptive: false,
        interval: Duration::from_secs(30 * 60),
        floor: Duration::from_secs(15 * 60),
        ceiling: Duration::from_secs(6 * 60 * 60),
        batch_key: None,
        enabled: true,
        paused: false,
        expected_period: None,
        yield_drop_ratio: 0.3,
        failure_threshold: 5,
        daily_limit: None,
        one_shot: false,
        per_run_items: None,
        total_items: None,
        on_budget_exhausted: "skip".into(),
        stagnation_cycles: None,
        pipeline: None,
        vectorize: false,
        storage_root: None,
        storage_classify: false,
        strategy: None,
    }
}

fn raw_ops(text: &str) -> Vec<Op> {
    vec![
        Op::Ensure {
            identity: "url:https://example.com/post".into(),
            ns: None,
            labels: Default::default(),
            r#as: "p".into(),
        },
        Op::PutFacet {
            target: Target::Alias("p".into()),
            kind: FacetKind::Raw,
            variant: None,
            body: Body::Text { text: text.into() },
            media_type: None,
            lineage: LineageInput {
                inputs: Vec::new(),
                params_hash: "raw".into(),
            },
        },
    ]
}

#[derive(Default)]
struct Run {
    ops: Vec<Op>,
    range_complete: bool,
}

#[async_trait]
impl Handler for Run {
    async fn execute(
        &self,
        _task: &AccessTask,
        _cursor: Option<serde_json::Value>,
    ) -> Result<TaskSuccess, Classified> {
        Ok(TaskSuccess {
            ops: self.ops.clone(),
            cursor: None,
            receipt: None,
            quality: Quality::Ok,
            selector_miss: false,
            blocked: false,
            ttl: None,
            retry_after: None,
            cache_max_age: None,
            expires: None,
            new_resources: 0,
            render_level: None,
            cost: 0,
            adapters: Vec::new(),
            follows: Vec::new(),
            ops_committed: false,
            range_complete: self.range_complete,
        })
    }
}

/// 入队一条带指定轨道与区间的任务。
fn make_task(tag: &str, track: Track) -> AccessTask {
    AccessTask {
        task_id: TaskId::new(format!("t_{tag}")).unwrap(),
        source_id: SourceId::new("source/blog").unwrap(),
        plan_id: None,
        accessor: "accessor/http".into(),
        locator: Locator::Url {
            url: "https://example.com/feed".into(),
        },
        spec: json!({}),
        // 补历史是人工下达的一次性任务，走 Manual 结算路径——
        // 现场那次「参数被丢弃」正是发生在这条路径上。
        reason: TaskReason::Manual,
        priority: 10,
        queue: QueueName::Free,
        lease_until: t("2026-10-01T00:00:00Z"),
        attempt: 0,
        batch_key: None,
        pipeline: None,
        vectorize: false,
        single_locator: false,
        track,
        since: Some("2025-01-01T00:00:00Z".into()),
        until: Some("2026-01-01T00:00:00Z".into()),
        limit: None,
        generation: 1,
    }
}

/// 补历史走到边界时，`backfillRange` 必须落库且键为信源。
///
/// 键不对（例如留空或带错前缀）时，读取侧永远查不到，
/// 补齐结论会静默显示成「未安排」——与「根本没跑过补历史」无从区分。
#[tokio::test]
async fn manual_backfill_records_range_under_source_key() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let task = make_task("bk01", Track::Backfill);
    planner
        .queue()
        .enqueue(std::slice::from_ref(&task))
        .await
        .unwrap();

    planner
        .run(
            &plan(),
            task,
            &Run {
                ops: raw_ops("历史"),
                range_complete: true,
            },
            &(),
            t("2026-10-01T00:00:00Z"),
            t("2026-10-01T05:00:00Z"),
        )
        .await
        .unwrap();

    let state = planner
        .queue()
        .state("backfillRange", "source/blog")
        .await
        .expect("补历史结算必须落下补齐结论，且键为信源");
    assert_eq!(
        state["complete"],
        json!(true),
        "走到边界应记为已补齐: {state}"
    );
    assert_eq!(state["until"], json!("2026-01-01T00:00:00Z"), "{state}");
}

/// 日常追加不产生补齐结论：写进去会让视图把日常追加显示成「未补齐」。
#[tokio::test]
async fn manual_daily_records_no_backfill_range() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let task = make_task("bk02", Track::Forward);
    planner
        .queue()
        .enqueue(std::slice::from_ref(&task))
        .await
        .unwrap();

    planner
        .run(
            &plan(),
            task,
            &Run {
                ops: raw_ops("日常"),
                range_complete: false,
            },
            &(),
            t("2026-10-01T00:00:00Z"),
            t("2026-10-01T05:00:00Z"),
        )
        .await
        .unwrap();

    assert!(
        planner
            .queue()
            .state("backfillRange", "source/blog")
            .await
            .is_none(),
        "日常追加不得写入补齐结论"
    );
}
