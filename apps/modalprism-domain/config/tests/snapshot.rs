//! 阶段 3 的退出标准。

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use config::{
    ConfigStore, EnvSource, LoadOptions, builtin_presets, diff, explain, overlay_system_policy,
    validate, watch,
};
use serde_json::json;

fn write(dir: &Path, rel: &str, body: &str) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn copy_presets(dir: &Path) {
    for preset in builtin_presets() {
        write(dir, &format!("presets/{}", preset.file_name), preset.source);
    }
}

fn system_yaml(policy_extra: &str) -> String {
    format!(
        "kind: system\nstrata:\n  staging:\n    dir: ./var/staging\n    ttl: 24h\npolicy:\n  preset: standard\n{policy_extra}"
    )
}

fn accessor_yaml() -> &'static str {
    r#"
id: accessor/http
kind: accessor
name: HTTP
implementation: builtin:http
limits:
  timeout: 30s
  concurrency: 4
  retry:
    attempts: 3
    backoff: exponential
    base: 1s
    max: 30s
egress:
  profile: direct
"#
}

fn source_yaml(policy: &str) -> String {
    format!(
        r#"
id: source/demo
kind: source
name: Demo
{policy}
access:
  accessor: accessor/http
  locator:
    url: https://example.com/a
pipeline: []
schedule:
  adaptive: true
  floor: 15m
  ceiling: 2h
  expectedPeriod: 7d
admission: {{}}
"#
    )
}

fn scaffold(dir: &Path) {
    copy_presets(dir);
    write(dir, "system.yaml", &system_yaml(""));
    write(dir, "accessors/http.yaml", accessor_yaml());
    write(dir, "sources/demo.yaml", &source_yaml(""));
    write(dir, "strategies/demo.yaml", &strategy_yaml());
}

/// 策略 fixture：节律/额度等行为字段与目标的唯一定义点，计划引用它。
fn strategy_yaml() -> String {
    "id: strategy/demo\nkind: strategy\nname: S\ntargets:\n  - source/demo\ntrigger:\n  kind: recurring\n  interval: 1h\n".to_string()
}

fn options() -> LoadOptions {
    LoadOptions::default()
}

#[test]
fn extra_dir_overrides_same_path_and_adds_new_sources() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let extra = tempfile::tempdir().unwrap();
    write(
        extra.path(),
        "sources/demo.yaml",
        &source_yaml("").replace("name: Demo", "name: Over"),
    );
    write(
        extra.path(),
        "sources/extra.yaml",
        &source_yaml("")
            .replace("source/demo", "source/extra")
            .replace("name: Demo", "name: Extra"),
    );
    let options = LoadOptions {
        extra_dirs: vec![extra.path().to_path_buf()],
        ..LoadOptions::default()
    };
    let snapshot = validate(dir.path(), &options).unwrap();
    assert_eq!(snapshot.modules["source/demo"]["name"], json!("Over"));
    assert_eq!(snapshot.modules["source/extra"]["name"], json!("Extra"));

    let missing = LoadOptions {
        extra_dirs: vec![dir.path().join("missing-overlay")],
        ..LoadOptions::default()
    };
    let error = validate(dir.path(), &missing).unwrap_err();
    assert!(error.to_string().contains("叠加目录不存在"), "{error}");

    let empty = tempfile::tempdir().unwrap();
    let options = LoadOptions {
        extra_dirs: vec![empty.path().to_path_buf()],
        ..LoadOptions::default()
    };
    let error = validate(dir.path(), &options).unwrap_err();
    let text = error.to_string();
    assert!(text.contains(&empty.path().display().to_string()), "{text}");
    assert!(text.contains("叠加目录为空"), "{text}");
}

#[test]
fn unset_overlay_ignores_the_overlays_directory() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "overlays/lab/sources/hidden.yaml",
        &source_yaml("")
            .replace("source/demo", "source/hidden")
            .replace("name: Demo", "name: Hidden"),
    );
    let snapshot = validate(dir.path(), &options()).unwrap();
    assert!(snapshot.modules.contains_key("source/demo"));
    assert!(
        !snapshot.modules.contains_key("source/hidden"),
        "未指定 overlay 时不应读 overlays/"
    );
}

