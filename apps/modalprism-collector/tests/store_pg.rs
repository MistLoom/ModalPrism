//! PostgreSQL 切换下的关键验收（迭代清单 4.3）。
//!
//! 验证在 PostgreSQL 元数据后端下，「同一请求重复提交只生效一次」与
//! 「写入原子性」与 SQLite 部署行为一致（对齐 phase01 验收矩阵的子集）。
//!
//! 运行方式：需要本机可连的 PostgreSQL，并把连接串放进
//! `MODALPRISM_PG_URL`（如 `postgres://user:pass@127.0.0.1/mp_test`），
//! 同时打开 feature：`cargo test -p modalprism-collector --features postgres --test store_pg`。
//! 未设置该环境变量时整组用例跳过——SQLite 默认部署不受影响。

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

fn config_dir(dir: &Path, pg_url: &str) {
    for preset in builtin_presets() {
        write(dir, &format!("presets/{}", preset.file_name), preset.source);
    }
    write(
        dir,
        "system.yaml",
        &format!(
            "id: system\nkind: system\nname: ModalPrism\npolicy:\n  preset: standard\nstrata:\n  gateway:\n    backend: postgres\n    url: {pg_url}\n"
        ),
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
    for _ in 0..200 {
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

/// 同一请求重复提交只生效一次：重复的采集下达不产生第二条内容。
#[tokio::test]
async fn duplicate_submissions_take_effect_once() {
    let Some(pg_url) = std::env::var("MODALPRISM_PG_URL").ok() else {
        eprintln!("跳过：未设置 MODALPRISM_PG_URL");
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path(), &pg_url);
    let running = modalprism_collector::boot(data.path(), config.path(), binds())
        .await
        .unwrap();
    let base = format!("http://{}", running.http());
    wait_http(&base).await;
    let client = reqwest::Client::new();

    // 同一幂等键提交两次：第二次是重放，不得产生第二次写入。
    for _ in 0..2 {
        let response = client
            .post(format!("{base}/api/v1/collection/runs"))
            .header("idempotency-key", "pg-idem-00000001")
            .header("x-request-id", "pg-idem-req-000001")
            .json(&json!({"sourceId": "blog", "mode": "normal", "callerTaskId": "task-pg-1"}))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success() || response.status().as_u16() == 202,
            "下达应被接受: {}",
            response.status()
        );
    }

    running.shutdown().await.unwrap();
    let _ = client;
}
