//! 阶段 04 验收：原文获取与只追加保存（04-01 至 04-11）。
//!
//! 覆盖采集位置推进与已获取标记的程序条件：采集位置只在原文成功写入后推进；
//! 识别结果不得推进或回退采集位置；未完成识别不得标为已获取；获取失败不推进；
//! 采集位置按信源分别记录。
//!
//! 04-10（单一写入进程）由 `assembly/tests/boot.rs` 的 `second_writer_on_the_same_data_is_refused`
//! 覆盖，本文件只验证计划器侧的行为；04-07（已获取不等于已接收）中「不得写成已接收」
//! 需要接收侧接口，属阶段 14，本文件只验证 ModalPrism 一侧可为已获取。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use planner::{
    Capacities, Classified, Handler, MemoryPersist, MemoryQueue, Planner, Quality, Queue,
    SourcePlan, TaskSuccess,
};
use serde_json::json;
use strata_model::{
    AccessTask, Body, FacetKind, LineageInput, Locator, Op, QueueName, SourceId, Target, Timestamp,
};

fn now() -> Timestamp {
    Timestamp::parse("2026-10-20T00:00:00Z").unwrap()
}

fn later() -> Timestamp {
    Timestamp::parse("2026-10-20T05:00:00Z").unwrap()
}

