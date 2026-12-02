//! 阶段 07 验收补充：07-06「按使用方数据要求加工」的端到端用例。
//!
//! 此前该场景的 AI 侧识别未实现，只有计划器侧的 07-01/07-02 验收。
//! 现在识别引擎（`domain-api::engine`）已可插拔、默认引擎可执行，这里补上
//! 从 HTTP 接口到执行结论的完整链路：写入已保存原文 → 下达加工请求 →
//! 查询执行结论。
//!
//! 固定三件事：
//! 1. 声明式能取到的字段按声明填进结果项，结果可送达；
//! 2. 交给模型抽取的字段取不到时不假装成功——该结果项留在待审，
//!    不作为自动通过依据（07-04/07-08 的判定即来源于此）；
//! 3. 全程不创建采集任务、不改写采集位置。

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

async fn post(client: &reqwest::Client, url: &str, body: &Value) -> reqwest::Response {
    client
        .post(url)
        .header("idempotency-key", "phase07-e2e-0001")
        .header("x-request-id", "phase07-e2e-req-0001")
        .json(body)
        .send()
        .await
        .unwrap()
}

/// 写入一条归属 source/blog 的已保存原文。
async fn save_raw(running: &modalprism_collector::Running) {
    use strata_model::{ApplyOpts, Body, ChangeSet, FacetKind, LineageInput, Op, Producer, Target};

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
                            text: "这是一篇用于加工验收的已保存原文。".into(),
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
}

/// 轮询到操作结束，返回最终的操作表示。
async fn wait_operation(base: &str, location: &str) -> Value {
    let client = reqwest::Client::new();
    for _ in 0..100 {
        let operation: Value = client
            .get(format!("{base}{location}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let status = operation["status"].as_str().unwrap_or_default();
        if !matches!(status, "queued" | "running") {
            return operation;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("操作未在期限内结束: {location}");
}

async fn no_collection_tasks(base: &str) -> bool {
    let tasks: Value = reqwest::get(format!("{base}/api/v1/operations/tasks"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    tasks["items"].as_array().is_none_or(Vec::is_empty)
}

/// 07-06：声明式能取到的字段按声明填充，整条可送达。
#[tokio::test]
async fn declarative_fields_are_filled_per_declaration() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    save_raw(&running).await;
    let client = reqwest::Client::new();

    let response = post(
        &client,
        &format!("{base}/api/v1/content/process"),
        &json!({
            "callerTaskId": "task-07-e2e-ok",
            "sourceId": "blog",
            "dataSourceId": "ds-e2e",
            "types": [{
                "type": "article",
                "schemaVersion": "1",
                "fields": [
                    {"key": "body", "from": {"kind": "text", "path": "text"}},
                    {"key": "title", "from": {"kind": "const", "value": "验收标题"}}
                ]
            }]
        }),
    )
    .await;
    assert_eq!(response.status(), 202, "合法请求应返回 202");
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .expect("应给出 Location");

    let operation = wait_operation(&base, &location).await;
    let summary = operation["resultSummary"]["summary"].clone();
    assert!(
        !summary.is_null(),
        "执行结论应含加工小结: {operation}"
    );
    assert_eq!(
        summary["deliverable"], 1,
        "声明式字段齐备时应可送达: {summary}"
    );
    assert!(no_collection_tasks(&base).await, "加工不得创建采集任务");

    // 识别结果应已追加为新版本：原文资源上出现 struct 面（旧快照保留不覆盖）。
    let rid = strata_model::Rid::parse(&summary["items"][0]["contentId"].as_str().unwrap()).unwrap();
    let kinds = running
        .services()
        .strata()
        .kinds(&rid, true)
        .await
        .unwrap();
    assert!(
        kinds.iter().any(|summary| summary.kind.as_str() == "struct"),
        "加工结果应作为 struct 面新版本落库: {kinds:?}"
    );

    running.shutdown().await.unwrap();
}

/// 07-06 / 07-04：交给模型的字段取不到时留待审，不作为自动通过依据。
#[tokio::test]
async fn model_field_keeps_item_pending_not_auto_passable() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    save_raw(&running).await;
    let client = reqwest::Client::new();

    let response = post(
        &client,
        &format!("{base}/api/v1/content/process"),
        &json!({
            "callerTaskId": "task-07-e2e-model",
            "sourceId": "blog",
            "dataSourceId": "ds-e2e",
            "types": [{
                "type": "article",
                "schemaVersion": "1",
                "fields": [
                    {"key": "body", "from": {"kind": "text", "path": "text"}},
                    {"key": "topic", "from": {"kind": "model", "hint": "判定文章主题"}}
                ]
            }]
        }),
    )
    .await;
    assert_eq!(response.status(), 202);
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .expect("应给出 Location");

    let operation = wait_operation(&base, &location).await;
    let summary = operation["resultSummary"]["summary"].clone();
    assert_eq!(
        summary["deliverable"], 0,
        "模型字段未补齐时不得自动通过: {summary}"
    );
    assert!(no_collection_tasks(&base).await, "加工不得创建采集任务");

    running.shutdown().await.unwrap();
}
