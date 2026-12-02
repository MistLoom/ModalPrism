//! 阶段 08 验收：加工结果送达使用方（08-01 至 08-08 中需要真实 HTTP 的部分）。
//!
//! 起一个假接收口，按其返回码验证成败判定与「送达不改动采集位置、不取消已获取」。
//! 08-02（向真实接收口送达并得到 2xx）属跨阶段联验，随阶段 14 执行；
//! 这里用假接收口验证同一套判定逻辑本身。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use domain_api::delivery_package::{Confidence, DeliveryPackage, ResultItem};
use domain_api::ingest_delivery::{
    DeliveryHeaders, DeliveryOutcome, IngestEndpoint, deliver, record,
};
use domain_api::processing::{ItemRequirement, gate};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 假接收口：按固定状态码应答，并记录收到的请求。
struct FakeIngest {
    url: String,
    hits: Arc<AtomicUsize>,
    last_body: Arc<std::sync::Mutex<String>>,
    last_headers: Arc<std::sync::Mutex<String>>,
    _task: tokio::task::JoinHandle<()>,
}

async fn fake_ingest(status: u16) -> FakeIngest {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let last_body = Arc::new(std::sync::Mutex::new(String::new()));
    let last_headers = Arc::new(std::sync::Mutex::new(String::new()));

    let hits_task = Arc::clone(&hits);
    let body_task = Arc::clone(&last_body);
    let headers_task = Arc::clone(&last_headers);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let hits = Arc::clone(&hits_task);
            let body_slot = Arc::clone(&body_task);
            let headers_slot = Arc::clone(&headers_task);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let Ok(read) = socket.read(&mut buf).await else {
                    return;
                };
                let text = String::from_utf8_lossy(&buf[..read]).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    *headers_slot.lock().unwrap() = head.to_string();
                    *body_slot.lock().unwrap() = body.to_string();
                }
                hits.fetch_add(1, Ordering::SeqCst);
                let reason = if (200..300).contains(&status) {
                    "OK"
                } else {
                    "Error"
                };
                let reply = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });

    FakeIngest {
        url: format!("http://{addr}/v1/ingest/prism/packages"),
        hits,
        last_body,
        last_headers,
        _task: task,
    }
}

fn requirement() -> ItemRequirement {
    ItemRequirement {
        item_type: "article".into(),
        schema_version: "1".into(),
        required_fields: vec!["title".into(), "body".into(), "publishedAt".into()],
    }
}

fn item(id: &str, complete: bool) -> ResultItem {
    ResultItem {
        item_id: id.into(),
        item_type: Some("article".into()),
        schema_version: Some("1".into()),
        data: Some(if complete {
            json!({"title": "t", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"})
        } else {
            // 缺正文：加工检查未通过，不得进入送达。
            json!({"title": "t", "publishedAt": "2026-11-01T00:00:00Z"})
        }),
        media: vec![],
        confidence: Some(Confidence::High),
    }
}

fn package(items: Vec<ResultItem>) -> DeliveryPackage {
    DeliveryPackage {
        caller_task_id: "task-08-http".into(),
        data_source_id: "ds-any".into(),
        source_id: "src-any".into(),
        source_url: "https://example.com/p".into(),
        resource_id: "res-1".into(),
        content_fingerprint: "sha256:abc".into(),
        snapshot_id: "snap-1".into(),
        delivered_at: "2026-11-30T10:00:00+08:00".into(),
        media: vec![],
        associations: vec![],
        items,
    }
}

/// 08-01 / 08-02：只送已获取项，2xx 判成功；包内原样带回任务编号。
#[tokio::test]
async fn t0801_t0802_delivers_eligible_items_and_treats_2xx_as_success() {
    let ingest = fake_ingest(200).await;
    let pkg = package(vec![item("ok", true), item("bad", false)]);
    let gate = gate(&pkg, &[requirement()]);
    let headers = DeliveryHeaders::for_attempt(None, None);

    let outcome = deliver(
        &IngestEndpoint {
            url: ingest.url.clone(),
            service_token: None,
        },
        &headers,
        &pkg,
        &gate,
        &egress::ProxySetting::Off,
    )
    .await;

    match &outcome {
        DeliveryOutcome::Accepted { status, item_ids } => {
            assert_eq!(*status, 200);
            assert_eq!(item_ids, &vec!["ok".to_string()], "只应送出合格项");
        }
        other => panic!("2xx 应判成功，实际: {other:?}"),
    }
    assert_eq!(ingest.hits.load(Ordering::SeqCst), 1, "应发出一次请求");

    // 包内只有合格项，且原样带回任务编号。
    let body: serde_json::Value =
        serde_json::from_str(&ingest.last_body.lock().unwrap()).expect("请求体应为 JSON");
    assert_eq!(body["callerTaskId"], "task-08-http");
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["itemId"], "ok");

    // 请求头带写请求双头。
    let head = ingest.last_headers.lock().unwrap().to_ascii_lowercase();
    assert!(head.contains("idempotency-key:"), "{head}");
    assert!(head.contains("x-request-id:"), "{head}");
}

/// 08-03：非 2xx 按失败处理，可重试；失败不改采集位置与已获取（本层不改动它们，
/// 只返回失败，是否回退由调用方决定——而规格要求不得回退）。
#[tokio::test]
async fn t0803_non_2xx_is_a_failure_and_retryable() {
    for status in [400u16, 409, 500, 503] {
        let ingest = fake_ingest(status).await;
        let pkg = package(vec![item("ok", true)]);
        let gate = gate(&pkg, &[requirement()]);
        let headers = DeliveryHeaders::for_attempt(None, None);

        let outcome = deliver(
            &IngestEndpoint {
                url: ingest.url.clone(),
                service_token: None,
            },
            &headers,
            &pkg,
            &gate,
            &egress::ProxySetting::Off,
        )
        .await;

        assert!(!outcome.accepted(), "{status} 不得判为成功");
        assert!(outcome.should_retry(), "{status} 应可重试");
        match outcome {
            DeliveryOutcome::Failed { status: got, .. } => assert_eq!(got, Some(status)),
            other => panic!("应为失败，实际: {other:?}"),
        }
    }
}

/// 08-04：重定向不是 2xx，不得当作送达成功。
///
/// 接收改成异步（例如 3xx 跳到别处再处理）时，未另行确认前一律按失败处理。
/// 这里让假接收口返回 302 并指向一个会返回 200 的地址：若送达跟随了重定向，
/// 就会拿到 200 而误判成功。关闭跟随才能让 3xx 本身成为结论。
#[tokio::test]
async fn t0804_redirect_is_not_success() {
    // 先起一个「跳转目标」，它会返回 200。
    let target = fake_ingest(200).await;
    let target_url = target.url.clone();

    // 跳转源：返回 302 + Location 指向上面那个 200 地址。
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let redirect_hits = Arc::new(AtomicUsize::new(0));
    let hits_task = Arc::clone(&redirect_hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let hits = Arc::clone(&hits_task);
            let location = target_url.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let _ = socket.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });

    let pkg = package(vec![item("ok", true)]);
    let gate = gate(&pkg, &[requirement()]);
    let headers = DeliveryHeaders::for_attempt(None, None);
    let outcome = deliver(
        &IngestEndpoint {
            url: format!("http://{addr}/v1/ingest/prism/packages"),
            service_token: None,
        },
        &headers,
        &pkg,
        &gate,
        &egress::ProxySetting::Off,
    )
    .await;
    assert!(
        !outcome.accepted(),
        "302 不是 2xx，不得当作成功（若被跟随到 200 就会误判）: {outcome:?}"
    );
    assert_eq!(
        target.hits.load(Ordering::SeqCst),
        0,
        "不得跟随重定向到另一个地址"
    );
    assert_eq!(
        redirect_hits.load(Ordering::SeqCst),
        1,
        "应只请求跳转源一次"
    );
}

