//! 阶段 01 验收：传递、成功条件与运行边界（01-01 至 01-18 中可独立验证的部分）。
//!
//! 覆盖：写请求双头必填与幂等重放、`callerTaskId` 原样带回、状态取值限定、
//! 只读 POST 不受双头约束、跨机监听时的服务令牌、以及单一写入进程。
//! 采集、加工、校验与入库的实现属于后续阶段，这里的用例只验证本阶段冻结的传递
//! 与运行边界，不重写那些阶段的行为。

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

async fn boot() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    modalprism_collector::Running,
    String,
) {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    (data, config, running, base)
}

/// 01-13：服务状态只取 online / degraded / maintenance，不得用其他取值代替。
async fn status_value(base: &str) -> Value {
    reqwest::get(format!("{base}/api/v1/system/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn t0113_status_uses_the_frozen_three_values() {
    let (_data, _config, running, base) = boot().await;
    let status = status_value(&base).await;
    assert!(
        matches!(
            status["status"].as_str(),
            Some("online") | Some("degraded") | Some("maintenance")
        ),
        "状态取值越界: {status}"
    );
    // 状态判断不靠其他字段：不存在用 ok 之类布尔值代替 status 的写法。
    assert!(
        status.get("ok").is_none(),
        "不得另设 ok 字段代替 status: {status}"
    );
    running.shutdown().await.unwrap();
}

/// 01-01：缺任一写请求头都不得当作有效写入，且不得留下独立执行。
#[tokio::test]
async fn t0101_missing_write_headers_are_refused() {
    let (_data, _config, running, base) = boot().await;
    let body = json!({"sourceId": "demo", "mode": "normal", "callerTaskId": "task-0101"});
    let client = reqwest::Client::new();
    let url = format!("{base}/api/v1/collection/runs");

    // 双头都缺。
    let response = client.post(&url).json(&body).send().await.unwrap();
    assert_eq!(response.status(), 400, "缺双头必须被拒绝");

    // 只缺请求编号。
    let response = client
        .post(&url)
        .header("idempotency-key", "phase01-missing-request-id")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "缺 X-Request-Id 必须被拒绝");

    // 只缺幂等键。
    let response = client
        .post(&url)
        .header("x-request-id", "req_phase01_missing_key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "缺 Idempotency-Key 必须被拒绝");

    // 幂等键长度越界（少于 8 个字符）。
    let response = client
        .post(&url)
        .header("idempotency-key", "short")
        .header("x-request-id", "req_phase01_short_key")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "过短的幂等键必须被拒绝");

    // 被拒绝的请求不得留下执行。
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
        "被拒绝的写请求不得产生执行: {operations}"
    );
    running.shutdown().await.unwrap();
}

/// 01-03 / 01-05：下达返回 202 与 Location，并且 callerTaskId 原样带回。
#[tokio::test]
async fn t0103_t0105_accepted_run_returns_location_and_caller_task_id() {
    let (_data, _config, running, base) = boot().await;
    let client = reqwest::Client::new();
    let caller_task_id = "01-Task-ABC_x";
    let response = client
        .post(format!("{base}/api/v1/collection/runs"))
        .header("idempotency-key", "phase01-accept-0001")
        .header("x-request-id", "req_phase01_accept_1")
        .json(&json!({"sourceId": "demo", "mode": "normal", "callerTaskId": caller_task_id}))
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
    assert_eq!(status, 202, "下达必须返回 202: {operation}");
    let id = operation["operationId"].as_str().unwrap().to_string();
    assert_eq!(
        location.as_deref(),
        Some(format!("/api/v1/operations/{id}").as_str()),
        "必须给出可查询的 Location"
    );

    // 01-05：执行查询按原值带回，不改写为 operationId。
    let queried: Value = client
        .get(format!("{base}/api/v1/operations/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        queried["callerTaskId"], caller_task_id,
        "执行查询必须原样带回 callerTaskId: {queried}"
    );
    running.shutdown().await.unwrap();
}

/// 01-02：同键同体重放返回同一执行，不推进两次；同键异体直接冲突。
#[tokio::test]
async fn t0102_replaying_the_same_key_is_not_a_second_write() {
    let (_data, _config, running, base) = boot().await;
    let client = reqwest::Client::new();
    let url = format!("{base}/api/v1/collection/runs");
    let body = json!({"sourceId": "demo", "mode": "normal", "callerTaskId": "task-0102"});
    let send = |body: Value| {
        client
            .post(&url)
            .header("idempotency-key", "phase01-replay-0001")
            .header("x-request-id", "req_phase01_replay")
            .json(&body)
            .send()
    };
    let first: Value = send(body.clone()).await.unwrap().json().await.unwrap();
    let replay: Value = send(body.clone()).await.unwrap().json().await.unwrap();
    assert_eq!(
        replay["operationId"], first["operationId"],
        "同键同体重放必须返回同一执行: {first} / {replay}"
    );

    // 同键不同体不是重放，而是用错键：必须拒绝，不能悄悄当成新的写入。
    let conflict = send(json!({"sourceId": "demo", "mode": "dryRun", "callerTaskId": "task-0102"}))
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409, "同键异体必须拒绝");
    running.shutdown().await.unwrap();
}

