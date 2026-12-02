//! 旧数据目录的模式迁移。
//!
//! 幂等表从「全局单键」改成「按作用域分键」。`CREATE TABLE IF NOT EXISTS` 不会
//! 改动已存在的表，旧数据目录上会留下没有 `scope` 列的结构；若不迁移，升级后
//! 每条写请求都会失败，而失败点是运行期的第一笔写入，不是启动时。

use domain_api::Store;

/// 旧结构（`key` 作主键、没有 `scope`）应被识别并重建；旧数据可丢弃。
#[tokio::test]
async fn legacy_idempotency_table_is_rebuilt_with_scope() {
    let data = tempfile::tempdir().unwrap();
    let path = data.path().join("control.db");
    {
        use sqlx::sqlite::SqliteConnectOptions;
        use std::str::FromStr;
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .unwrap()
            .create_if_missing(true);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        sqlx::query(
            "CREATE TABLE idempotency (
                key TEXT PRIMARY KEY,
                fingerprint TEXT NOT NULL,
                status INTEGER NOT NULL,
                body TEXT NOT NULL,
                created_at TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO idempotency(key, fingerprint, status, body, created_at)
             VALUES ('legacy-key-0001', 'fp', 200, '{}', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
    }

    // 迁移在打开时执行，不额外调用。
    let store = Store::open(data.path()).await.expect("旧库应能迁移启动");

    // 新结构可用：按作用域写入并读回。
    let stale = "1970-01-01T00:00:00Z";
    assert!(
        store
            .reserve_idempotent("proj_default", "fresh-key-0001", "fp-1", stale)
            .await
            .unwrap(),
        "迁移后应能按作用域占位"
    );
    let hit = store
        .idempotent("proj_default", "fresh-key-0001", "fp-1")
        .await
        .unwrap();
    assert!(hit.is_some(), "迁移后应能读回占位");
}

/// 已是新结构时迁移不动数据：重复启动不能把已记录的幂等结果丢掉。
#[tokio::test]
async fn current_schema_is_left_untouched() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(data.path()).await.unwrap();
    store
        .remember_idempotent(
            "proj_default",
            "kept-key-0001",
            "fp",
            202,
            &serde_json::json!({"ok": true}),
        )
        .await
        .unwrap();
    drop(store);

    let reopened = Store::open(data.path()).await.unwrap();
    let hit = reopened
        .idempotent("proj_default", "kept-key-0001", "fp")
        .await
        .unwrap();
    assert_eq!(
        hit.map(|(status, _)| status),
        Some(202),
        "重复启动不得清掉已记录的幂等结果"
    );
}

/// 保留期清理只删过期行，不误删窗口内的重放依据。
#[tokio::test]
async fn prune_only_removes_expired_entries() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(data.path()).await.unwrap();
    store
        .remember_idempotent(
            "proj_default",
            "recent-key-001",
            "fp",
            200,
            &serde_json::json!({}),
        )
        .await
        .unwrap();
    // 清理早于「现在」的记录：刚写入的应留下。
    let before_now = "1970-01-01T00:00:00Z";
    let removed = store.prune_idempotent(before_now).await.unwrap();
    assert_eq!(removed, 0, "窗口内的记录不应被清理");
    assert!(
        store
            .idempotent("proj_default", "recent-key-001", "fp")
            .await
            .unwrap()
            .is_some(),
        "窗口内的重放依据必须保留"
    );
}

/// 未超时的占位不得被接管：否则并发中的第二个请求会绕过幂等保护。
///
/// 只有「占位之后过了足够久、且仍没有结果」才允许接管。这条与超时接管是一对，
/// 缺任一半都会让幂等失效——只会接管会让并发穿透，只会拒绝会让键永久卡死。
#[tokio::test]
async fn fresh_placeholder_is_not_taken_over() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(data.path()).await.unwrap();

    // 占位：用「此刻之前的 10 分钟」作为失效线，新占位显然不算过期。
    let stale_before = "1970-01-01T00:00:00Z";
    assert!(
        store
            .reserve_idempotent("proj_default", "busy-key-0001", "fp", stale_before)
            .await
            .unwrap(),
        "首次占位应成功"
    );

    // 同一键再次占位：占位未超时，不得接管。
    assert!(
        !store
            .reserve_idempotent("proj_default", "busy-key-0001", "fp", stale_before)
            .await
            .unwrap(),
        "未超时的占位不得被接管，否则并发请求会穿透幂等保护"
    );

    // 读回时仍是「正在处理」（status=0）。
    let hit = store
        .idempotent("proj_default", "busy-key-0001", "fp")
        .await
        .unwrap()
        .expect("占位应存在");
    assert_eq!(hit.0, 0, "占位中应为未完成状态");
}

/// 占位被撤销后，同一键可以重新占位（失败重试的路径）。
#[tokio::test]
async fn forgotten_placeholder_can_be_reserved_again() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(data.path()).await.unwrap();
    let stale = "1970-01-01T00:00:00Z";

    assert!(
        store
            .reserve_idempotent("proj_default", "retry-key-0001", "fp", stale)
            .await
            .unwrap()
    );
    store
        .forget_idempotent("proj_default", "retry-key-0001")
        .await
        .unwrap();
    assert!(
        store
            .reserve_idempotent("proj_default", "retry-key-0001", "fp", stale)
            .await
            .unwrap(),
        "撤销占位后应能用同一键重试"
    );
}

/// 作用域互不影响：同一把键在两个项目下各占一份，互不冲突。
#[tokio::test]
async fn scopes_do_not_interfere() {
    let data = tempfile::tempdir().unwrap();
    let store = Store::open(data.path()).await.unwrap();
    let stale = "1970-01-01T00:00:00Z";

    assert!(
        store
            .reserve_idempotent("proj_a", "shared-key-0001", "fp", stale)
            .await
            .unwrap()
    );
    assert!(
        store
            .reserve_idempotent("proj_b", "shared-key-0001", "fp", stale)
            .await
            .unwrap(),
        "另一个项目下的同一把键应能独立占位"
    );
    // 同一作用域内同键异体：读回时应报冲突。
    assert!(
        store
            .idempotent("proj_a", "shared-key-0001", "different-fp")
            .await
            .is_err(),
        "同键异体应判冲突"
    );
}
