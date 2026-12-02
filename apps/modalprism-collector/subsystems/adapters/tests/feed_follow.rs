//! 订阅源必须产生「跟进」请求。
//!
//! 缺陷形态（现场发现）：`feed-items` 只给条目摘要（RSS 的 description），
//! 正文与配图在详情页上。它产出的 `Follow::Yes` 里 `needs` 写成了空列表，
//! 而 `Follow::Yes.needs` 的约定是「空列表表示这条跟进不入队」——
//! 于是跟进任务从未创建，入库正文永远只有一两句摘要。
//!
//! 两侧都不报错：采集成功、待审正常、入库成功，只是正文短。

use bytes::Bytes;
use serde_json::json;
use strata_model::{Locator, PartId, PartRole, Producer, TaskReason, Timestamp};

use adapters::{
    DetectorChoice, PartBytes, Registry, RunRequest, empty_identities, parse_pipeline, run,
    source_view,
};

fn producer() -> Producer {
    Producer {
        module: "runner".into(),
        version: "1".into(),
        config_generation: 1,
    }
}

fn part(media: &str, body: &str) -> PartBytes {
    PartBytes {
        part_id: PartId::new("p1").unwrap(),
        role: PartRole::Document,
        declared: media.into(),
        charset: Some("utf-8".into()),
        bytes: Bytes::from(body.to_string()),
        facet: None,
    }
}

fn request(media: &str, xml: &str) -> RunRequest {
    RunRequest {
        parts: vec![part(media, xml)],
        pipeline: parse_pipeline(&json!([{ "run": ["adapter/feed-items"] }])).unwrap(),
        reason: TaskReason::Schedule,
        source: source_view("source/test-feed", "accessor/rss").unwrap(),
        resource: None,
        resource_alias: None,
        origin: None,
        locator: Locator::Url {
            url: "https://example.com/feed.xml".into(),
        },
        detector: DetectorChoice::Basic,
        admission: Default::default(),
        now: Timestamp::parse("2026-10-20T00:00:00Z").unwrap(),
        initial: true,
        producer: producer(),
        specs: Default::default(),
        identities: empty_identities(),
        prism: None,
    }
}

// 只有摘要的条目必须排上跟进任务：否则正文永远抓不到。
#[tokio::test]
async fn summary_only_entry_schedules_follow() {
    let xml = r#"<?xml version="1.0"?>
        <rss version="2.0"><channel><title>Example</title>
        <item><title>One</title><link>https://example.com/1</link>
        <pubDate>Tue, 20 Oct 2026 00:00:00 +0000</pubDate>
        <description>Summary only</description></item>
        </channel></rss>"#;

    let registry = Registry::builtins();
    let output = run(&registry, request("application/rss+xml", xml))
        .await
        .expect("管道应成功");
    assert_eq!(
        output.follows.len(),
        1,
        "只有摘要的条目必须排上一条跟进，否则正文不会被抓取"
    );
}

// 条目自带全文时不必跟进：再抓一次是浪费，也可能抓到不同内容。
#[tokio::test]
async fn inline_content_entry_does_not_schedule_follow() {
    let xml = r#"<?xml version="1.0"?>
        <rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
        <channel><title>Example</title>
        <item><title>One</title><link>https://example.com/1</link>
        <content:encoded><![CDATA[<p>Full body text here.</p>]]></content:encoded></item>
        </channel></rss>"#;

    let registry = Registry::builtins();
    let output = run(&registry, request("application/rss+xml", xml))
        .await
        .expect("管道应成功");
    assert!(
        output.follows.is_empty(),
        "已有全文时不应再排跟进，实际排了 {} 条",
        output.follows.len()
    );
}