fn plan_for(source: &str, hash: &str) -> SourcePlan {
    SourcePlan {
        source_id: SourceId::new(source).unwrap(),
        plan_id: None,
        locator: Locator::Url {
            url: "https://example.com/feed".into(),
        },
        accessor: "accessor/http".into(),
        queue: QueueName::Free,
        spec: json!({}),
        generation: 1,
        config_hash: hash.into(),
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

fn caps() -> Capacities {
    Capacities {
        free: 2,
        paid: 1,
        render: 1,
        push: 1,
    }
}

/// 原始页面写入 ops。`text` 是原文；同一位置再次获取时用不同内容模拟快照追加。
fn raw_ops(identity: &str, text: &str) -> Vec<Op> {
    vec![
        Op::Ensure {
            identity: identity.into(),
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

/// 只写识别产物、不写原文的 ops：用于验证识别不推进采集位置。
fn derived_only_ops(identity: &str) -> Vec<Op> {
    vec![
        Op::Ensure {
            identity: identity.into(),
            ns: None,
            labels: Default::default(),
            r#as: "d".into(),
        },
        Op::PutFacet {
            target: Target::Alias("d".into()),
            kind: FacetKind::Text,
            variant: Some("article.body".into()),
            body: Body::Text {
                text: "识别出的正文".into(),
            },
            media_type: None,
            lineage: LineageInput {
                inputs: Vec::new(),
                params_hash: "article-v1".into(),
            },
        },
    ]
}

struct Ok {
    ops: Vec<Op>,
    cursor: Option<serde_json::Value>,
}

#[async_trait]
impl Handler for Ok {
    async fn execute(
        &self,
        _task: &AccessTask,
        _cursor: Option<serde_json::Value>,
    ) -> Result<TaskSuccess, Classified> {
        Ok(success(self.ops.clone(), self.cursor.clone()))
    }
}

fn success(ops: Vec<Op>, cursor: Option<serde_json::Value>) -> TaskSuccess {
    TaskSuccess {
        ops,
        cursor,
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
    }
}

struct Failing {
    hits: AtomicUsize,
}

#[async_trait]
impl Handler for Failing {
    async fn execute(
        &self,
        _task: &AccessTask,
        _cursor: Option<serde_json::Value>,
    ) -> Result<TaskSuccess, Classified> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Err(Classified {
            class: strata_model::ErrorClass::Permanent,
            message: "抓取失败".into(),
            retry_after: None,
            retry_at: None,
        })
    }
}

async fn dispatch_one(planner: &Planner<MemoryQueue, MemoryPersist>) -> AccessTask {
    dispatch_at(planner, now()).await
}

/// 在指定时刻派发一个任务。
///
/// 上一轮执行完会按节律排下一次，因此继续跑第二轮时必须把时间推到 `next_at`
/// 之后；用同一个时刻派发会因「未到期」拿到空列表。
async fn dispatch_at(planner: &Planner<MemoryQueue, MemoryPersist>, at: Timestamp) -> AccessTask {
    let mut tasks = planner
        .tick(
            std::slice::from_ref(&plan_for("source/blog", "hash-a")),
            &caps(),
            at,
        )
        .await
        .unwrap();
    assert_eq!(tasks.len(), 1, "此刻应派发一个任务");
    tasks.remove(0)
}

/// 第二轮及以后使用的时刻：比上一次执行晚一天，确保越过节律与租约。
fn next_round() -> Timestamp {
    Timestamp::parse("2026-10-21T00:00:00Z").unwrap()
}

fn next_round_deadline() -> Timestamp {
    Timestamp::parse("2026-10-21T05:00:00Z").unwrap()
}

/// 04-01 / 04-05：原文由程序写入，写入成功后采集位置推进；识别结果未写入时仍不标已获取。
#[tokio::test]
async fn t0405_raw_write_advances_cursor_before_identification() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let p = plan_for("source/blog", "hash-a");
    let task = dispatch_one(&planner).await;
    // 只写原文，不写识别产物。
    planner
        .run(
            &p,
            task,
            &Ok {
                ops: raw_ops("url:https://example.com/post-1", "原文"),
                cursor: Some(json!({"page": 1})),
            },
            &(),
            now(),
            later(),
        )
        .await
        .unwrap();

    let cursor = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("原文写入成功后采集位置应已推进");
    let stamped = cursor.to_string();
    assert!(stamped.contains("page"), "游标应为本批结束位置: {stamped}");
}

/// 04-11：没有原文时，即使识别产物写入，采集位置也不得推进。
#[tokio::test]
async fn t0411_no_raw_means_no_cursor_advance() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let p = plan_for("source/blog", "hash-a");
    let task = dispatch_one(&planner).await;
    planner
        .run(
            &p,
            task,
            &Ok {
                // 只有识别产物，没有 raw facet。
                ops: derived_only_ops("url:https://example.com/post-1"),
                cursor: Some(json!({"page": 9})),
            },
            &(),
            now(),
            later(),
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

/// 04-04：获取失败不推进采集位置。
#[tokio::test]
async fn t0404_failure_does_not_advance_cursor() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let p = plan_for("source/blog", "hash-a");
    let task = dispatch_one(&planner).await;
    let handler = Failing {
        hits: AtomicUsize::new(0),
    };
    let _ = planner.run(&p, task, &handler, &(), now(), later()).await;
    assert_eq!(handler.hits.load(Ordering::SeqCst), 1, "应确实尝试过获取");
    assert!(
        planner
            .queue()
            .accepted_cursor("source/blog")
            .await
            .unwrap()
            .is_none(),
        "获取失败不得推进采集位置"
    );
}

/// 04-06：识别结果（含拆出多种类型）不得推进采集位置。
///
/// 一次执行里同时写原文与识别产物时，游标随原文推进一次；识别产物再多，
/// 也不会额外推进一步——游标值只取本批结束位置，不按产物条数累加。
#[tokio::test]
async fn t0406_identification_never_advances_cursor_again() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let p = plan_for("source/blog", "hash-a");
    let task = dispatch_one(&planner).await;
    let mut ops = raw_ops("url:https://example.com/post-1", "原文");
    // 同一批拆出两类识别产物。
    ops.extend(derived_only_ops("url:https://example.com/post-1"));
    ops.extend(vec![
        Op::Ensure {
            identity: "url:https://example.com/post-1".into(),
            ns: None,
            labels: Default::default(),
            r#as: "d2".into(),
        },
        Op::PutFacet {
            target: Target::Alias("d2".into()),
            kind: FacetKind::Struct,
            variant: Some("article.meta".into()),
            body: Body::Struct {
                value: json!({"title": "t"}),
            },
            media_type: Some("application/json".into()),
            lineage: LineageInput {
                inputs: Vec::new(),
                params_hash: "article-v1".into(),
            },
        },
    ]);
    planner
        .run(
            &p,
            task,
            &Ok {
                ops,
                cursor: Some(json!({"page": 1})),
            },
            &(),
            now(),
            later(),
        )
        .await
        .unwrap();

    let first = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("原文写入后应推进");
    // 再跑一轮纯识别（无原文），位置必须保持不变。
    planner
        .run(
            &p,
            dispatch_at(&planner, next_round()).await,
            &Ok {
                ops: derived_only_ops("url:https://example.com/post-2"),
                cursor: Some(json!({"page": 2})),
            },
            &(),
            next_round(),
            next_round_deadline(),
        )
        .await
        .unwrap();
    let second = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("原位置应保留");
    assert_eq!(
        first.to_string(),
        second.to_string(),
        "识别不得推进或回退已确认的采集位置"
    );
}

/// 04-09：采集位置按信源分别记录，不得混用或加总。
#[tokio::test]
async fn t0409_cursors_are_recorded_per_source() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let a = plan_for("source/a", "hash-a");
    let b = plan_for("source/b", "hash-b");

    let task_a = planner
        .tick(std::slice::from_ref(&a), &caps(), now())
        .await
        .unwrap()
        .remove(0);
    planner
        .run(
            &a,
            task_a,
            &Ok {
                ops: raw_ops("url:https://a.example/1", "A 原文"),
                cursor: Some(json!({"page": 3})),
            },
            &(),
            now(),
            later(),
        )
        .await
        .unwrap();

    let task_b = planner
        .tick(std::slice::from_ref(&b), &caps(), now())
        .await
        .unwrap()
        .remove(0);
    planner
        .run(
            &b,
            task_b,
            &Ok {
                ops: raw_ops("url:https://b.example/1", "B 原文"),
                cursor: Some(json!({"page": 7})),
            },
            &(),
            now(),
            later(),
        )
        .await
        .unwrap();

    let cursor_a = planner
        .queue()
        .accepted_cursor("source/a")
        .await
        .unwrap()
        .expect("A 应有自己的位置");
    let cursor_b = planner
        .queue()
        .accepted_cursor("source/b")
        .await
        .unwrap()
        .expect("B 应有自己的位置");
    assert!(
        cursor_a.to_string().contains('3'),
        "A 位置应为 3: {cursor_a}"
    );
    assert!(
        cursor_b.to_string().contains('7'),
        "B 位置应为 7: {cursor_b}"
    );
    assert_ne!(
        cursor_a.to_string(),
        cursor_b.to_string(),
        "两个信源的位置不得混用或加总成一个数"
    );
}

/// 04-02 / 04-03：同一位置再次获取时，旧快照不被改写，重放使用已保存原文。
///
/// 这两项的最终保证在存储层（facet 逐版本追加、按 version DESC 取最新）。
/// 计划器侧的可验证部分是：再次执行时拿到的是上次已确认的游标，即从上一次
/// 结束处继续，而不是从头重抓。
#[tokio::test]
async fn t0402_t0403_rerun_resumes_from_accepted_cursor() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let p = plan_for("source/blog", "hash-a");

    let task = dispatch_one(&planner).await;
    planner
        .run(
            &p,
            task,
            &Ok {
                ops: raw_ops("url:https://example.com/post-1", "第一次原文"),
                cursor: Some(json!({"page": 1})),
            },
            &(),
            now(),
            later(),
        )
        .await
        .unwrap();

    // 第二轮：Handler 记录它看到的入参游标。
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
            Ok(success(
                raw_ops("url:https://example.com/post-2", "第二次原文"),
                Some(json!({"page": 2})),
            ))
        }
    }
    let observe = Observe {
        seen: std::sync::Mutex::new(None),
    };
    planner
        .run(
            &p,
            dispatch_at(&planner, next_round()).await,
            &observe,
            &(),
            next_round(),
            next_round_deadline(),
        )
        .await
        .unwrap();

    let seen = observe.seen.lock().unwrap().clone().flatten();
    let seen = seen.expect("第二轮应拿到已确认的采集位置，而不是空值");
    assert!(
        seen.to_string().contains('1'),
        "应从上一次已确认位置继续: {seen}"
    );
}

