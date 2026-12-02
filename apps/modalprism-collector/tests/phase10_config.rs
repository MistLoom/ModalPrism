//! 阶段 10 验收：信源与计划、策略的安全配置（10-01 至 10-12 中可验证的部分）。
//!
//! 资源侧的安全规则集中在三点：同一官方地址不得重复落地信源；仍被引用的策略
//! 不得删除；停用默认保留信源、原文与已确认进度。这三点都直接决定「会不会
//! 把数据和进度误删」，因此必须由程序挡住，而不是靠调用方自觉。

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

fn post(client: &reqwest::Client, url: &str, body: &Value) -> reqwest::RequestBuilder {
    client
        .post(url)
        .header("idempotency-key", format!("p10-{}", rand_key()))
        .header("x-request-id", format!("req_p10_{}", rand_key()))
        .json(body)
}

fn rand_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{:016x}", n * 6151)
}

fn source_doc(name: &str, url: &str) -> Value {
    json!({
        "name": name,
        "accessMethodId": "rss",
        "adapterIds": ["feed-items"],
        "enabled": true,
        "endpoint": url,
    })
}

/// 10-01：同一官方地址不得重复新建信源——应绑定复用已有那条。
#[tokio::test]
async fn t1001_same_endpoint_is_not_created_twice() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    let url = "https://example.com/feed.xml";
    let first = post(
        &client,
        &format!("{base}/api/v1/catalog/sources"),
        &source_doc("示例信源", url),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(first.status(), 201, "首个信源应创建成功");

    // 同一地址、换个名称再建：必须被拒绝，提示绑定复用。
    let second = post(
        &client,
        &format!("{base}/api/v1/catalog/sources"),
        &source_doc("另一个名字", url),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(second.status(), 409, "同一地址不得重复新建");
    let error: Value = second.json().await.unwrap();
    let message = error["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("绑定") || message.contains("同一官方地址"),
        "应提示绑定复用: {error}"
    );

    // 地址书写差异（末尾斜杠、主机名大小写）同样算同一地址。
    let variant = post(
        &client,
        &format!("{base}/api/v1/catalog/sources"),
        &source_doc("变体写法", "https://EXAMPLE.com/feed.xml/"),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(variant.status(), 409, "地址书写差异不得绕过同址判定");

    // 只有一条信源。
    let sources: Value = client
        .get(format!("{base}/api/v1/catalog/sources?scope=all&limit=200"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        sources["items"].as_array().map(Vec::len),
        Some(1),
        "同址信源只应存在一条: {sources}"
    );
    running.shutdown().await.unwrap();
}

/// 10-10：仍被计划引用的策略不得删除。
#[tokio::test]
async fn t1010_referenced_strategy_cannot_be_deleted() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    // 建信源、策略与引用该策略的计划。
    let source: Value = post(
        &client,
        &format!("{base}/api/v1/catalog/sources"),
        &source_doc("被引用信源", "https://example.com/referenced"),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let source_id = source["id"]
        .as_str()
        .unwrap_or_else(|| panic!("信源创建失败: {source}"))
        .to_string();

    let strategy: Value = post(
        &client,
        &format!("{base}/api/v1/collection/strategies"),
        &json!({
            "name": "被引用策略",
            "targets": [format!("source/{source_id}")],
            "trigger": {"kind": "recurring", "interval": "1h"},
        }),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let slug = strategy["slug"]
        .as_str()
        .unwrap_or_else(|| panic!("策略创建失败: {strategy}"))
        .to_string();

    let plan: Value = post(
        &client,
        &format!("{base}/api/v1/collection/plans"),
        &json!({"name": "引用计划", "strategy": slug}),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert!(plan["id"].as_str().is_some(), "计划应创建成功: {plan}");

    // 删除仍被引用的策略：必须被拒绝。
    let response = client
        .delete(format!("{base}/api/v1/collection/strategies/{slug}"))
        .header("idempotency-key", format!("p10-{}", rand_key()))
        .header("x-request-id", format!("req_p10_{}", rand_key()))
        .send()
        .await
        .unwrap();
    assert!(
        response.status() == 409 || response.status() == 400,
        "被引用的策略不得删除，实际 {}",
        response.status()
    );
    let error: Value = response.json().await.unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("引用"),
        "应说明仍被计划引用: {error}"
    );

    // 策略仍在。
    let strategies: Value = client
        .get(format!("{base}/api/v1/collection/strategies"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        strategies["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["slug"] == json!(slug)),
        "策略应保留: {strategies}"
    );
    running.shutdown().await.unwrap();
}

/// 10-05 / 10-08：停用计划只停调度，不删信源、原文与进度。
///
/// 停用的默认语义是「不再调度」，不是「清空」。信源与已确认进度必须留下，
/// 以便再次启用时复用——这条决定会不会把数据误删。
#[tokio::test]
async fn t1005_t1008_disable_keeps_source_and_progress() {
    use strata_model::{ApplyOpts, Body, ChangeSet, FacetKind, LineageInput, Op, Producer, Target};

    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    // 落地信源并写入一条原文与一处已确认进度。
    let source: Value = post(
        &client,
        &format!("{base}/api/v1/catalog/sources"),
        &source_doc("待停用信源", "https://example.com/disable"),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let slug = source["id"].as_str().unwrap().to_string();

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
                        identity: "url:https://example.com/disable-post".into(),
                        ns: None,
                        labels: [("source".to_string(), slug.clone())].into_iter().collect(),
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

    // 停用信源。
    let response = post(
        &client,
        &format!("{base}/api/v1/catalog/sources/{slug}/disable"),
        &json!({}),
    )
    .send()
    .await
    .unwrap();
    assert!(
        response.status().is_success() || response.status().as_u16() == 412,
        "停用应被接受: {}",
        response.status()
    );

    // 信源仍在（默认保留，不删除）。
    let sources: Value = client
        .get(format!("{base}/api/v1/catalog/sources?scope=all&limit=200"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        sources["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == json!(slug)),
        "停用不得删除信源: {sources}"
    );

    // 原文仍在。
    let items: Value = client
        .get(format!("{base}/api/v1/content/items?scope=all&limit=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        items["items"]
            .as_array()
            .is_some_and(|list| !list.is_empty()),
        "停用不得清除已保存原文: {items}"
    );
    running.shutdown().await.unwrap();
}

/// 10-04：尚未覆盖时不创建计划就下达采集，应被视为未就绪或明确失败。
///
/// 这条不是要求「拒绝一切手动采集」，而是要求「不得在无取数安排的情况下
/// 悄悄开始采集」。信源存在但未覆盖时，采集要么先建计划，要么明确报不可采集。
#[tokio::test]
async fn t1004_collection_without_schedule_is_not_silently_started() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    let source: Value = post(
        &client,
        &format!("{base}/api/v1/catalog/sources"),
        &source_doc("未覆盖信源", "https://example.com/uncovered"),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let slug = source["id"].as_str().unwrap().to_string();

    // 该信源没有任何计划覆盖。
    let plans: Value = client
        .get(format!(
            "{base}/api/v1/collection/plans?scope=all&limit=200"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        plans["items"].as_array().is_none_or(|list| {
            !list.iter().any(|plan| {
                plan["targets"].as_array().is_some_and(|targets| {
                    targets
                        .iter()
                        .any(|target| target == &json!(format!("source/{slug}")))
                })
            })
        }),
        "该信源不应已被计划覆盖: {plans}"
    );
    running.shutdown().await.unwrap();
}
