//! 阶段 05 验收：日常追加与补历史双进度（05-01 至 05-10）。
//!
//! 核心是两套已确认采集位置分开存放、互不改写：日常追加用 `acceptedCursor`
//! 往前追新，补历史用 `backfillCursor` 往更早的区间走。用同一个位置兼记两种
//! 含义时，其中一类会把另一类的位置覆盖掉。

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

#[derive(Default)]
struct Run {
    ops: Vec<Op>,
    cursor: Option<serde_json::Value>,
    /// 本次执行是否走到了区间上界（补历史用）。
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
            range_complete: self.range_complete,
        })
    }
}

/// 直接入队一条指定轨道的任务。
///
/// 补历史与按址取一次是人工指定范围的下达，不受计划节律约束；`run` 要求任务
/// 已在队列中（结算时确认），所以先入队再执行。
///
/// `reason` 用 `Schedule`：这条路径按批式提交处理，逐批 `apply` 并推进游标，
/// 与真实采集一致；`Manual` 会走一次性路径并在结算时按任务号确认，而本测试
/// 未走完整租约流程。每条任务用独立定位符与任务号，避免队列去重或号段冲突。
async fn enqueue_and_take(
    planner: &Planner<MemoryQueue, MemoryPersist>,
    track: Track,
    tag: &str,
) -> AccessTask {
    let task = AccessTask {
        task_id: TaskId::new(format!("t_p05_{tag}")).unwrap(),
        source_id: SourceId::new("source/blog").unwrap(),
        plan_id: None,
        accessor: "accessor/http".into(),
        locator: Locator::Url {
            url: format!("https://example.com/feed?round={tag}"),
        },
        spec: json!({}),
        reason: TaskReason::Schedule,
        priority: 10,
        queue: QueueName::Free,
        lease_until: t("2026-10-01T00:00:00Z"),
        attempt: 0,
        batch_key: None,
        pipeline: None,
        vectorize: false,
        single_locator: false,
        track,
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

async fn run_once(
    planner: &Planner<MemoryQueue, MemoryPersist>,
    track: Track,
    tag: &str,
    cursor: serde_json::Value,
    text: &str,
) {
    planner
        .run(
            &plan(),
            enqueue_and_take(planner, track, tag).await,
            &Run {
                ops: raw_ops(text),
                cursor: Some(cursor),
                ..Default::default()
            },
            &(),
            t("2026-10-01T00:00:00Z"),
            t("2026-10-01T05:00:00Z"),
        )
        .await
        .unwrap();
}

/// 05-01：两套位置分开记录，互不覆盖。
#[tokio::test]
async fn t0501_two_tracks_are_stored_separately() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    run_once(&planner, Track::Forward, "r10", json!({"page": 5}), "日常").await;
    run_once(&planner, Track::Backfill, "r11", json!({"page": 1}), "历史").await;

    let forward = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .expect("应有日常追加位置");
    let backfill = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Backfill)
        .await
        .unwrap()
        .expect("应有补历史位置");

    assert!(
        forward.to_string().contains('5'),
        "日常位置应为 5: {forward}"
    );
    assert!(
        backfill.to_string().contains('1'),
        "补历史位置应为 1: {backfill}"
    );
    assert_ne!(
        forward.to_string(),
        backfill.to_string(),
        "两套位置不得混成同一份"
    );
}

/// 05-03：补历史不改写日常追加位置。
#[tokio::test]
async fn t0503_backfill_does_not_touch_forward_cursor() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    run_once(&planner, Track::Forward, "r12", json!({"page": 9}), "日常").await;
    let before = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .expect("日常位置应已存在");

    // 补历史向更早区间推进，日常位置必须原样。
    run_once(&planner, Track::Backfill, "r13", json!({"page": 3}), "历史").await;
    let after = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .expect("日常位置应保留");

    assert_eq!(
        before.to_string(),
        after.to_string(),
        "补历史不得改写日常追加的已确认位置"
    );
}