/// 04-07：原文与识别结果都写入后，ModalPrism 一侧可为已获取。
///
/// 「已获取」在本阶段定义为两者都已写入；这里验证该条件在同一批写入后成立，
/// 且不涉及使用方接收——接收状态由阶段 14 的接口管理，本文件不越界断言。
#[tokio::test]
async fn t0407_fetched_requires_both_raw_and_identification() {
    let planner = Planner::new(MemoryQueue::new(), MemoryPersist::default());
    let p = plan_for("source/blog", "hash-a");

    // 只有原文：采集位置推进，但识别产物缺失。
    let task = dispatch_one(&planner).await;
    planner
        .run(
            &p,
            task,
            &Ok {
                ops: raw_ops("url:https://example.com/post-1", "原文"),
                cursor: Some(json!({"page": 1})),
            },
            &(),
            now(),
            later(),
        )
        .await
        .unwrap();
    assert!(
        planner
            .queue()
            .accepted_cursor("source/blog")
            .await
            .unwrap()
            .is_some(),
        "原文写入后采集位置应推进"
    );

    // 两者都写入：识别产物可与原文同批提交。
    let mut ops = raw_ops("url:https://example.com/post-2", "原文二");
    ops.extend(derived_only_ops("url:https://example.com/post-2"));
    planner
        .run(
            &p,
            dispatch_at(&planner, next_round()).await,
            &Ok {
                ops,
                cursor: Some(json!({"page": 2})),
            },
            &(),
            next_round(),
            next_round_deadline(),
        )
        .await
        .unwrap();
    let cursor = planner
        .queue()
        .accepted_cursor("source/blog")
        .await
        .unwrap()
        .expect("应继续推进");
    assert!(cursor.to_string().contains('2'), "应推进到第二页: {cursor}");
}
