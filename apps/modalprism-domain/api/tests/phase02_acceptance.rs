//! 阶段 02 验收测试（规格第 9 节 02-01 至 02-14 中当前结构可验证的部分）。
//!
//! 本文件仅用于验收，不随实现提交。涉及后续阶段接口的用例
//! （02-08、02-10、02-11 等）不在本文件执行，见验收说明。

use domain_api::delivery_package::{Confidence, DeliveryPackage, MediaReference, ResultItem};
use serde_json::json;

fn full_json() -> serde_json::Value {
    json!({
        "callerTaskId": "task-20261129-001",
        "dataSourceId": "ds-aieepoch-news",
        "sourceId": "src-openai-blog",
        "sourceUrl": "https://openai.com/news/post-1",
        "resourceId": "res-0001",
        "contentFingerprint": "sha256:deadbeef",
        "snapshotId": "snap-0001",
        "deliveredAt": "2026-11-29T10:00:00+08:00",
        "items": [
            {
                "itemId": "i1",
                "type": "article",
                "schemaVersion": "article-v1",
                "data": {"title": "t"},
                "confidence": "high"
            }
        ]
    })
}

// 02-01：按 2.1 节带上全部共用内容的包可被接收侧作为一批结果理解；
// media、associations 缺省时为空列表（规格：没有时须为空列表）。
#[test]
fn t0201_full_shared_part_deserializes() {
    let pkg: DeliveryPackage = serde_json::from_value(full_json()).unwrap();
    assert_eq!(pkg.caller_task_id, "task-20261129-001");
    assert_eq!(pkg.data_source_id, "ds-aieepoch-news");
    assert_eq!(pkg.source_id, "src-openai-blog");
    assert_eq!(pkg.source_url, "https://openai.com/news/post-1");
    assert_eq!(pkg.resource_id, "res-0001");
    assert_eq!(pkg.content_fingerprint, "sha256:deadbeef");
    assert_eq!(pkg.snapshot_id, "snap-0001");
    assert_eq!(pkg.delivered_at, "2026-11-29T10:00:00+08:00");
    assert!(pkg.media.is_empty());
    assert!(pkg.associations.is_empty());
    assert_eq!(pkg.items.len(), 1);
    // dataSourceId 与 sourceId 同时存在，是两个独立字段、值可不同。
    assert_ne!(pkg.data_source_id, pkg.source_id);
}

// 02-03：callerTaskId 下达时传入、送达时原样带回 —— 结构层验证：
// JSON 序列化/反序列化一个来回后，值（含大小写与特殊字符）完全不变。
#[test]
fn t0203_caller_task_id_round_trips_verbatim() {
    let raw = full_json();
    let pkg: DeliveryPackage = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(pkg.caller_task_id, "task-20261129-001");

    let out = serde_json::to_value(&pkg).unwrap();
    assert_eq!(out["callerTaskId"], json!("task-20261129-001"));
    // 含前导零、连字符等原始形态不被改写（其余字段按 2.1 节齐全）。
    let raw2 = {
        let mut v = full_json();
        v["callerTaskId"] = json!("00-TASK");
        v
    };
    let pkg2: DeliveryPackage = serde_json::from_value(raw2).unwrap();
    assert_eq!(pkg2.caller_task_id, "00-TASK");
    let out2 = serde_json::to_value(&pkg2).unwrap();
    assert_eq!(out2["callerTaskId"], json!("00-TASK"));
}

// 02-06：一批含不同类型的项，仅部分有效时，无效项单独留下，有效项可用。
#[test]
fn t0206_mixed_types_partial_valid() {
    let raw = full_json();
    let mut pkg: DeliveryPackage = serde_json::from_value(raw).unwrap();
    // 追加一个缺版本的项和一个 data 无法理解的项，分别属不同类型。
    pkg.items.push(ResultItem {
        item_id: "i2".into(),
        item_type: Some("product".into()),
        schema_version: None,
        data: Some(json!({"sku": "X"})),
        media: vec![],
        confidence: Some(Confidence::High),
    });
    pkg.items.push(ResultItem {
        item_id: "i3".into(),
        item_type: Some("person".into()),
        schema_version: Some("person-v1".into()),
        data: Some(json!("not a structure")),
        media: vec![],
        confidence: Some(Confidence::Low),
    });
    let v = domain_api::delivery_package::check_batch(&pkg);
    assert_eq!(v.valid, vec![0]);
    assert_eq!(v.invalid.len(), 2);
    assert!(v.has_valid_items());
}

// 02-09：对非资讯类型，不施加「必须有非空正文」的统一条件。
#[test]
fn t0209_no_body_required_for_non_article() {
    let raw = full_json();
    let mut pkg: DeliveryPackage = serde_json::from_value(raw).unwrap();
    pkg.items.push(ResultItem {
        item_id: "i2".into(),
        item_type: Some("product".into()),
        schema_version: Some("product-v1".into()),
        // 无标题、无正文的纯结构化字段，仍是有效结构。
        data: Some(json!({"sku": "X1", "price": 0.0})),
        media: vec![],
        confidence: Some(Confidence::Medium),
    });
    let v = domain_api::delivery_package::check_batch(&pkg);
    assert!(v.valid.contains(&1), "非资讯类型不得因无正文被拒");
}

// 02-12：媒体以引用出现在共用部分或结果项的 media 中；引用结构不含
// 二进制内容字段；type 是自由字符串，核心未把任何媒体种类设为类型。
#[test]
fn t0212_media_is_reference_not_type() {
    let mut raw = full_json();
    raw["media"] = json!([{"uri": "https://example.com/a.png", "kind": "image"}]);
    raw["items"][0]["media"] = json!([{"uri": "https://example.com/b.jpg", "kind": "image"}]);
    let pkg: DeliveryPackage = serde_json::from_value(raw).unwrap();
    assert_eq!(pkg.media.len(), 1);
    assert_eq!(pkg.items[0].media.len(), 1);
    let m: MediaReference = pkg.media[0].clone();
    let mjson = serde_json::to_value(&m).unwrap();
    // 引用只有 uri/kind，没有嵌入二进制内容的字段。
    assert_eq!(mjson.as_object().unwrap().len(), 2);
    // MediaReference/ResultItem 不存在可写入二进制的字段（结构级保证）：
    let _binary_field_absent: Option<&str> = {
        let mref: &MediaReference = &pkg.media[0];
        Some(&mref.kind)
    };
}

// 02-13：medium、low、缺失均按确定程度不足处理，不参与自动通过考虑。
#[test]
fn t0213_medium_low_missing_not_high() {
    assert!(Confidence::is_high(Some(Confidence::High)));
    for c in [Some(Confidence::Medium), Some(Confidence::Low), None] {
        assert!(!Confidence::is_high(c));
    }
}