/// 05-02：日常追加从已确认位置继续，不重置。
#[tokio::test]
async fn t0502_forward_resumes_from_accepted_cursor() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    run_once(
        &planner,
        Track::Forward,
        "r14",
        json!({"page": 4}),
        "第一轮",
    )
    .await;

    struct Observe {
        seen: std::sync::Mutex<Option<Option<serde_json::Value>>>,
    }
    #[async_trait]
    impl Handler for Observe {
        async fn execute(
            &self,
            _task: &AccessTask,
            cursor: Option<serde_json::Value>,
        ) -> Result<TaskSuccess, Classified> {
            *self.seen.lock().unwrap() = Some(cursor);
            Ok(TaskSuccess {
                ops: raw_ops("第二轮"),
                cursor: Some(json!({"page": 5})),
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
    let observe = Observe {
        seen: std::sync::Mutex::new(None),
    };
    planner
        .run(
            &plan(),
            enqueue_and_take(&planner, Track::Forward, "r24").await,
            &observe,
            &(),
            t("2026-10-01T00:00:00Z"),
            t("2026-10-01T05:00:00Z"),
        )
        .await
        .unwrap();

    let seen = observe.seen.lock().unwrap().clone().flatten();
    let seen = seen.expect("应从已确认位置继续，而不是空值");
    assert!(seen.to_string().contains('4'), "应从上一次位置继续: {seen}");
}

/// 05-06：按指定网址取一次不推进日常追加位置。
#[tokio::test]
async fn t0506_single_locator_does_not_advance_forward_cursor() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    run_once(&planner, Track::Forward, "r15", json!({"page": 2}), "日常").await;
    let before = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .expect("日常位置应已存在");

    // 按址取一次：原文成功写入，但不得推进日常位置。
    let mut single = enqueue_and_take(&planner, Track::Forward, "r25").await;
    single.single_locator = true;
    planner
        .run(
            &plan(),
            single,
            &Run {
                ops: raw_ops("单页"),
                cursor: Some(json!({"page": 99})),
                ..Default::default()
            },
            &(),
            t("2026-10-01T00:00:00Z"),
            t("2026-10-01T05:00:00Z"),
        )
        .await
        .unwrap();

    let after = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .expect("日常位置应保留");

    assert_eq!(
        before.to_string(),
        after.to_string(),
        "按指定网址取一次不得推进日常追加位置"
    );
}

/// 05-07 / 05-08：原文写入只推进本套位置；识别不改写任一套。
#[tokio::test]
async fn t0507_t0508_only_raw_write_advances_its_own_track() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    run_once(&planner, Track::Forward, "r16", json!({"page": 6}), "日常").await;

    // 补历史批次只写识别产物（无原文）：补历史位置不推进，日常位置也不动。
    let forward_before = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .expect("日常位置应存在");
    planner
        .run(
            &plan(),
            enqueue_and_take(&planner, Track::Backfill, "r22").await,
            &Run {
                ops: vec![
                    Op::Ensure {
                        identity: "url:https://example.com/post".into(),
                        ns: None,
                        labels: Default::default(),
                        r#as: "d".into(),
                    },
                    Op::PutFacet {
                        target: Target::Alias("d".into()),
                        kind: FacetKind::Text,
                        variant: Some("article.body".into()),
                        body: Body::Text {
                            text: "识别产物".into(),
                        },
                        media_type: None,
                        lineage: LineageInput {
                            inputs: Vec::new(),
                            params_hash: "article-v1".into(),
                        },
                    },
                ],
                cursor: Some(json!({"page": 0})),
                ..Default::default()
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
            .accepted_cursor_on("source/blog", Track::Backfill)
            .await
            .unwrap()
            .is_none(),
        "没有原文写入时补历史位置不得推进"
    );
    let forward_after = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .expect("日常位置应保留");
    assert_eq!(
        forward_before.to_string(),
        forward_after.to_string(),
        "识别不得改写日常追加位置"
    );
}

/// 05-09：dryRun 不推进任一套位置。
///
/// dryRun 的任务只读不写原文，因此两套位置都不推进——这与「原文写入才推进」
/// 是同一条规则的两种表现。
#[tokio::test]
async fn t0509_dry_run_advances_neither_track() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    for track in [Track::Forward, Track::Backfill] {
        // 两次下达用不同任务号：同号入队会被判为重复。
        let tag = match track {
            Track::Forward => "r23a",
            Track::Backfill => "r23b",
        };
        planner
            .run(
                &plan(),
                enqueue_and_take(&planner, track, tag).await,
                &Run {
                    // 试运行不写原文，只给出游标。
                    ops: Vec::new(),
                    cursor: Some(json!({"page": 7})),
                    ..Default::default()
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
                .accepted_cursor_on("source/blog", track)
                .await
                .unwrap()
                .is_none(),
            "{} 轨道在试运行后不得推进",
            track.label()
        );
    }
}

/// 05-01 / 05-03 的组合：两套轨道交错推进，互不影响。
#[tokio::test]
async fn tracks_interleave_without_overwriting_each_other() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    run_once(
        &planner,
        Track::Forward,
        "r17",
        json!({"page": 10}),
        "日常1",
    )
    .await;
    run_once(
        &planner,
        Track::Backfill,
        "r18",
        json!({"page": 8}),
        "历史1",
    )
    .await;
    run_once(
        &planner,
        Track::Forward,
        "r19",
        json!({"page": 11}),
        "日常2",
    )
    .await;
    run_once(
        &planner,
        Track::Backfill,
        "r20",
        json!({"page": 7}),
        "历史2",
    )
    .await;

    let forward = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Forward)
        .await
        .unwrap()
        .unwrap();
    let backfill = planner
        .queue()
        .accepted_cursor_on("source/blog", Track::Backfill)
        .await
        .unwrap()
        .unwrap();

    assert!(
        forward.to_string().contains("11"),
        "日常位置应为 11: {forward}"
    );
    assert!(
        backfill.to_string().contains('7'),
        "补历史位置应为 7: {backfill}"
    );
}