#[test]
fn overlay_and_extra_dir_compose_by_layer() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("labels:\n  keep: base\n"),
    );
    write(
        dir.path(),
        "overlays/lab/sources/demo.yaml",
        "labels:\n  layer: overlay\n",
    );
    let outside = tempfile::tempdir().unwrap();
    write(
        outside.path(),
        "sources/demo.yaml",
        "name: Outside\nlabels:\n  layer: external\n",
    );
    write(
        outside.path(),
        "sources/extra.yaml",
        &source_yaml("")
            .replace("source/demo", "source/extra")
            .replace("name: Demo", "name: Extra")
            .replace("https://example.com/a", "https://example.com/extra"),
    );
    let options = LoadOptions {
        overlay: Some("lab".into()),
        extra_dirs: vec![outside.path().to_path_buf()],
        ..LoadOptions::default()
    };
    let snapshot = validate(dir.path(), &options).expect("三层应能合并");
    let demo = &snapshot.modules["source/demo"];
    // 外部根是最后一层：覆盖同名字段，未声明的字段保留底层值。
    assert_eq!(demo["name"], json!("Outside"));
    assert_eq!(demo["labels"]["keep"], json!("base"));
    assert_eq!(demo["labels"]["layer"], json!("external"));
    assert_eq!(snapshot.modules["source/extra"]["name"], json!("Extra"));
}

#[test]
fn retired_areas_are_registered_once() {
    // 退役名单是加载器跳过、出厂基线剔除、启动清理与测试断言的同一份事实。
    let paths = config::retired_paths();
    assert!(paths.contains(&"workflows"), "{paths:?}");
    let unique: std::collections::BTreeSet<_> = paths.iter().collect();
    assert_eq!(paths.len(), unique.len(), "退役路径不得重复: {paths:?}");
    let kinds = config::retired_kinds();
    assert!(kinds.contains(&"workflow"), "{kinds:?}");
    assert!(config::retired_since("workflows").is_some());
    assert!(config::retired_since("sources").is_none());
}

#[test]
fn extraneous_files_are_skipped_with_warnings() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    // 已下线功能留下的目录、随手放下的草稿都不该让整次加载失败，
    // 否则一份杂项文件就能让系统起不来。
    write(
        dir.path(),
        "workflows/1.yaml",
        "id: workflow/1\nkind: workflow\nname: 遗留\n",
    );
    write(dir.path(), "notes.yaml", "foo: 1\n");
    let (snapshot, warnings) = config::validate_with_warnings(dir.path(), &options()).unwrap();
    assert!(snapshot.modules.contains_key("source/demo"));
    assert!(
        warnings.iter().any(|item| item.file == "notes.yaml"),
        "草稿应记一条跳过提示: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|item| item.file.starts_with("workflows/")),
        "遗留目录整棵跳过，不逐文件告警: {warnings:?}"
    );
    // 不带警告的调用方拿到的仍是同一份快照。
    assert!(validate(dir.path(), &options()).is_ok());
}

#[test]
fn stray_file_does_not_block_reload() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let store = ConfigStore::open(dir.path(), options()).unwrap();
    write(dir.path(), "workflows/1.yaml", "kind: workflow\n");
    store.reload().expect("遗留目录不应阻断热加载");
    assert_eq!(store.snapshot().generation, 2);
    assert!(store.last_error().is_none());
    assert!(store.last_warnings().is_empty());
}

#[test]
fn plan_kind_loads_and_checks_target_existence() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "plans/demo.yaml",
        "id: plan/demo\nkind: plan\nname: P\nstrategy: strategy/demo\n",
    );
    let snapshot = validate(dir.path(), &options()).expect("计划应通过校验");
    assert!(snapshot.modules.contains_key("plan/demo"));

    // targets 指向不存在信源应被拒。
    let bad = tempfile::tempdir().unwrap();
    scaffold(bad.path());
    write(
        bad.path(),
        "strategies/ghost.yaml",
        "id: strategy/ghost\nkind: strategy\nname: G\ntargets:\n  - source/ghost\ntrigger:\n  kind: recurring\n  interval: 1h\n",
    );
    write(
        bad.path(),
        "plans/bad.yaml",
        "id: plan/bad\nkind: plan\nname: P\nstrategy: strategy/ghost\n",
    );
    assert!(
        validate(bad.path(), &options()).is_err(),
        "缺失 target 应校验失败"
    );
}

