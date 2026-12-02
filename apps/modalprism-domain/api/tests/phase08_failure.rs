//! 阶段 08 验收：送达失败或补取都不影响采集位置与已获取（08-03、08-05）。
//!
//! 送达成败只决定「这次有没有送到」。规格要求：失败、重试或补取时不得回退
//! 已确认的采集位置，也不得取消已获取。
//!
//! 这条约束的结构性保证是：送达层根本不接触游标与采集状态。它只读写
//! 送达包与接收口响应，没有能力改写 `cursor` / `backfillCursor`。本文件用
//! 「送达前后，与采集相关的输入输出完全不变」来固定这一点，而非去计划器里
//! 断言——跨越分层去验证会把两条不相干的路径绑死。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use domain_api::delivery_package::{Confidence, DeliveryPackage, ResultItem};
use domain_api::ingest_delivery::{
    DeliveryHeaders, DeliveryOutcome, IngestEndpoint, deliver, deliverable_package, record,
};
use domain_api::processing::{ItemRequirement, gate};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 假接收口：按固定状态码应答，并统计请求次数。
async fn fake_ingest(status: u16) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_task = Arc::clone(&hits);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let hits = Arc::clone(&hits_task);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let _ = socket.read(&mut buf).await;
                hits.fetch_add(1, Ordering::SeqCst);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    (format!("http://{addr}/v1/ingest/prism/packages"), hits)
}

fn requirement() -> ItemRequirement {
    ItemRequirement {
        item_type: "article".into(),
        schema_version: "1".into(),
        required_fields: vec!["title".into()],
    }
}

fn package() -> DeliveryPackage {
    DeliveryPackage {
        caller_task_id: "task-08-fail".into(),
        data_source_id: "ds-any".into(),
        source_id: "source/blog".into(),
        source_url: "https://example.com/post".into(),
        resource_id: "res-1".into(),
        content_fingerprint: "sha256:abc".into(),
        snapshot_id: "snap-1".into(),
        delivered_at: "2026-11-30T10:00:00+08:00".into(),
        media: vec![],
        associations: vec![],
        items: vec![ResultItem {
            item_id: "i1".into(),
            item_type: Some("article".into()),
            schema_version: Some("1".into()),
            data: Some(json!({"title": "t"})),
            media: vec![],
            confidence: Some(Confidence::High),
        }],
    }
}

/// 08-03 / 08-05：送达失败与随后补取，都不改变送达包的内容与身份。
///
/// 补取是对同一次结果的再次送达：任务编号、快照编号、项编号都不变，
/// 因此不会被当成新条目；而送达层没有任何写采集位置的入口，失败也就无从回退。
#[tokio::test]
async fn t0803_t0805_failure_and_supplement_keep_the_same_result() {
    let (url, hits) = fake_ingest(503).await;
    let pkg = package();
    let gate_result = gate(&pkg, &[requirement()]);
    let before_items: Vec<String> = pkg.items.iter().map(|item| item.item_id.clone()).collect();

    let first = DeliveryHeaders::for_attempt(None, None);
    let outcome = deliver(
        &IngestEndpoint {
            url: url.clone(),
            service_token: None,
        },
        &first,
        &pkg,
        &gate_result,
        &egress::ProxySetting::Off,
    )
    .await;
    assert!(!outcome.accepted(), "503 应判失败");
    assert!(outcome.should_retry());

    // 补取：同一 callerTaskId、同一幂等键。
    let supplement = DeliveryHeaders::for_attempt(None, Some(&first.idempotency_key));
    assert_eq!(
        supplement.idempotency_key, first.idempotency_key,
        "补取必须复用同一个幂等键，否则接收侧会当成另一次写入"
    );
    let outcome = deliver(
        &IngestEndpoint {
            url,
            service_token: None,
        },
        &supplement,
        &pkg,
        &gate_result,
        &egress::ProxySetting::Off,
    )
    .await;
    assert!(!outcome.accepted());
    assert_eq!(hits.load(Ordering::SeqCst), 2, "应有两次尝试");

    // 结果本身未被送达过程改动：同一任务编号、同一批项、同一快照。
    assert_eq!(pkg.caller_task_id, "task-08-fail");
    let after_items: Vec<String> = pkg.items.iter().map(|item| item.item_id.clone()).collect();
    assert_eq!(before_items, after_items, "送达不得改动结果项");

    let (out, ids) = deliverable_package(&pkg, &gate_result).expect("仍应有可送达项");
    assert_eq!(ids, vec!["i1".to_string()]);
    assert_eq!(out.snapshot_id, "snap-1", "快照编号不变，补取仍是同一条");
    assert_eq!(out.source_url, pkg.source_url);
}

/// 送达成功同样只改变「有没有送到」，不改变结果内容。
#[tokio::test]
async fn t0802_success_does_not_alter_the_result() {
    let (url, _) = fake_ingest(200).await;
    let pkg = package();
    let gate_result = gate(&pkg, &[requirement()]);
    let snapshot_before = pkg.snapshot_id.clone();
    let outcome = deliver(
        &IngestEndpoint {
            url,
            service_token: None,
        },
        &DeliveryHeaders::for_attempt(None, None),
        &pkg,
        &gate_result,
        &egress::ProxySetting::Off,
    )
    .await;
    assert!(outcome.accepted());
    assert_eq!(pkg.snapshot_id, snapshot_before);
    assert_eq!(pkg.caller_task_id, "task-08-fail");
}

/// 未通过加工检查的项不进入送达，也不会因送达而被视为可送。
#[tokio::test]
async fn ineligible_items_never_enter_delivery() {
    let pkg = DeliveryPackage {
        items: vec![ResultItem {
            item_id: "bad".into(),
            item_type: Some("article".into()),
            schema_version: Some("1".into()),
            data: Some(json!({})),
            media: vec![],
            confidence: Some(Confidence::High),
        }],
        ..package()
    };
    let gate_result = gate(&pkg, &[requirement()]);
    assert!(!gate_result.has_deliverable());
    assert!(deliverable_package(&pkg, &gate_result).is_none());

    let (url, hits) = fake_ingest(200).await;
    let outcome = deliver(
        &IngestEndpoint {
            url,
            service_token: None,
        },
        &DeliveryHeaders::for_attempt(None, None),
        &pkg,
        &gate_result,
        &egress::ProxySetting::Off,
    )
    .await;
    assert_eq!(outcome, DeliveryOutcome::NothingToSend);
    assert_eq!(hits.load(Ordering::SeqCst), 0, "不应发出请求");
}

/// 送达记录可用于核对与补取：保留任务编号、幂等键与项编号，不写采集状态。
#[tokio::test]
async fn record_keeps_identity_for_supplement() {
    let pkg = package();
    let headers = DeliveryHeaders::for_attempt(None, None);
    let outcome = DeliveryOutcome::Failed {
        status: Some(503),
        reason: "接收口返回 503".into(),
    };
    let value = record(&outcome, &headers, &pkg.caller_task_id);
    assert_eq!(value["callerTaskId"], "task-08-fail");
    assert_eq!(value["idempotencyKey"], headers.idempotency_key);
    assert_eq!(value["status"], "failed");
    // 记录里没有任何采集位置字段：送达不参与进度。
    let text = value.to_string();
    assert!(!text.contains("cursor"), "送达记录不得携带采集位置: {text}");
}
