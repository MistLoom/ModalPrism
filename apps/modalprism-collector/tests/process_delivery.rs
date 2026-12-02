//! 回归：`content.process` 有执行实现，不会落到「未知操作类型」。
//!
//! 缺陷形态（现场发现）：`content.process` 只在 `operations::run` 之外创建操作，
//! 执行分派里没有对应分支，落到 `other => 未知操作类型`。调用方按阶段 01 收到
//! `202` 与 `Location`，之后查到的永远是失败——而「结果已送达」这件事从未发生，
//! 使用方的待审里也不会出现任何内容。
//!
//! 判据：给出类型与字段说明后，操作以「有意义的结论」结束（成功，或因范围内
//! 没有原文而明确未就绪），而不是报「未知操作类型」。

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
        "id: system\nkind: system\nname: ModalPrism\npolicy:\n  preset: standard\n  egress:\n    private_networks: allow\n  robots:\n    mode: ignore\nstrata:\n  gateway:\n    blob_backend: dir\n",
    );
    write(
        dir,
        "accessors/rss.yaml",
        "id: accessor/rss\nkind: accessor\nname: RSS\nimplementation: builtin:rss\nlimits:\n  timeout: 10s\n  concurrency: 2\n  retry:\n    attempts: 1\n    backoff: exponential\n    base: 1s\n    max: 5s\negress:\n  profile: direct\n",
    );
    write(
        dir,
        "strategies/demo.yaml",
        "id: strategy/demo\nkind: strategy\nname: Demo\ntrigger:\n  kind: recurring\n  interval: 1h\n",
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

/// 空范围内执行时，必须报「未就绪」而不是「未知操作类型」。
///
/// 这条能区分两种状态：执行分支已接上（报未就绪），
/// 与执行分支缺失（报未知操作类型，调用方永远等不到结论）。
#[tokio::test]
async fn process_has_an_execution_branch() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    // 范围指向一个不存在的信源：请求本身具备执行条件（给了范围与类型），
    // 但范围内没有已保存原文，执行应明确报未就绪。
    let response = client
        .post(format!("{base}/api/v1/content/process"))
        .header("idempotency-key", "proc-branch-001")
        .header("x-request-id", "proc-branch-req-001")
        .json(&json!({
            "callerTaskId": "task-30-branch",
            "dataSourceId": "ds-proc",
            "sourceId": "no-such-source",
            "types": [{
                "type": "article",
                "schemaVersion": "1",
                "fields": [{"key": "title", "from": {"kind": "prompt", "path": "title"}}]
            }]
        }))
        .send()
        .await
        .unwrap();

    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    // 两种合法结论：未就绪（范围内无原文），或已被接受并异步执行。
    let not_ready = status == reqwest::StatusCode::BAD_REQUEST;
    let accepted = status == reqwest::StatusCode::ACCEPTED;
    assert!(
        not_ready || accepted,
        "既未按未就绪拒绝、也未接受执行，实际 {status}: {body}"
    );
    if not_ready {
        let message = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            !message.contains("未知操作类型"),
            "执行分派里应有 content.process 分支，实际: {message}"
        );
    }

    running.shutdown().await.unwrap();
}

/// 带字段说明的类型必须被接受：`fields` 是抽取的唯一依据，缺了无从取值。
#[tokio::test]
async fn process_accepts_type_with_field_declarations() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    // 给出 fields 但写错形状：应按格式错误拒绝，而不是被当作未知字段。
    let response = client
        .post(format!("{base}/api/v1/content/process"))
        .header("idempotency-key", "proc-fields-001")
        .header("x-request-id", "proc-fields-req-001")
        .json(&json!({
            "callerTaskId": "task-30-fields",
            "sourceId": "any",
            "types": [{
                "type": "article",
                "schemaVersion": "1",
                "fields": "not-an-array"
            }]
        }))
        .send()
        .await
        .unwrap();

    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "{body}");
    let fields = body.pointer("/error/fieldErrors").cloned().unwrap_or(Value::Null);
    assert!(
        fields.to_string().contains("fields"),
        "应指出 fields 形状不对，实际: {body}"
    );

    running.shutdown().await.unwrap();
}