#[test]
fn preset_is_baseline_and_system_scope_follows_global_preset() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "profiles/gentle-crawl.yaml",
        r#"
id: profile/gentle-crawl
kind: profile
name: 温和抓取
egress:
  profile: per-domain-1rps
policy:
  render:
    max_level: L2
"#,
    );
    write(
        dir.path(),
        "sources/official/example-blog.yaml",
        r#"
id: source/example-blog
kind: source
name: Example
extends: [profile/gentle-crawl]
policy:
  preset: archive
  raw:
    retain: 180d
  media:
    kinds: [image]
access:
  accessor: accessor/http
  locator:
    url: https://example.com/blog/
pipeline: []
schedule:
  adaptive: true
  floor: 15m
  ceiling: 2h
  expectedPeriod: 7d
admission: {}
"#,
    );
    let snapshot = validate(dir.path(), &options()).unwrap();
    let source = snapshot.modules.get("source/example-blog").unwrap();
    assert_eq!(source.pointer("/policy/raw/retain"), Some(&json!("180d")));
    assert_eq!(source.pointer("/policy/raw/store"), Some(&json!("all")));
    assert_eq!(
        source.pointer("/policy/render/max_level"),
        Some(&json!("L2"))
    );
    assert_eq!(
        source.pointer("/policy/media/kinds"),
        Some(&json!(["image"]))
    );
    assert!(source.pointer("/policy/versions/snapshot_retain").is_none());
    assert_eq!(
        snapshot.system.pointer("/policy/versions/snapshot_retain"),
        Some(&json!("3d"))
    );

    let fields = explain(&snapshot, "source/example-blog").unwrap();
    let retain = fields
        .iter()
        .find(|field| field.path == "policy.raw.retain")
        .unwrap();
    assert_eq!(retain.value, json!("180d"));
    assert!(retain.file.ends_with("example-blog.yaml"));
    let line = fs::read_to_string(dir.path().join(&retain.file)).unwrap();
    assert!(
        line.lines()
            .nth(retain.line as usize - 1)
            .unwrap()
            .contains("180d")
    );

    let level = fields
        .iter()
        .find(|field| field.path == "policy.render.max_level")
        .unwrap();
    assert_eq!(level.value, json!("L2"));
    assert!(level.file.contains("gentle-crawl.yaml"));

    let store = fields
        .iter()
        .find(|field| field.path == "policy.raw.store")
        .unwrap();
    assert_eq!(store.value, json!("all"));
    assert_eq!(store.preset_id.as_deref(), Some("preset/standard"));
    assert_eq!(store.via_preset.as_deref(), Some("preset/archive"));

    let snap = fields
        .iter()
        .find(|field| field.path == "policy.versions.snapshot_retain")
        .unwrap();
    assert!(snap.system_scope);
    assert_eq!(snap.value, json!("3d"));
    assert!(snap.file.contains("standard.yaml"));
    assert!(snap.via_preset.is_none());
}

