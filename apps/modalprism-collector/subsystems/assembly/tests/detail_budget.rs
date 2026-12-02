//! 跟进预算必须真的被读到。
//!
//! 缺陷形态（现场发现）：`detail_budget` 取 `spec` 的每个值，再按
//! `/detail/maxFetches` 取值。按直觉写成 `spec.detail.maxFetches` 会少一层，
//! 读到 0；而 0 的含义是「不生成跟进任务」——订阅源的正文因此永远停在
//! RSS 摘要上，采集与入库两侧都不报错。
//!
//! 这个测试固定「声明形态 → 读到预算」这一契约，避免再靠猜路径。

use serde_json::json;

// 与 execute.rs 中 detail_budget 相同的取法。
fn detail_budget(module: &serde_json::Value) -> usize {
    let Some(steps) = module.get("pipeline").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut max = 0u64;
    for step in steps {
        let Some(spec) = step.get("spec").and_then(|v| v.as_object()) else {
            continue;
        };
        for value in spec.values() {
            if let Some(count) = value.pointer("/detail/maxFetches").and_then(|v| v.as_u64()) {
                max = max.max(count);
            }
        }
    }
    usize::try_from(max).unwrap_or(0)
}

#[test]
fn nested_fetch_detail_is_read() {
    // 正确形态：spec 下再套一层，其值里带 detail.maxFetches。
    let module = json!({
        "id": "source/demo",
        "pipeline": [
            { "run": ["adapter/feed-items"] },
            {
                "for": "follow",
                "spec": { "fetch": { "detail": { "maxFetches": 20 } } },
                "run": ["adapter/smart-content"]
            }
        ]
    });
    assert_eq!(
        detail_budget(&module),
        20,
        "spec.fetch.detail.maxFetches 必须被读到"
    );
}

#[test]
fn flat_detail_is_not_read() {
    // 错误形态：少一层。这正是曾经上线过的写法，读出来是 0。
    let module = json!({
        "pipeline": [
            {
                "for": "follow",
                "spec": { "detail": { "maxFetches": 20 } },
                "run": ["adapter/smart-content"]
            }
        ]
    });
    assert_eq!(
        detail_budget(&module),
        0,
        "少一层时读不到——这正是导致跟进永不生成的形态"
    );
}

#[test]
fn missing_budget_means_no_follow() {
    // 完全不声明时为 0，调用方据此不生成跟进任务。
    let module = json!({
        "pipeline": [{ "for": "follow", "run": ["adapter/smart-content"] }]
    });
    assert_eq!(detail_budget(&module), 0);
}

#[test]
fn multiple_steps_take_the_max() {
    let module = json!({
        "pipeline": [
            { "spec": { "a": { "detail": { "maxFetches": 5 } } } },
            { "spec": { "b": { "detail": { "maxFetches": 30 } } } }
        ]
    });
    assert_eq!(detail_budget(&module), 30, "多步声明时取最大值");
}
