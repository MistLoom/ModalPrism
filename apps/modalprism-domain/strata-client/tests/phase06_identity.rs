//! 阶段 06 验收：信源内同一条识别（06-01 至 06-06）。
//!
//! ModalPrism 一侧要保证的是：同一信源内再次遇到的内容按「信源 + 原文位置」
//! 落到同一条，内容指纹未变即不再产生新版本，变化时追加新版本并保留旧快照。
//!
//! 使用方一侧「不得再次入库」由其接收与候选机制保证，测试在 AIEPOCH 的
//! `service/intake` 中，本文件不越界断言。

use std::collections::BTreeMap;

use strata_client::{Options, Strata};
use strata_model::{
    ApplyOpts, Body, ChangeSet, FacetKind, FacetRef, LineageInput, Op, Producer, Target, VersionSel,
};

fn producer() -> Producer {
    Producer {
        module: "test".into(),
        version: "1".into(),
        config_generation: 1,
    }
}

/// 写入一条原文快照。身份由调用方给出：同一位置用同一身份，位置不同则身份不同。
async fn write_raw(strata: &Strata, identity: &str, text: &str) {
    strata
        .apply(
            ChangeSet {
                producer: producer(),
                idempotency_key: None,
                ack: None,
                ops: vec![
                    Op::Ensure {
                        identity: identity.into(),
                        ns: None,
                        labels: BTreeMap::new(),
                        r#as: "p".into(),
                    },
                    Op::PutFacet {
                        target: Target::Alias("p".into()),
                        kind: FacetKind::Raw,
                        variant: None,
                        body: Body::Text { text: text.into() },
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
    strata.flush().await.unwrap();
}

fn raw_ref(rid: &strata_model::Rid) -> FacetRef {
    FacetRef::new(rid.clone(), FacetKind::Raw, None, VersionSel::Latest).unwrap()
}

async fn open() -> (tempfile::TempDir, Strata) {
    let data = tempfile::tempdir().unwrap();
    let strata = Strata::open(data.path(), Options::default()).await.unwrap();
    (data, strata)
}

/// 06-01 / 06-04：同一条 + 指纹未变，不产生新版本。
///
/// 「信源内同一条」由稳定身份表达（`url:` 或 `src:<source>:<hash>`）。
/// 内容哈希未变时存储层去重，不会堆出新版本——这正是「不得当作新条目」的
/// 底层保证：同一条不会因反复遇到而变成多份。
#[tokio::test]
async fn t0601_t0604_unchanged_content_creates_no_new_version() {
    let (_data, strata) = open().await;
    let identity = "url:https://example.com/post-1";

    write_raw(&strata, identity, "同一份原文").await;
    let rid = strata.resolve(identity).await.unwrap().unwrap();
    let first = strata.get(&raw_ref(&rid), false).await.unwrap().unwrap();

    // 再次遇到同一条、内容未变。
    write_raw(&strata, identity, "同一份原文").await;

    let versions = strata.history(&raw_ref(&rid)).await.unwrap();
    assert_eq!(versions.len(), 1, "内容未变不应新增版本: {versions:?}");
    let again = strata.get(&raw_ref(&rid), false).await.unwrap().unwrap();
    assert_eq!(first.version, again.version, "未变化时读取到的仍是同一版本");
}

/// 06-02：同一条内容变化，追加新版本且旧快照不被改写。
#[tokio::test]
async fn t0602_changed_content_appends_version_and_keeps_old() {
    let (_data, strata) = open().await;
    let identity = "url:https://example.com/post-2";

    write_raw(&strata, identity, "初版原文").await;
    let rid = strata.resolve(identity).await.unwrap().unwrap();
    let first = strata.get(&raw_ref(&rid), false).await.unwrap().unwrap();

    write_raw(&strata, identity, "修订后的原文").await;

    let versions = strata.history(&raw_ref(&rid)).await.unwrap();
    assert_eq!(versions.len(), 2, "内容变化应追加新版本: {versions:?}");

    let latest = strata.get(&raw_ref(&rid), false).await.unwrap().unwrap();
    assert_ne!(latest.version, first.version);

    // 旧快照内容原样：这是「不另开新条、按更新处理」的前提。
    let pinned = FacetRef::new(
        rid.clone(),
        FacetKind::Raw,
        None,
        VersionSel::Exact(first.version),
    )
    .unwrap();
    let old = strata.get(&pinned, false).await.unwrap().unwrap();
    assert_eq!(old.text.as_deref(), Some("初版原文"), "旧快照不得被改写");
}

/// 06-03：原文位置不同即不同条，标题相近也不合并。
#[tokio::test]
async fn t0603_distinct_locations_are_distinct_entries() {
    let (_data, strata) = open().await;
    // 两条内容完全相同，但位置不同：不得因内容或标题相近而并成一条。
    write_raw(&strata, "url:https://example.com/a", "相同标题与正文").await;
    write_raw(&strata, "url:https://example.com/b", "相同标题与正文").await;

    let a = strata
        .resolve("url:https://example.com/a")
        .await
        .unwrap()
        .unwrap();
    let b = strata
        .resolve("url:https://example.com/b")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(a, b, "原文位置不同应是两条，不得合并");
}

/// 06-05：不跨越信源合并。
///
/// 本阶段只在信源内判断同一条。两个信源即使内容与网址相同，也必须保持为
/// 两条独立记录；跨来源合并由阶段 19 决定。
#[tokio::test]
async fn t0605_entries_are_never_merged_across_sources() {
    let (_data, strata) = open().await;
    // 同一位置在两个信源下：身份带上信源，因此是两条。
    write_raw(&strata, "src:source-a:https://example.com/same", "相同内容").await;
    write_raw(&strata, "src:source-b:https://example.com/same", "相同内容").await;

    let a = strata
        .resolve("src:source-a:https://example.com/same")
        .await
        .unwrap()
        .unwrap();
    let b = strata
        .resolve("src:source-b:https://example.com/same")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(a, b, "跨信源不得自动合并");
}

/// 06-06：判定为同一条后仍不改写旧快照。
#[tokio::test]
async fn t0606_repeat_detection_never_overwrites_snapshots() {
    let (_data, strata) = open().await;
    let identity = "url:https://example.com/post-6";

    write_raw(&strata, identity, "第一份").await;
    let rid = strata.resolve(identity).await.unwrap().unwrap();
    let first = strata.get(&raw_ref(&rid), false).await.unwrap().unwrap();

    // 反复遇到同一条（未变）与变化后的内容，都要保留第一份快照。
    write_raw(&strata, identity, "第一份").await;
    write_raw(&strata, identity, "第二份").await;
    write_raw(&strata, identity, "第一份").await;

    let pinned = FacetRef::new(
        rid.clone(),
        FacetKind::Raw,
        None,
        VersionSel::Exact(first.version),
    )
    .unwrap();
    let old = strata.get(&pinned, false).await.unwrap().unwrap();
    assert_eq!(
        old.text.as_deref(),
        Some("第一份"),
        "无论判定结果如何，旧快照都不得被改写"
    );
}