#[test]
fn invalid_reload_keeps_the_previous_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let store = ConfigStore::open(dir.path(), options()).unwrap();
    assert_eq!(store.snapshot().generation, 1);

    write(dir.path(), "sources/demo.yaml", &source_yaml("foo: 1\n"));
    let error = store.reload().unwrap_err();
    let text = error.to_string();
    assert!(text.contains("未知字段"), "{text}");
    assert_eq!(store.snapshot().generation, 1);
    assert!(store.snapshot().modules.contains_key("source/demo"));

    write(dir.path(), "sources/demo.yaml", &source_yaml(""));
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("").replace("accessor/http", "accessor/missing"),
    );
    let error = store.reload().unwrap_err();
    assert!(error.to_string().contains("引用不存在"), "{}", error);
    assert_eq!(store.snapshot().generation, 1);

    write(
        dir.path(),
        "system.yaml",
        &system_yaml("  locks: [robots.mode]\n  robots:\n    mode: obey-with-exemptions\n"),
    );
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("policy:\n  robots:\n    mode: ignore\n    robots_reason: because\n"),
    );
    let error = store.reload().unwrap_err();
    assert!(error.to_string().contains("锁定冲突"), "{}", error);
    assert_eq!(store.snapshot().generation, 1);
    assert!(store.snapshot().system.pointer("/policy/locks").is_none());
}

#[test]
fn keys_below_scope_fail() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("policy:\n  versions:\n    snapshot_retain: 1d\n"),
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("低于作用域"), "{}", error);

    write(dir.path(), "sources/demo.yaml", &source_yaml(""));
    write(
        dir.path(),
        "profiles/locked.yaml",
        r#"
id: profile/locked
kind: profile
name: Locked
policy:
  raw:
    redact_headers: [cookie]
"#,
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("低于作用域"), "{}", error);
}

#[test]
fn profile_source_keys_do_not_land_on_accessors() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "profiles/gentle-crawl.yaml",
        r#"
id: profile/gentle-crawl
kind: profile
name: 温和抓取
policy:
  render:
    max_level: L2
"#,
    );
    let mut accessor = accessor_yaml().to_string();
    accessor.push_str("extends: [profile/gentle-crawl]\n");
    write(dir.path(), "accessors/http.yaml", &accessor);
    let snapshot = validate(dir.path(), &options()).unwrap();
    let accessor = snapshot.modules.get("accessor/http").unwrap();
    assert!(accessor.pointer("/policy/render/max_level").is_none());

    write(
        dir.path(),
        "accessors/http.yaml",
        &format!(
            "policy:\n  render:\n    max_level: L1\n{accessor_body}",
            accessor_body = accessor_yaml()
        ),
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("低于作用域"), "{}", error);
}

#[test]
fn restart_fields_stay_on_the_opening_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let store = ConfigStore::open(dir.path(), options()).unwrap();
    write(
        dir.path(),
        "system.yaml",
        &system_yaml("").replace("./var/staging", "./var/other"),
    );
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("policy:\n  raw:\n    retain: 9d\n"),
    );
    store.reload().unwrap();
    assert_eq!(store.snapshot().generation, 2);
    assert_eq!(
        store.snapshot().system.pointer("/strata/staging/dir"),
        Some(&json!("./var/other"))
    );
    assert_eq!(
        store.applied().system.pointer("/strata/staging/dir"),
        Some(&json!("./var/staging"))
    );
    assert_eq!(
        store.applied().system.pointer("/strata/staging/ttl"),
        Some(&json!("24h"))
    );
    assert_eq!(
        store.applied().modules["source/demo"].pointer("/policy/raw/retain"),
        Some(&json!("9d"))
    );
    assert!(
        store
            .pending_restart()
            .iter()
            .any(|change| change.path == "system.strata.staging.dir")
    );
}

#[test]
fn list_ops_null_delete_and_diff() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml(
            "policy:\n  preset: archive\n  capture:\n    renditions:\n      $append: [semantic_tree_text]\n  media:\n    kinds: null\n",
        ),
    );
    let snapshot = validate(dir.path(), &options()).unwrap();
    let source = &snapshot.modules["source/demo"];
    assert_eq!(
        source.pointer("/policy/capture/renditions"),
        Some(&json!(["markdown", "semantic_tree_text"]))
    );
    assert!(source.pointer("/policy/media/kinds").is_none());
    assert_eq!(
        source.pointer("/policy/media/mode"),
        Some(&json!("download"))
    );

    write(dir.path(), "sources/demo.yaml", &source_yaml(""));
    let other = validate(dir.path(), &options()).unwrap();
    let changes = diff(&other, &snapshot);
    assert!(
        changes
            .iter()
            .any(|change| change.path.contains("renditions"))
    );
}

