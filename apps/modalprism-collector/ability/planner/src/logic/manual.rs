//! 方法逻辑：manual

use std::sync::Arc;

use assembly::domain::QueueName;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Args {
    source: String,
    queue: Option<QueueName>,
    run_now: Option<bool>,
    locator: Option<String>,
}

pub async fn run(
    services: Arc<assembly::Services>,
    args: serde_json::Value,
) -> ability_support::Result<serde_json::Value> {
    let args: Args = crate::parse(args)?;
    let run_now = args.run_now.unwrap_or(false);
    crate::map(
        services
            // 能力面的手动触发按日常追加处理；补历史带范围条件，走 HTTP 下达。
            .task_create(
                &args.source,
                args.queue,
                run_now,
                args.locator,
                false,
                assembly::domain::Track::Forward,
                assembly::TaskRange::default(),
            )
            .await,
    )
}
