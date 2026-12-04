//! ModalPrism 领域公共 API。
//!
//! 这是控制台与受控集成唯一使用的 HTTP 契约：`/api/v1` 的领域资源、
//! 持久化 Operation、统一错误、请求关联和观测流。内部 Ability 与配置目录
//! 不出现在协议里；Node.js 只托管 SPA 并原样代理本服务。

mod bindings;
mod catalog;
mod channels;
mod collection;
mod content;
pub mod content_process;
pub mod delivery;
pub mod delivery_package;
pub mod dictionary;
pub mod engine;
mod error;
pub mod external;
pub mod extraction;
pub mod ingest_delivery;
mod maintenance;
mod models;
pub mod monitor;
mod notifications;
mod observe;
mod operations;
mod preconditions;
pub mod process;
pub mod processing;
mod projects;
pub mod search;
mod settings;
mod source_groups;
mod store;
mod subscriptions;
mod surface;
mod system;
pub mod tools;
mod util;
mod wizard;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use assembly::Services;
use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tower::ServiceExt;

pub use error::{ApiError, ApiError as Error};
pub use store::Store;

use crate::error::REQUEST_ID;

/// HTTP 服务版本，随公开协议冻结。
pub const API_VERSION: &str = "1.0.0";

/// 幂等键占位的失效时长（分钟）。
///
/// 占位后进程崩溃会留下未完成行；超过这个时长允许同一键被新请求接管，
/// 避免一行残留把某个键永久锁死。
const IDEMPOTENCY_HOLD_MINUTES: i64 = 10;

/// 结构化解析钩子：宿主（collector）注入 rawprism 调用；未设置时 /parse 返回 412。
pub type ParseHookFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>>;
pub type ParseHook = Arc<dyn Fn(&Value) -> ParseHookFuture + Send + Sync>;

/// 框架监测投影钩子：宿主（collector）把 `leaf_monitor::MonitorApp` 包成同步视图。
/// `what` 取 chains/events/stats/graph/summary，`tail` 为事件截取条数。
pub type MonitorHook = Arc<dyn Fn(&str, usize) -> Value + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
    pub services: Arc<Services>,
    pub store: Store,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub http_addr: SocketAddr,
    pub started_at: String,
    pub maintenance: Arc<AtomicBool>,
    pub resetting: Arc<AtomicBool>,
    pub retention_at: Arc<AtomicU64>,
    /// 宿主注入的钩子经 `OnceLock` 一次性写入：`open` 会 spawn 持 Arc 的后台任务，
    /// 返回后再拿可变引用已不可能（Arc::get_mut 静默失败），共享后单写仍安全。
    pub parse_hook: std::sync::OnceLock<ParseHook>,
    pub monitor_hook: std::sync::OnceLock<MonitorHook>,
    /// 跨机部署的服务令牌（启动时读入）。本机互访时为 `None`。
    pub service_token: Option<String>,
}

pub type Shared = Arc<AppState>;

