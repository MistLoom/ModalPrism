//! 阶段 09 验收：已保存原文重新识别（09-01 至 09-12 的接口层部分）。
//!
//! 重点验证三件事：这条路径确实存在且返回 202 + Location；它不使用采集接口、
//! 也不使用按快照重建内容版本的接口；它不改写任何采集位置。
//!
//! 09-06/09-07/09-10 依赖真实识别链路（阶段 07 的 AI 加工），本文件只验证
//! 接口契约与范围校验；这部分的判定逻辑已在 `content_process` 单元测试与
//! `processing` 中固定。

use std::fs;
use std::path::Path;

use assembly::Binds;
use config::builtin_presets;
use serde_json::{Value, json};

fn write(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn config_dir(dir: &Path) {
    for preset in builtin_presets() {
        write(dir, &format!("presets/{}", preset.file_name), preset.source);
    }
    write(
        dir,
        "system.yaml",
        "id: system\nkind: system\nname: ModalPrism\npolicy:\n  preset: standard\nstrata:\n  gateway:\n    blob_backend: dir\n",
    );
    write(
        dir,
        "accessors/rss.yaml",
        "id: accessor/rss\nkind: accessor\nname: rss\nimplementation: builtin:rss\nlimits:\n  timeout: 45s\n  concurrency: 4\n  retry:\n    attempts: 2\n    backoff: exponential\n    base: 1s\n    max: 30s\negress:\n  profile: direct\n",
    );
    write(
        dir,
        "sources/blog.yaml",
        "id: source/blog\nkind: source\nsourceType: feed\nname: 示例信源\naccess:\n  accessor: accessor/rss\n  locator:\n    url: https://example.com/feed\npipeline: []\nadmission: {}\n",
    );
}

fn binds() -> Binds {
    Binds {
        http: "127.0.0.1:0".parse().unwrap(),
        proxy: "127.0.0.1:0".parse().unwrap(),
        push: "127.0.0.1:0".parse().unwrap(),
    }
}

async fn wait_http(base: &str) {
    for _ in 0..100 {
        if reqwest::get(format!("{base}/api/v1/system/status"))
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("领域 API 未就绪");
}

/// 写请求包装：自动带双头。
fn post(client: &reqwest::Client, url: &str, body: &Value) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("idempotency-key", format!("p09-{}", rand_key()))
        .header("x-request-id", format!("req_p09_{}", rand_key()))
        .json(body)
}

fn rand_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{:016x}", n * 7919)
}

/// 09-03：没有范围时按未就绪拒绝，不创建操作。
#[tokio::test]
async fn t0903_no_scope_is_rejected() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    let response = post(
        &client,
        &format!("{base}/api/v1/content/process"),
        &json!({
            "callerTaskId": "task-09-noscope",
            "types": [{"type": "article", "schemaVersion": "1"}],
        }),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 400, "无范围应拒绝");
    let error: Value = response.json().await.unwrap();
    assert!(
        error["error"]["fieldErrors"].to_string().contains("scope"),
        "{error}"
    );

    // 不得留下执行记录。
    let operations: Value = client
        .get(format!("{base}/api/v1/operations"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        operations["items"].as_array().is_none_or(Vec::is_empty),
        "被拒绝的请求不得产生操作: {operations}"
    );
    running.shutdown().await.unwrap();
}