#[test]
fn duplicate_robots_env_and_schema_errors() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(dir.path(), "sources/again.yaml", &source_yaml(""));
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("重复的 id"), "{}", error);

    write(
        dir.path(),
        "sources/again.yaml",
        &source_yaml("").replace("source/demo", "source/again"),
    );
    write(
        dir.path(),
        "sources/again.yaml",
        r#"
id: source/again
kind: source
name: Again
policy:
  robots:
    mode: ignore
access:
  accessor: accessor/http
  locator:
    url: https://example.com/b
pipeline: []
schedule:
  interval: 1h
admission: {}
"#,
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("robots_reason"), "{}", error);

    write(
        dir.path(),
        "sources/again.yaml",
        r#"
id: source/again
kind: source
name: Again
access:
  accessor: accessor/http
  locator:
    url: ${env:BLOG}
pipeline: []
schedule:
  interval: 1h
admission: {}
labels:
  note: ${ref:accessor/http#spec.note}
"#,
    );
    write(
        dir.path(),
        "accessors/http.yaml",
        &format!(
            "spec:\n  note: ${{ref:source/again#labels.note}}\n{}",
            accessor_yaml()
        ),
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(
        error.to_string().contains("成环") || error.to_string().contains("环境变量不存在"),
        "{}",
        error
    );

    let env = LoadOptions {
        env: EnvSource::Fixed([("BLOG".into(), "https://example.com/env".into())].into()),
        ..LoadOptions::default()
    };
    let error = validate(dir.path(), &env).unwrap_err();
    assert!(error.to_string().contains("成环"), "{}", error);

    write(
        dir.path(),
        "sources/again.yaml",
        &source_yaml("").replace("source/demo", "source/again"),
    );
    write(dir.path(), "accessors/http.yaml", accessor_yaml());
    write(
        dir.path(),
        "sources/again.yaml",
        &source_yaml("")
            .replace("source/demo", "source/again")
            .replace("url: https://example.com/a", "url: ${env:BLOG}"),
    );
    let snapshot = validate(dir.path(), &env).unwrap();
    assert_eq!(
        snapshot.modules["source/again"].pointer("/access/locator/url"),
        Some(&json!("https://example.com/env"))
    );

    write(
        dir.path(),
        "sources/again.yaml",
        &source_yaml("policy:\n  raw:\n    store: 1\n").replace("source/demo", "source/again"),
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("schema"), "{}", error);
}

#[test]
fn watch_debounces_and_keeps_snapshot_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let store = Arc::new(ConfigStore::open(dir.path(), options()).unwrap());
    let _watch = watch(Arc::clone(&store), Duration::from_millis(200)).unwrap();
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("policy:\n  raw:\n    retain: 2d\n"),
    );
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("policy:\n  raw:\n    retain: 4d\n"),
    );
    assert_eq!(store.snapshot().generation, 1);
    assert!(wait_until(Duration::from_secs(2), || store
        .snapshot()
        .generation
        == 2));
    assert_eq!(
        store.snapshot().modules["source/demo"].pointer("/policy/raw/retain"),
        Some(&json!("4d"))
    );
    write(dir.path(), "sources/demo.yaml", &source_yaml("foo: 1\n"));
    assert!(wait_until(Duration::from_secs(2), || {
        store.last_error().is_some()
    }));
    assert_eq!(store.snapshot().generation, 2);
}

fn wait_until(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if ready() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    ready()
}

#[test]
fn secret_stays_a_placeholder_in_snapshot_explain_and_diff() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("").replace("name: Demo", "name: ${secret:blog/token}"),
    );
    let options = LoadOptions {
        secrets: [("blog/token".into(), "s3cret-value".into())].into(),
        ..LoadOptions::default()
    };
    let snapshot = validate(dir.path(), &options).unwrap();
    let name = snapshot.modules["source/demo"]
        .get("name")
        .cloned()
        .unwrap();
    assert_eq!(name, json!("${secret:blog/token}"));
    let rendered = serde_json::to_string(&snapshot.modules).unwrap();
    assert!(!rendered.contains("s3cret-value"));
    let fields = explain(&snapshot, "source/demo").unwrap();
    assert!(fields.iter().any(|field| field.value == name));
    assert!(!format!("{fields:?}").contains("s3cret-value"));
    let again = validate(dir.path(), &options).unwrap();
    let changes = diff(&snapshot, &again);
    assert!(changes.is_empty());
}