/// 幂等键按作用域分开：同一把键在不同项目下是两次写入，不能互相覆盖或误判冲突。
///
/// 不分开时，AIEPOCH 用 `callerTaskId` 当幂等键的做法会撞键：两个数据来源只要
/// 出现同名任务就直接 409，而它们本无关系。
#[tokio::test]
async fn idempotency_keys_are_scoped_per_project() {
    let (_data, _config, running, base) = boot().await;
    let client = reqwest::Client::new();
    let url = format!("{base}/api/v1/collection/runs");
    let key = "phase01-scope-shared";
    let body = json!({"sourceId": "demo", "mode": "dryRun", "callerTaskId": "task-scope"});
    let send = |project: &'static str| {
        client
            .post(&url)
            .header("idempotency-key", key)
            .header("x-request-id", format!("req_scope_{project}"))
            .header("x-project-id", project)
            .json(&body)
            .send()
    };

    let first: Value = send("proj_default").await.unwrap().json().await.unwrap();
    // 同一把键、另一个项目：应作为独立写入，拿到自己的执行而不是重放上面那次。
    let other: Value = send("proj_other").await.unwrap().json().await.unwrap();
    assert_ne!(
        other["operationId"], first["operationId"],
        "不同项目下的同一把键不是重放: {first} / {other}"
    );

    // 同项目同键同体重放，仍返回首次结果。
    let replay: Value = send("proj_default").await.unwrap().json().await.unwrap();
    assert_eq!(
        replay["operationId"], first["operationId"],
        "同项目同键重放必须返回首次执行: {replay}"
    );
    running.shutdown().await.unwrap();
}

/// 崩溃留下的未完成占位不得把同一把键永久锁死。
///
/// 占位后进程退出会留下 `status = 0` 的行；若永久按「正在处理」拒绝，这个键
/// 就再也不能用了，调用方只能自己换键——而换键等于重试被当成新写入。
#[tokio::test]
async fn stale_unfinished_placeholder_does_not_block_the_key_forever() {
    let (data, _config, running, base) = boot().await;
    let key = "phase01-stale-placeholder";
    // 直接写一行「占位已过期」：模拟上次执行在占位之后崩溃。
    let db = data.path().join("control.db");
    assert!(db.is_file(), "控制面数据库应已创建: {}", db.display());
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO idempotency(scope, key, fingerprint, status, body, created_at)
         VALUES ('proj_default', ?, 'stale-fingerprint', 0, '', '1970-01-01T00:00:00Z')",
    )
    .bind(key)
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/collection/runs"))
        .header("idempotency-key", key)
        .header("x-request-id", "req_after_stale")
        .json(&json!({"sourceId": "demo", "mode": "dryRun"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        202,
        "过期占位应允许同一把键接管，而不是永久返回 409"
    );
    running.shutdown().await.unwrap();
}
#[tokio::test]
async fn read_only_posts_do_not_require_write_headers() {
    let (_data, _config, running, base) = boot().await;
    let client = reqwest::Client::new();
    // 试解析：缺双头也应进入实现本身（这里因缺少输入得到 400，而不是缺头的 400）。
    let response = client
        .post(format!("{base}/api/v1/parse"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let error: Value = response.json().await.unwrap();
    assert_eq!(status, 400);
    let fields = error["error"]["fieldErrors"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !fields
            .iter()
            .any(|field| field["field"] == json!("Idempotency-Key")
                || field["field"] == json!("X-Request-Id")),
        "只读 POST 不应被要求写请求头: {error}"
    );
    running.shutdown().await.unwrap();
}

/// 01-16：本机互访时只监听本机，且不要求服务令牌。
#[tokio::test]
async fn t0116_loopback_deployment_needs_no_token() {
    let (_data, _config, running, base) = boot().await;
    assert!(
        running.http().ip().is_loopback(),
        "默认应只监听本机: {}",
        running.http()
    );
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/collection/runs"))
        .header("idempotency-key", "phase01-loopback-01")
        .header("x-request-id", "req_phase01_loopback")
        .json(&json!({"sourceId": "demo", "mode": "dryRun"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202, "本机互访不应要求服务令牌");
    running.shutdown().await.unwrap();
}