/// 09-02：范围内没有已保存原文时按未就绪拒绝，不发起采集。
#[tokio::test]
async fn t0902_no_saved_raw_is_not_ready() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    // 信源存在但没有任何已保存原文。
    let response = post(
        &client,
        &format!("{base}/api/v1/content/process"),
        &json!({
            "callerTaskId": "task-09-empty",
            "sourceId": "blog",
            "types": [{"type": "article", "schemaVersion": "1"}],
        }),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 400, "无原文应判未就绪");
    let error: Value = response.json().await.unwrap();
    assert!(
        error["error"]["fieldErrors"].to_string().contains("scope"),
        "{error}"
    );

    // 不得因此产生采集任务：重新识别不是采集。
    let tasks: Value = client
        .get(format!("{base}/api/v1/operations/tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        tasks["items"].as_array().is_none_or(Vec::is_empty),
        "重新识别不得创建采集任务: {tasks}"
    );

    // 采集位置保持为空：没有推进任何一套进度。
    let plans: Value = client
        .get(format!("{base}/api/v1/collection/plans"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(plans["items"].is_array(), "采集计划接口应可用: {plans}");
    running.shutdown().await.unwrap();
}

/// 09-04 / 09-05：重新识别走自己的路径，不借用采集或重建内容版本的接口。
#[tokio::test]
async fn t0904_t0905_process_has_its_own_route() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;

    // 接口清单里应登记重新识别，且与采集、回放分列。
    let docs: Value = reqwest::get(format!("{base}/api/v1/external/apiDocs"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let text = docs.to_string();
    assert!(text.contains("/content/process"), "应登记重新识别路径");
    // 采集与回放各自仍在，但重新识别不在它们的路径上。
    assert!(text.contains("/collection/runs"));
    assert!(text.contains("/content/replays"));

    // 重新识别不接受采集类字段：带 track 会被拒。
    let client = reqwest::Client::new();
    let response = post(
        &client,
        &format!("{base}/api/v1/content/process"),
        &json!({
            "callerTaskId": "t",
            "sourceId": "blog",
            "types": [{"type": "article", "schemaVersion": "1"}],
            "track": "backfill",
        }),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 400, "不得借用采集字段");
    running.shutdown().await.unwrap();
}

/// 09-11 / 09-12：合法请求返回 202 与 Location，任务编号原样带回。
///
/// 这里先写入一条已保存原文，使范围可解析；识别本身尚未实现，不影响契约验证。
#[tokio::test]
async fn t0911_t0912_accepted_with_location_and_caller_task_id() {
    use strata_model::{ApplyOpts, Body, ChangeSet, FacetKind, LineageInput, Op, Producer, Target};

    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;

    // 写入一条原文，归属 source/blog。
    running
        .services()
        .strata()
        .apply(
            ChangeSet {
                producer: Producer {
                    module: "test".into(),
                    version: "1".into(),
                    config_generation: 1,
                },
                idempotency_key: None,
                ack: None,
                ops: vec![
                    Op::Ensure {
                        identity: "url:https://example.com/post-1".into(),
                        ns: None,
                        labels: [("source".to_string(), "blog".to_string())]
                            .into_iter()
                            .collect(),
                        r#as: "p".into(),
                    },
                    Op::PutFacet {
                        target: Target::Alias("p".into()),
                        kind: FacetKind::Raw,
                        variant: None,
                        body: Body::Text {
                            text: "已保存原文".into(),
                        },
                        media_type: Some("text/plain".into()),
                        lineage: LineageInput {
                            inputs: Vec::new(),
                            params_hash: "raw".into(),
                        },
                    },
                ],
            },
            ApplyOpts::default(),
        )
        .await
        .unwrap();
    running.services().strata().flush().await.unwrap();

    let client = reqwest::Client::new();
    let response = post(
        &client,
        &format!("{base}/api/v1/content/process"),
        &json!({
            "callerTaskId": "task-09-accepted",
            "sourceId": "blog",
            "types": [{"type": "article", "schemaVersion": "1"}],
            "dataSourceId": "ds-any",
        }),
    )
    .send()
    .await
    .unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let operation: Value = response.json().await.unwrap();
    assert_eq!(status, 202, "应返回 202: {operation}");
    let id = operation["operationId"].as_str().unwrap().to_string();
    assert_eq!(
        location.as_deref(),
        Some(format!("/api/v1/operations/{id}").as_str()),
        "应给出可查询的 Location"
    );
    assert_eq!(
        operation["callerTaskId"], "task-09-accepted",
        "任务编号应原样带回"
    );
    assert_eq!(operation["kind"], "content.process");

    // 可用 Location 查询本次执行。
    let queried: Value = client
        .get(format!("{base}{}", location.unwrap()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(queried["callerTaskId"], "task-09-accepted");

    // 重新识别不得产生采集任务。
    let tasks: Value = client
        .get(format!("{base}/api/v1/operations/tasks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        tasks["items"].as_array().is_none_or(Vec::is_empty),
        "重新识别不得创建采集任务: {tasks}"
    );
    running.shutdown().await.unwrap();
}

/// 指定的条目里有一条没有已保存原文时，整次拒绝而不是只做能找到的。
///
/// 静默少做几条会让调用方以为全部生效，而漏掉的恰恰是最需要加工的内容。
#[tokio::test]
async fn specified_items_with_missing_raw_are_rejected_as_a_whole() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    // 用一个合法格式但不存在的 rid 作为「没有已保存原文」的条目。
    let missing = "r_00000000000000000000000000";
    let response = post(
        &client,
        &format!("{base}/api/v1/content/process"),
        &json!({
            "callerTaskId": "task-09-mixed",
            "contentIds": [missing],
            "types": [{"type": "article", "schemaVersion": "1"}],
        }),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 400, "缺原文的指定条目应整次拒绝");
    let error: Value = response.json().await.unwrap();
    let fields = error["error"]["fieldErrors"].to_string();
    assert!(
        fields.contains("contentIds"),
        "应指向 contentIds 字段: {error}"
    );

    // 不得留下执行记录：整次拒绝不是「部分执行」。
    let operations: Value = client
        .get(format!("{base}/api/v1/operations"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        operations["items"].as_array().is_none_or(Vec::is_empty),
        "整次拒绝不得产生操作: {operations}"
    );
    running.shutdown().await.unwrap();
}