#[test]
fn effective_policy_includes_system_redact_headers() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let snapshot = validate(dir.path(), &options()).unwrap();
    let module = &snapshot.modules["source/demo"];
    assert!(module.pointer("/policy/raw/redact_headers").is_none());
    let policy = overlay_system_policy(&snapshot.system, module.get("policy").unwrap());
    assert_eq!(
        policy.pointer("/raw/redact_headers"),
        Some(&json!([
            "authorization",
            "cookie",
            "set-cookie",
            "proxy-authorization"
        ]))
    );
}

#[test]
fn debounce_constant_is_two_seconds() {
    assert_eq!(config::DEFAULT_DEBOUNCE, Duration::from_secs(2));
}

#[test]
fn disabled_module_keeps_an_unset_env_reference() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "sources/keyed.yaml",
        r#"
id: source/keyed
kind: source
name: Keyed
enabled: false
access:
  accessor: accessor/http
  locator:
    url: https://example.com/keyed
  spec:
    token: ${env:MISSING_PAID_KEY}
pipeline: []
schedule:
  interval: 1h
admission: {}
"#,
    );
    let snapshot = validate(dir.path(), &options()).unwrap();
    assert_eq!(
        snapshot.modules["source/keyed"].pointer("/access/spec/token"),
        Some(&json!("${env:MISSING_PAID_KEY}"))
    );
    write(
        dir.path(),
        "sources/keyed.yaml",
        r#"
id: source/keyed
kind: source
name: Keyed
enabled: true
access:
  accessor: accessor/http
  locator:
    url: https://example.com/keyed
  spec:
    token: ${env:MISSING_PAID_KEY}
pipeline: []
schedule:
  interval: 1h
admission: {}
"#,
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("环境变量不存在"), "{error}");
}

#[test]
fn egress_proxy_accepts_system_off_and_url() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    for value in ["system", "off", "http://127.0.0.1:7890"] {
        write(
            dir.path(),
            "system.yaml",
            &system_yaml(&format!("  egress:\n    proxy: {value}\n")),
        );
        let snapshot = validate(dir.path(), &options()).unwrap();
        assert_eq!(
            snapshot
                .system
                .pointer("/policy/egress/proxy")
                .and_then(|value| value.as_str()),
            Some(value)
        );
    }

    write(
        dir.path(),
        "system.yaml",
        &system_yaml("  egress:\n    proxy: bogus\n"),
    );
    assert!(validate(dir.path(), &options()).is_err());

    write(dir.path(), "system.yaml", &system_yaml(""));
    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("policy:\n  egress:\n    proxy: off"),
    );
    let snapshot = validate(dir.path(), &options()).unwrap();
    assert_eq!(
        snapshot
            .modules
            .get("source/demo")
            .and_then(|module| module.pointer("/policy/egress/proxy"))
            .and_then(|value| value.as_str()),
        Some("off")
    );

    write(
        dir.path(),
        "sources/demo.yaml",
        &source_yaml("policy:\n  egress:\n    proxy: bogus"),
    );
    assert!(validate(dir.path(), &options()).is_err());
}

#[test]
fn strata_derivations_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let base = system_yaml("");
    let valid = base.replace(
        "strata:\n",
        "strata:\n  gateway:\n    derivations:\n      - name: ocr\n        from:\n          kind: image\n          variant: image\n        produces: struct\n        variant: ocr\n        producer:\n          module: derive-ocr\n          version: '1'\n          configGeneration: 1\n        params:\n          language: zh\n        queue: render\n",
    );
    write(dir.path(), "system.yaml", &valid);
    let snapshot = validate(dir.path(), &options()).unwrap();
    assert_eq!(
        snapshot
            .system
            .pointer("/strata/gateway/derivations/0/name"),
        Some(&json!("ocr"))
    );

    let invalid = valid.replace("        queue: render\n", "        unknown: 1\n");
    write(dir.path(), "system.yaml", &invalid);
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("不符合 schema"), "{error}");
    assert!(error.to_string().contains("unknown"), "{error}");
}

