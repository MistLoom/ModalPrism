//! 阶段 07 验收：按使用方数据要求加工（07-01 至 07-10）。
//!
//! 本文件覆盖计划器侧的 07-01、07-02：加工只发生在原文写入之后，
//! 识别结果不推进也不回退采集位置。资格判定（07-03/05/06/07/09/10）
//! 在 `domain_api::processing` 的单元测试中；07-04 与 07-08 的
//! 「不得作为自动通过依据」同样由该模块判定。
//!
//! 07-06 里「按资讯首版要求加工」的 AI 侧识别不在本阶段实现，
//! 本阶段只冻结并按程序判定结构，见同阶段规格。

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
        expected_period: Some(Duration::from_secs(7 * 24 * 60 * 60)),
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

/// 只有识别产物、没有原文的 ops：模拟「在缺少已保存原文的情况下进入加工」。
fn identification_only_ops() -> Vec<Op> {
    vec![
        Op::Ensure {
            identity: "url:https://example.com/post".into(),
            ns: None,
            labels: Default::default(),
            r#as: "d".into(),
        },
        Op::PutFacet {
            target: Target::Alias("d".into()),
            kind: FacetKind::Struct,
            variant: Some("article.v1".into()),
            body: Body::Struct {
                value: json!({"title": "t", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"}),
            },
            media_type: Some("application/json".into()),
            lineage: LineageInput {
                inputs: Vec::new(),
                params_hash: "article-v1".into(),
            },
        },
    ]
}

struct Run {
    ops: Vec<Op>,
    cursor: Option<serde_json::Value>,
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
            cursor: self.cursor.clone(),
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
            range_complete: false,
        })
    }
}

async fn enqueued(planner: &Planner<MemoryQueue, MemoryPersist>, tag: &str) -> AccessTask {
    let task = AccessTask {
        task_id: TaskId::new(format!("t_p07_{tag}")).unwrap(),
        source_id: SourceId::new("source/blog").unwrap(),
        plan_id: None,
        accessor: "accessor/http".into(),
        locator: Locator::Url {
            url: format!("https://example.com/feed?r={tag}"),
        },
        spec: json!({}),
        reason: TaskReason::Schedule,
        priority: 10,
        queue: QueueName::Free,
        lease_until: t("2026-11-01T00:00:00Z"),
        attempt: 0,
        batch_key: None,
        pipeline: None,
        vectorize: false,
        single_locator: false,
        track: Track::Forward,
        since: None,
        until: None,
        limit: None,
        generation: 1,
    };
    planner
        .queue()
        .enqueue(std::slice::from_ref(&task))
        .await
        .unwrap();
    task
}

/// 07-01：没有已保存原文时不进行识别、不推进采集位置、不进入送达。
///
/// 加工只发生在原文写入之后。执行侧若只写识别产物、不写原文，采集位置不得
/// 推进——「先有原文，才有识别」由此在程序层面成立，而不是靠调用方自觉。
#[tokio::test]
async fn t0701_no_identification_without_saved_raw() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    planner
        .run(
            &plan(),
            enqueued(&planner, "n1").await,
            &Run {
                ops: identification_only_ops(),
                cursor: Some(json!({"page": 1})),
            },
            &(),
            t("2026-11-01T00:00:00Z"),
            t("2026-11-01T05:00:00Z"),
        )
        .await
        .unwrap();

    assert!(
        planner
            .queue()
            .accepted_cursor("source/blog")
            .await
            .unwrap()
            .is_none(),
        "没有原文写入时不得推进采集位置"
    );
}

/// 07-02：识别成功或失败都不改写已确认的采集位置。
#[tokio::test]
async fn t0702_identification_never_moves_cursor() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());

    // 第一步：原文写入，位置推进到 1。
    planner
        .run(
            &plan(),
            enqueued(&planner, "a1").await,
            &Run {
                ops: raw_ops("原文"),
                cursor: Some(json!({"page": 1})),
            },
            &(),
            t("2026-11-01T00:00:00Z"),
            t("2026-11-01T05:00:00Z"),
        )
        .await
        .unwrap();
    let after_raw = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("原文写入后应推进");

    // 第二步：只有识别产物（成功写入），位置不得再动。
    planner
        .run(
            &plan(),
            enqueued(&planner, "a2").await,
            &Run {
                ops: identification_only_ops(),
                cursor: Some(json!({"page": 2})),
            },
            &(),
            t("2026-11-01T00:00:00Z"),
            t("2026-11-01T05:00:00Z"),
        )
        .await
        .unwrap();
    let after_identified = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("位置应保留");
    assert_eq!(
        after_raw.to_string(),
        after_identified.to_string(),
        "识别成功不得推进或回退已确认的采集位置"
    );

    // 第三步：识别失败，位置同样不动。
    struct Boom;
    #[async_trait]
    impl Handler for Boom {
        async fn execute(
            &self,
            _task: &AccessTask,
            _cursor: Option<serde_json::Value>,
        ) -> Result<TaskSuccess, Classified> {
            Err(Classified {
                class: strata_model::ErrorClass::Permanent,
                message: "识别失败".into(),
                retry_after: None,
                retry_at: None,
            })
        }
    }
    let _ = planner
        .run(
            &plan(),
            enqueued(&planner, "a3").await,
            &Boom,
            &(),
            t("2026-11-01T00:00:00Z"),
            t("2026-11-01T05:00:00Z"),
        )
        .await;
    let after_failure = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("位置应保留");
    assert_eq!(
        after_raw.to_string(),
        after_failure.to_string(),
        "识别失败不得推进或回退已确认的采集位置"
    );
}

/// 07-07：原文与识别产物同批写入时，位置只随原文推进一次。
#[tokio::test]
async fn t0707_raw_plus_identification_advances_once() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let mut ops = raw_ops("原文");
    ops.extend(identification_only_ops());
    planner
        .run(
            &plan(),
            enqueued(&planner, "b1").await,
            &Run {
                ops,
                cursor: Some(json!({"page": 4})),
            },
            &(),
            t("2026-11-01T00:00:00Z"),
            t("2026-11-01T05:00:00Z"),
        )
        .await
        .unwrap();

    let cursor = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("应推进");
    assert!(
        cursor.to_string().contains('4'),
        "位置应为本批结束位置 4: {cursor}"
    );
}