impl AppState {
    pub async fn open(
        services: Arc<Services>,
        config_dir: &Path,
        data_dir: &Path,
        http_addr: SocketAddr,
    ) -> Result<Shared, ApiError> {
        let store = Store::open(data_dir).await?;
        let state = Arc::new(Self {
            services,
            store,
            config_dir: config_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            http_addr,
            started_at: now(),
            maintenance: Arc::new(AtomicBool::new(false)),
            resetting: Arc::new(AtomicBool::new(false)),
            retention_at: Arc::new(AtomicU64::new(0)),
            parse_hook: std::sync::OnceLock::new(),
            monitor_hook: std::sync::OnceLock::new(),
            // 只在启动时读一次：令牌变更需要重启，这也让「哪来的令牌」可追溯。
            service_token: wire::service_token(),
        });
        // 作业事件出口：planner 租约下执行的取数/跟页任务把 raw.ready、
        // normalized.ready、job.failed、job.cancelled 落进观察事件流。
        // 仅观察用途，写入失败不影响采集。
        {
            let sink_state = std::sync::Arc::clone(&state);
            state.services.events.set_sink(std::sync::Arc::new(
                move |event: &str, payload: &Value| {
                    let state = std::sync::Arc::clone(&sink_state);
                    let event = event.to_string();
                    let payload = payload.clone();
                    tokio::spawn(async move {
                        let kind = format!("collection.{}", event.replace('.', "_"));
                        let _ = observe::append_event(
                            &state,
                            &kind,
                            &kind,
                            payload.clone(),
                            observe::Refs::default(),
                        )
                        .await;
                    });
                },
            ));
        }
        // 初始化步骤全部降级为「可失败但不停机」：设置、默认项目与出厂快照都能在
        // 后续请求里按需重建（见 settings_doc / ensure_factory_snapshot），把单个
        // 初始化失败升级成整个领域 API 启不来并不划算。
        retire_documents(&state).await;
        if let Err(error) = settings::seed(&state).await {
            tracing::error!(detail = %error.message, "默认设置初始化失败，将在首次读取时重建");
        }
        if let Err(error) = projects::seed(&state).await {
            tracing::error!(detail = %error.message, "默认项目初始化失败");
        }
        if let Err(error) = maintenance::ensure_factory_snapshot(&state).await {
            tracing::warn!(detail = %error.message, "出厂快照建立失败，恢复出厂将不可用");
        }
        if let Err(error) = observe::append_audit(
            &state,
            "system.start",
            "succeeded",
            "领域 API 启动",
            json!({"version": API_VERSION}),
            None,
        )
        .await
        {
            tracing::warn!(detail = %error.message, "启动审计写入失败");
        }
        let resume = Arc::clone(&state);
        tokio::spawn(async move {
            crate::operations::recover_interrupted(resume).await;
        });
        let retention = Arc::clone(&state);
        tokio::spawn(async move {
            crate::observe::maybe_retention(&retention).await;
        });
        let stops = Arc::clone(&state);
        tokio::spawn(async move {
            crate::observe::watch_plan_stops(&stops).await;
        });
        // 自动投递轮询：订阅式实现，放在领域层，不改采集链路。
        let sweeper = Arc::clone(&state);
        tokio::spawn(async move {
            crate::delivery::spawn_auto_sweeper(sweeper).await;
        });
        // 数据订阅处理轮询：识别-抽取-校验-格式化-投递，独立于采集主链路。
        let subscriptions = Arc::clone(&state);
        tokio::spawn(async move {
            crate::subscriptions::spawn_subscription_sweeper(subscriptions).await;
        });
        Ok(state)
    }

    pub fn in_maintenance(&self) -> bool {
        self.maintenance.load(Ordering::Relaxed)
    }

    pub fn enter_maintenance(&self) {
        self.maintenance.store(true, Ordering::Relaxed);
    }

    pub fn leave_maintenance(&self) {
        self.maintenance.store(false, Ordering::Relaxed);
    }

    /// 同一时刻只允许一个清空/恢复出厂事务。
    pub fn try_begin_reset(&self) -> bool {
        self.resetting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn end_reset(&self) {
        self.resetting.store(false, Ordering::SeqCst);
    }

    pub fn reset_in_progress(&self) -> bool {
        self.resetting.load(Ordering::SeqCst)
    }
}

/// 清掉已下线功能遗留的元数据。
///
/// 配置目录里的已下线声明由组合根在启动时退役（见 assembly 的 recover），对应的文档
/// kind 也必须一起作废——否则库里留着一批没有任何读取方的数据，恢复出厂才清掉。
/// 名单来自 `config::retired_kinds`，这里不再自己维护一份。
async fn retire_documents(state: &Shared) {
    let mut removed = 0u64;
    for kind in config::retired_kinds() {
        match state.store.delete_kind(kind).await {
            Ok(count) => removed += count,
            Err(error) => {
                tracing::warn!(kind, detail = %error.message, "已下线数据清理失败");
            }
        }
    }
    if removed == 0 {
        return;
    }
    tracing::warn!(removed, "已下线功能的数据已清理");
    if let Err(error) = observe::append_audit(
        state,
        "config.retire",
        "succeeded",
        "清理已下线功能数据",
        json!({"documents": removed}),
        None,
    )
    .await
    {
        tracing::warn!(detail = %error.message, "退役审计写入失败");
    }
}

/// 组装 `/api/v1` 路由。
pub fn router(state: Shared) -> Router {
    let api = Router::new()
        .merge(system::routes())
        .merge(catalog::routes())
        .merge(bindings::routes())
        .merge(collection::routes())
        .merge(content::routes())
        .merge(channels::routes())
        .merge(delivery::routes())
        .merge(notifications::routes())
        .merge(external::routes())
        .merge(monitor::routes())
        .merge(projects::routes())
        .merge(wizard::routes())
        .merge(search::routes())
        .merge(surface::routes())
        .merge(dictionary::routes())
        .merge(tools::routes())
        .merge(preconditions::routes())
        .merge(settings::routes())
        .merge(subscriptions::routes())
        .merge(operations::routes())
        .merge(observe::routes())
        .merge(maintenance::routes())
        .with_state(Arc::clone(&state))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            idempotency,
        ))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            service_token_guard,
        ))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            maintenance_guard,
        ))
        .layer(middleware::from_fn_with_state(state, associate));
    let routes = Router::new().nest("/api/v1", api);
    // 动作路径用 `:action` 表达，但 matchit 不接受参数段带冒号；
    // Router::layer 发生在路径匹配之后，因此只能由 fallback 先重写再二次分发。
    let dispatch = routes
        .clone()
        .fallback(|| async { ApiError::not_found("接口").into_response() });
    routes.fallback(move |request: Request| {
        let dispatch = dispatch.clone();
        async move {
            let request_id = format!("req_{}", ulid::Ulid::new().to_string().to_lowercase());
            REQUEST_ID
                .scope(request_id, async move {
                    let Some(request) = rewrite_action_request(request) else {
                        return ApiError::not_found("接口").into_response();
                    };
                    match dispatch.oneshot(request).await {
                        Ok(response) => response,
                        Err(error) => match error {},
                    }
                })
                .await
        }
    })
}