/// 08-06：同一次送达的重试复用同一个幂等键，接收侧不会当成另一次写入。
#[tokio::test]
async fn t0806_retry_reuses_the_same_idempotency_key() {
    let ingest = fake_ingest(503).await;
    let pkg = package(vec![item("ok", true)]);
    let gate = gate(&pkg, &[requirement()]);

    // 首次尝试：生成新键。
    let first = DeliveryHeaders::for_attempt(None, None);
    let key = first.idempotency_key.clone();
    let _ = deliver(
        &IngestEndpoint {
            url: ingest.url.clone(),
            service_token: None,
        },
        &first,
        &pkg,
        &gate,
        &egress::ProxySetting::Off,
    )
    .await;

    // 重试：沿用同一个键。
    let retry = DeliveryHeaders::for_attempt(None, Some(&key));
    let _ = deliver(
        &IngestEndpoint {
            url: ingest.url.clone(),
            service_token: None,
        },
        &retry,
        &pkg,
        &gate,
        &egress::ProxySetting::Off,
    )
    .await;

    assert_eq!(retry.idempotency_key, key, "重试必须复用同一个幂等键");
    assert_eq!(ingest.hits.load(Ordering::SeqCst), 2, "应发出两次请求");
}

/// 08-08：跨机送达带服务令牌，且不是操作者凭证的替代。
#[tokio::test]
async fn t0808_cross_host_delivery_carries_service_token() {
    let ingest = fake_ingest(200).await;
    let pkg = package(vec![item("ok", true)]);
    let gate = gate(&pkg, &[requirement()]);
    let headers = DeliveryHeaders::for_attempt(None, None);

    let outcome = deliver(
        &IngestEndpoint {
            url: ingest.url.clone(),
            service_token: Some("token-for-test".into()),
        },
        &headers,
        &pkg,
        &gate,
        &egress::ProxySetting::Off,
    )
    .await;
    assert!(outcome.accepted());

    let head = ingest.last_headers.lock().unwrap().to_ascii_lowercase();
    assert!(
        head.contains("authorization: bearer token-for-test"),
        "跨机送达应带服务令牌: {head}"
    );
}

/// 没有可送达项时不发请求，且记录为 skipped。
#[tokio::test]
async fn nothing_to_send_makes_no_request() {
    let ingest = fake_ingest(200).await;
    let pkg = package(vec![item("bad", false)]);
    let gate = gate(&pkg, &[requirement()]);
    let headers = DeliveryHeaders::for_attempt(None, None);
    let outcome = deliver(
        &IngestEndpoint {
            url: ingest.url.clone(),
            service_token: None,
        },
        &headers,
        &pkg,
        &gate,
        &egress::ProxySetting::Off,
    )
    .await;
    assert_eq!(outcome, DeliveryOutcome::NothingToSend);
    assert_eq!(ingest.hits.load(Ordering::SeqCst), 0, "不应发出请求");
    assert_eq!(
        record(&outcome, &headers, "task-08-http")["status"],
        "skipped"
    );
}