#[test]
fn strata_rustfs_backend_is_validated() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    let base = system_yaml("");
    let valid = base.replace(
        "strata:\n",
        "strata:\n  gateway:\n    blob_backend: rustfs\n    rustfs:\n      exe: tools/rustfs.exe\n      offline: true\n",
    );
    write(dir.path(), "system.yaml", &valid);
    let snapshot = validate(dir.path(), &options()).unwrap();
    assert_eq!(
        snapshot.system.pointer("/strata/gateway/rustfs/offline"),
        Some(&json!(true))
    );

    // `rustfs` 段的键受 schema 约束，写错不会静默生效。
    let invalid = valid.replace("      offline: true\n", "      download: never\n");
    write(dir.path(), "system.yaml", &invalid);
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("不符合 schema"), "{error}");
    assert!(error.to_string().contains("download"), "{error}");
}

// —— 第一期第二步：策略级 pipeline / vectorize（计划为纯状态实例）——

#[test]
fn strategy_pipeline_defaults_are_optional_and_vectorize_defaults_false() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    // 缺省：pipeline 缺省为空列表语义（沿用信源默认路径），vectorize 缺省 false。
    let snapshot = validate(dir.path(), &options()).expect("策略应通过校验");
    assert_eq!(
        snapshot.modules["strategy/demo"].get("pipeline"),
        None,
        "未声明 pipeline 时保持缺省"
    );

    // 空 pipeline 合法：沿用信源默认路径，不强迫复述整条默认路径。
    write(
        dir.path(),
        "strategies/empty.yaml",
        "id: strategy/empty\nkind: strategy\nname: E\ntargets:\n  - source/demo\ntrigger:\n  kind: recurring\n  interval: 1h\npipeline: []\nvectorize: false\n",
    );
    validate(dir.path(), &options()).expect("空 pipeline 应通过校验");
}

#[test]
fn strategy_pipeline_accepts_content_processor_and_rejects_unimplemented() {
    // content-processor 已支持：策略级挂载应通过校验。
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "strategies/demo.yaml",
        "id: strategy/demo\nkind: strategy\nname: S\ntargets:\n  - source/demo\ntrigger:\n  kind: recurring\n  interval: 1h\npipeline:\n  - run: [content-processor/text-filter]\n",
    );
    validate(dir.path(), &options()).expect("content-processor 挂载应通过校验");

    // factor 挂载：因子层已支持，配置层放行（未知因子 id 由执行层明确拒绝）。
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "strategies/demo.yaml",
        "id: strategy/demo\nkind: strategy\nname: S\ntargets:\n  - source/demo\ntrigger:\n  kind: recurring\n  interval: 1h\npipeline:\n  - run: [factor/text-density]\n",
    );
    validate(dir.path(), &options()).expect("factor 挂载应通过配置校验");

    // 其他未知组件一律拒绝。
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "strategies/demo.yaml",
        "id: strategy/demo\nkind: strategy\nname: S\ntargets:\n  - source/demo\ntrigger:\n  kind: recurring\n  interval: 1h\npipeline:\n  - run: [renderer/fancy]\n",
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    assert!(error.to_string().contains("未知组件"), "{error}");
}

#[test]
fn strategy_vectorize_must_be_boolean() {
    let dir = tempfile::tempdir().unwrap();
    scaffold(dir.path());
    write(
        dir.path(),
        "strategies/demo.yaml",
        "id: strategy/demo\nkind: strategy\nname: S\ntargets:\n  - source/demo\ntrigger:\n  kind: recurring\n  interval: 1h\nvectorize: yes-please\n",
    );
    let error = validate(dir.path(), &options()).unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains("strategies/demo.yaml") && (text.contains("布尔") || text.contains("schema")),
        "{text}"
    );
}