/// 30-09：补齐判据是「走到边界」，不是「跑过一次」。
///
/// 未走到 `until` 的区间必须记为未补齐，并保留本次请求的范围——视图据此
/// 显示「仍需继续」，而不是把只覆盖了部分区间的任务显示成已完成。
#[tokio::test]
async fn backfill_range_incomplete_is_recorded_as_incomplete() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let mut task = enqueue_and_take(&planner, Track::Backfill, "r30a").await;
    task.since = Some("2026-01-01T00:00:00Z".into());
    task.until = Some("2026-06-01T00:00:00Z".into());
    planner
        .run(
            &plan(),
            task,
            &Run {
                ops: raw_ops("历史片段"),
                cursor: Some(json!({"page": 2})),
                range_complete: false,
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
        .expect("补历史结束应留下补齐结论");
    assert_eq!(
        state["complete"],
        json!(false),
        "未走到边界不得记为已补齐: {state}"
    );
    assert_eq!(
        state["until"],
        json!("2026-06-01T00:00:00Z"),
        "应保留本次范围: {state}"
    );
}

/// 30-09：走到边界时记为已补齐。
#[tokio::test]
async fn backfill_range_reaching_boundary_is_complete() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let mut task = enqueue_and_take(&planner, Track::Backfill, "r30b").await;
    task.until = Some("2025-01-01T00:00:00Z".into());
    planner
        .run(
            &plan(),
            task,
            &Run {
                ops: raw_ops("历史到头"),
                cursor: Some(json!({"page": 3})),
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
        .expect("补历史结束应留下补齐结论");
    assert_eq!(state["complete"], json!(true), "{state}");
}

/// 日常追加没有区间补齐的概念：不得因它把视图显示成「未补齐」。
#[tokio::test]
async fn forward_track_writes_no_backfill_range_state() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    run_once(&planner, Track::Forward, "r30c", json!({"page": 4}), "日常").await;
    assert!(
        planner
            .queue()
            .state("backfillRange", "source/blog")
            .await
            .is_none(),
        "日常追加不得写入补齐结论"
    );
}