/// 把路径最后一段的 `:action` 改写成 `/action`。
fn rewrite_action_request(mut request: Request) -> Option<Request> {
    let uri = request.uri().clone();
    let (head, last) = uri.path().rsplit_once('/')?;
    let (base, action) = last.split_once(':')?;
    if base.is_empty() || action.is_empty() {
        return None;
    }
    let query = uri
        .query()
        .map(|value| format!("?{value}"))
        .unwrap_or_default();
    let rewritten = format!("{head}/{base}/{action}{query}").parse().ok()?;
    let mut parts = uri.into_parts();
    parts.path_and_query = Some(rewritten);
    *request.uri_mut() = axum::http::Uri::from_parts(parts).ok()?;
    Some(request)
}

/// 请求关联：生成或接受 X-Request-Id，写入 task-local 与响应头，并记录访问日志。
async fn associate(State(state): State<Shared>, mut request: Request, next: Next) -> Response {
    let incoming = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let request_id =
        incoming.unwrap_or_else(|| format!("req_{}", ulid::Ulid::new().to_string().to_lowercase()));
    request
        .extensions_mut()
        .insert(RequestId(request_id.clone()));
    // :action 重写会二次分发并重跑 associate：已有活跃项目时不得覆盖。
    if request.extensions().get::<ActiveProject>().is_none() {
        let active_project = request
            .headers()
            .get("x-project-id")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        request
            .extensions_mut()
            .insert(ActiveProject(active_project));
    }
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let started = Instant::now();
    let response = REQUEST_ID
        .scope(request_id.clone(), next.run(request))
        .await;
    let ms = started.elapsed().as_millis() as u64;
    let status = response.status().as_u16();
    let level = if status >= 500 {
        "error"
    } else if status >= 400 {
        "warn"
    } else {
        "info"
    };
    let record = json!({
        "timestamp": now(),
        "level": level,
        "kind": "http",
        "message": format!("{method} {path} {status}"),
        "requestId": request_id,
        "operationId": Value::Null,
        "taskId": Value::Null,
        "sourceId": Value::Null,
        "contentId": Value::Null,
        "runId": Value::Null,
        "attemptId": Value::Null,
        "deliveryId": Value::Null,
        "configGeneration": state.services.config_generation() as i64,
        "data": {"method": method.as_str(), "path": path, "status": status, "durationMs": ms},
    });
    let _ = state.store.append_record(&record, "logs").await;
    crate::observe::maybe_retention(&state).await;
    let mut response = response;
    if let Ok(value) = axum::http::HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

#[derive(Clone, Debug)]
pub struct RequestId(pub String);

/// 当前请求的活跃项目（由 `x-project-id` 头经中间件写入扩展）。
/// `None` 表示未显式指定项目：读写按默认项目处理，列表可用 `?scope=all` 取消过滤。
#[derive(Clone, Debug)]
pub struct ActiveProject(pub Option<String>);

impl ActiveProject {
    /// 无头时回落默认项目。
    pub fn id(&self) -> &str {
        self.0
            .as_deref()
            .unwrap_or(crate::projects::DEFAULT_PROJECT_ID)
    }

    /// 是否显式携带了项目头。
    pub fn is_explicit(&self) -> bool {
        self.0.is_some()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for ActiveProject {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<ActiveProject>()
            .cloned()
            .unwrap_or(ActiveProject(None)))
    }
}

/// 只读方法：不改状态，不要求写请求双头，也不进重放缓存。
fn is_read_request(method: &Method, path: &str) -> bool {
    !route_writes(method.as_str(), path)
}

/// 用 POST 表达的查询入口：检索、抓取、结构化识别都只读，不落业务状态。
///
/// 它们每次都应返回当前结果；按幂等键回放会把上一次的结果当成这一次的结果返回，
/// 因此不要求双头，也不进重放缓存。清单由 `external_docs.rs` 的路由一致性测试守住：
/// 路由改名或下线而清单没跟着改，测试会失败。
pub const QUERY_POST_PATHS: &[&str] = &["/search", "/fetch", "/parse"];

fn is_query_post(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    QUERY_POST_PATHS.contains(&path)
}

/// 该路由是否会写存储。
///
/// 只读清单里多登记一条写路由，那条路由就会静默跳过幂等保护——比起多要一次
/// 双头的可见失败，这种静默失效危险得多。因此这里对未登记的写方法一律按写入
/// 处理，由 `external_docs.rs` 核对清单里的路径确实只读。
pub fn route_writes(method: &str, path: &str) -> bool {
    !matches!(method, "GET" | "HEAD" | "OPTIONS") && !is_query_post(path)
}

/// 维护模式拒绝写入；维护端点自身与操作取消/重试保持可达。
async fn maintenance_guard(State(state): State<Shared>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let writable = !is_read_request(request.method(), &path);
    // 维护期间只保留取消/重试入口；新的清空、预演与写入全部阻断。
    // 维护端点自身保持可达：上次清空/恢复出厂失败后，控制台要能重新预演再执行，
    // 而不是只能重启进程。
    let allowed = path.contains(":cancel")
        || path.contains(":retry")
        || path.contains("/cancel")
        || path.contains("/retry")
        || path.contains("/maintenance/");
    if writable && state.in_maintenance() && !allowed {
        return ApiError::maintenance().into_response();
    }
    next.run(request).await
}

/// 阶段 01 运行边界：监听范围超出本机时，写接口要求 Authorization: Bearer 服务令牌。
/// 本机互访（默认 127.0.0.1:17880）不要求令牌，不使用操作者登录凭证。
/// 判定规则在 `wire`，与其他调用方同源；令牌在启动时读入 `AppState`，
/// 不在每个请求里重读环境变量——那样测试无法在进程内并行，也看不出令牌来源。
async fn service_token_guard(
    State(state): State<Shared>,
    request: Request,
    next: Next,
) -> Response {
    let provided = request
        .headers()
        .get(wire::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let visit = wire::judge_visit(
        state.http_addr.ip().is_loopback(),
        !is_read_request(request.method(), request.uri().path()),
        state.service_token.as_deref(),
        provided.as_deref(),
    );
    match visit {
        wire::Visit::Allow => next.run(request).await,
        wire::Visit::Unauthorized => {
            ApiError::unauthorized("写接口需要有效的 Authorization: Bearer 服务令牌")
                .into_response()
        }
        wire::Visit::TokenNotConfigured => ApiError::dependency(
            "服务监听超出本机，须配置服务令牌（MODALPRISM_SERVICE_TOKEN）后才能接受写入",
        )
        .into_response(),
    }
}

/// 幂等重放：写请求必须携带 `Idempotency-Key` 与 `X-Request-Id`，
/// 同键同体重放返回首次结果。规则与服务端、各个自有调用方同源（见 `wire`）。
async fn idempotency(State(state): State<Shared>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    if is_read_request(&method, request.uri().path()) {
        return next.run(request).await;
    }
    // 阶段 01 约定：写请求必须同时携带 Idempotency-Key 与 X-Request-Id；
    // 缺任一不得当作有效写入（不产生新的独立执行，也不更新进度）。
    let request_id = request
        .headers()
        .get(wire::REQUEST_ID)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    if wire::check_request_id(&request_id).is_err() {
        return ApiError::validation("X-Request-Id", "missing", "写请求必须携带 X-Request-Id")
            .into_response();
    }
    let Some(key) = request
        .headers()
        .get(wire::IDEMPOTENCY_KEY)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .map(str::to_string)
    else {
        return ApiError::validation(
            "Idempotency-Key",
            "missing",
            "写请求必须携带 Idempotency-Key",
        )
        .into_response();
    };
    if let Err(reason) = wire::check_idempotency_key(&key) {
        return match reason {
            wire::KeyRejection::Missing => ApiError::validation(
                "Idempotency-Key",
                "missing",
                "写请求必须携带 Idempotency-Key",
            ),
            wire::KeyRejection::Length => {
                ApiError::validation("Idempotency-Key", "length", "长度需要在 8 到 200 之间")
            }
        }
        .into_response();
    }
    let (parts, body) = request.into_parts();
    let bytes = match axum::body::to_bytes(body, 32 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return ApiError::invalid("读取请求体失败").into_response(),
    };
    let fingerprint = util::fingerprint(method.as_str(), &parts.uri.to_string(), &bytes);
    // 作用域取活跃项目：同一次调用在不同项目下是两次写入，键不能互相覆盖。
    // 未指定项目时归默认项目，与其余项目隔离口径一致。
    let scope = project_scope(&parts);
    let stale_before = stale_cutoff(IDEMPOTENCY_HOLD_MINUTES);
    match state
        .store
        .reserve_idempotent(&scope, &key, &fingerprint, &stale_before)
        .await
    {
        Ok(true) => {}
        Ok(false) => match state.store.idempotent(&scope, &key, &fingerprint).await {
            Ok(Some((status, body))) if status != 0 => {
                let mut response = Response::new(Body::from(body.to_string()));
                *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("application/json"),
                );
                response.headers_mut().insert(
                    "idempotent-replayed",
                    axum::http::HeaderValue::from_static("true"),
                );
                return response;
            }
            Ok(Some(_)) | Ok(None) => {
                return ApiError::conflict("相同 Idempotency-Key 的请求正在处理").into_response();
            }
            Err(error) => return error.into_response(),
        },
        Err(error) => return error.into_response(),
    }
    let request = Request::from_parts(parts, Body::from(bytes));
    let response = next.run(request).await;
    let status = response.status();
    if status.is_success() {
        let (parts, body) = response.into_parts();
        let bytes = match axum::body::to_bytes(body, 32 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => return ApiError::internal("读取响应失败").into_response(),
        };
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let _ = state
            .store
            .remember_idempotent(&scope, &key, &fingerprint, status.as_u16(), &value)
            .await;
        let response = Response::from_parts(parts, Body::from(bytes));
        return response;
    }
    let _ = state.store.forget_idempotent(&scope, &key).await;
    response
}

/// 幂等键作用域的取值：活跃项目编号。
///
/// 用请求头而不是路径推断：项目隔离对整条 `/api/v1` 一致，路径里不带项目。
/// 未带头时归默认项目，与 [`ActiveProject`] 的回落口径相同。
fn project_scope(parts: &axum::http::request::Parts) -> String {
    parts
        .headers
        .get(wire::PROJECT_ID)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::projects::DEFAULT_PROJECT_ID.to_string())
}

/// 未完成占位视为失效的时间点。
///
/// 占位后崩溃留下的行不该永久挡住同一个键：超过这个时长还没有结果，就允许
/// 新请求接管。时长按「一次写请求的合理上限」取值，不按业务执行时长——被接受的
/// 长任务由 `202` + `Location` 表达，不靠幂等键等待。
fn stale_cutoff(minutes: i64) -> String {
    time::OffsetDateTime::now_utc()
        .checked_sub(time::Duration::minutes(minutes))
        .and_then(|at| {
            at.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(now)
}

pub(crate) fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

pub(crate) fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new().to_string().to_lowercase())
}
