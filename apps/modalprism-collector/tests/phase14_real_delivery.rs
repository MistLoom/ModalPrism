//! 阶段 14 验收：加工结果向真实 HTTP 接收口送达。
//!
//! 与阶段 08 的区别：08 用进程内的假接收口验证判定逻辑本身；这里从
//! collector 启动、公开接口下达，到真实 TCP HTTP 接收口（标准 HTTP 报文
//! 往返）为止走完整链路，固定三件事：
//!
//! 1. 接收口返回 2xx，送达判定为成功，包内原样带回任务编号与结果项；
//! 2. 接收口返回 5xx，送达判定为失败且原因可核对，但执行本身不失败——
//!    送达成败不改动采集位置，也不取消已获取内容；
//! 3. 全程不创建采集任务。

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use assembly::Binds;
use config::builtin_presets;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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

/// 真实 HTTP 接收口：标准报文往返，按固定状态码应答并记录收到的请求体。
struct RealIngest {
    url: String,
    hits: Arc<AtomicUsize>,
    bodies: Arc<std::sync::Mutex<Vec<String>>>,
    _task: tokio::task::JoinHandle<()>,
}

async fn real_ingest(status: u16) -> RealIngest {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hits_task = Arc::clone(&hits);
    let bodies_task = Arc::clone(&bodies);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let hits = Arc::clone(&hits_task);
            let bodies = Arc::clone(&bodies_task);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let Ok(read) = socket.read(&mut buf).await else {
                    return;
                };
                let text = String::from_utf8_lossy(&buf[..read]).to_string();
                if let Some((_, body)) = text.split_once("\r\n\r\n") {
                    bodies.lock().unwrap().push(body.to_string());
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let reason = if (200..300).contains(&status) {
                    "OK"
                } else {
                    "Internal Server Error"
                };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    RealIngest {
        url: format!("http://{addr}/v1/ingest/prism/packages"),
        hits,
        bodies,
        _task: task,
    }
}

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
                            text: "这是一篇用于送达验收的已保存原文。".into(),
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

async fn process_with_ingest(base: &str, ingest_url: &str) -> (reqwest::Response, String) {
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/content/process"))
        .header("idempotency-key", "phase14-e2e-0001")
        .header("x-request-id", "phase14-e2e-req-0001")
        .json(&json!({
            "callerTaskId": "task-14-e2e",
            "sourceId": "blog",
            "dataSourceId": "ds-14",
            "ingestUrl": ingest_url,
            "types": [{
                "type": "article",
                "schemaVersion": "1",
                "fields": [{"key": "body", "from": {"kind": "text", "path": "text"}}]
            }]
        }))
        .send()
        .await
        .unwrap();
    let location = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .expect("应给出 Location");
    (response, location)
}

/// 14-01：向真实接收口送达并得到 2xx，包内原样带回任务编号与结果项。
#[tokio::test]
async fn delivery_to_real_receiver_succeeds() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    save_raw(&running).await;
    let receiver = real_ingest(200).await;

    let (response, location) = process_with_ingest(&base, &receiver.url).await;
    assert_eq!(response.status(), 202, "合法请求应返回 202");

    let operation = wait_operation(&base, &location).await;
    assert_eq!(
        operation["status"], "succeeded",
        "执行应成功: {operation}"
    );
    assert_eq!(receiver.hits.load(Ordering::SeqCst), 1, "应送达一次");
    let bodies = receiver.bodies.lock().unwrap();
    assert!(!bodies.is_empty(), "接收口应收到送达包");
    let package: Value = serde_json::from_str(&bodies[0]).expect("送达包应为 JSON");
    assert_eq!(package["callerTaskId"], "task-14-e2e", "任务编号原样带回");
    assert_eq!(
        package["dataSourceId"], "ds-14",
        "数据来源编号原样带回"
    );
    assert!(
        package["items"].as_array().is_some_and(|items| !items.is_empty()),
        "送达包应含结果项: {package}"
    );
    assert!(no_collection_tasks(&base).await, "送达不得创建采集任务");

    running.shutdown().await.unwrap();
}

/// 14-02：接收口返回 5xx，送达失败原因可核对，执行仍给出完整结论；
/// 送达成败不改动采集位置。
#[tokio::test]
async fn delivery_failure_is_reported_not_swallowed() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    save_raw(&running).await;
    let receiver = real_ingest(500).await;

    let (response, location) = process_with_ingest(&base, &receiver.url).await;
    assert_eq!(response.status(), 202);

    let operation = wait_operation(&base, &location).await;
    assert_eq!(
        operation["status"], "succeeded",
        "送达失败不影响执行给出结论: {operation}"
    );
    let summary = operation["resultSummary"]["summary"].clone();
    assert_eq!(summary["deliverable"], 1, "结果本身可送达: {summary}");
    let delivery = operation["resultSummary"]["delivery"].clone();
    assert_eq!(
        delivery["accepted"], 0,
        "5xx 不得判为送达成功: {delivery}"
    );
    assert!(
        delivery["failed"].as_array().is_some_and(|items| !items.is_empty()),
        "送达失败应如实报告: {delivery}"
    );
    assert!(no_collection_tasks(&base).await, "送达不得创建采集任务");

    running.shutdown().await.unwrap();
}
