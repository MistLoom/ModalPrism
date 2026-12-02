//! 回归：投递规则的监听对象能解析出信源。
//!
//! 缺陷形态（现场发现）：计划声明只携带策略引用，目标信源在策略上。
//! `listener_sources` 原直接读计划声明的 `targets`，拿到空数组，
//! 于是一条规则永远匹配不到任何信源——采集与启用两侧都显示正常，
//! 投递却一次都不发生，待审页永远为空。
//!
//! 判据：按计划监听时，信源来自其引用的策略；计划自带 targets 的旧写法仍兼容。

use std::fs;
use std::path::Path;

use config::builtin_presets;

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
        "accessors/http.yaml",
        "id: accessor/http\nkind: accessor\nname: HTTP\nimplementation: builtin:http\nlimits:\n  timeout: 10s\n  concurrency: 2\n  retry:\n    attempts: 1\n    backoff: exponential\n    base: 1s\n    max: 5s\negress:\n  profile: direct\n",
    );
    // 策略持有目标信源；计划只引用策略。
    // 信源声明必须齐备：配置校验会拒绝引用不存在的信源，
    // 而校验失败会让 boot 直接返回错误，测不到解析逻辑。
    write(
        dir,
        "sources/feed-a.yaml",
        "id: source/feed-a\nkind: source\nname: Feed A\nproject: proj_default\nshared: true\nsourceType: web\naccess:\n  accessor: accessor/http\n  locator:\n    url: \"https://example.com/a\"\npipeline: []\n",
    );
    write(
        dir,
        "sources/feed-b.yaml",
        "id: source/feed-b\nkind: source\nname: Feed B\nproject: proj_default\nshared: true\nsourceType: web\naccess:\n  accessor: accessor/http\n  locator:\n    url: \"https://example.com/b\"\npipeline: []\n",
    );
    write(
        dir,
        "strategies/feed-bundle.yaml",
        "id: strategy/feed-bundle\nkind: strategy\nname: 官方订阅\ntargets:\n  - source/feed-a\n  - source/feed-b\ntrigger:\n  kind: recurring\n  interval: 6h\n",
    );
    write(
        dir,
        "plans/via-strategy.yaml",
        "id: plan/via-strategy\nkind: plan\nname: 引用策略的计划\nstrategy: strategy/feed-bundle\n",
    );
}

/// 计划只带策略引用时，监听对象仍能解析出该策略的目标信源。
///
/// 这条是「投递一次都不触发」的直接判据：解析为空则 `auto_round`
/// 里 `sources.is_empty()` 恒为真，规则被静默跳过。
#[tokio::test]
async fn listener_sources_follows_strategy_reference() {
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    config_dir(config.path());
    let running = modalprism_collector::boot(
        data.path(),
        config.path(),
        assembly::Binds {
            http: "127.0.0.1:0".parse().unwrap(),
            proxy: "127.0.0.1:0".parse().unwrap(),
            push: "127.0.0.1:0".parse().unwrap(),
        },
    )
    .await
    .unwrap();

    let sources = domain_api::delivery::listener_sources_for_test(
        &running.api(),
        &serde_json::json!({"kind": "plan", "id": "via-strategy"}),
    )
    .await;
    assert_eq!(
        sources,
        vec!["feed-a".to_string(), "feed-b".to_string()],
        "监听计划时应沿策略引用取到目标信源，否则规则永远匹配不到内容"
    );

    running.shutdown().await.unwrap();
}
