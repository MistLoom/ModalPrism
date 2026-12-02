//! 采集进程的存储、配置、调度和监听装配。

mod api;
mod derive;
mod error;
pub mod events;
mod exclusive;
mod execute;
mod listen;
mod plans;
mod queue;
mod recover;
mod stage;
/// 工具面的单次采集：取数 → 识别 → 适配 → 落库/返回。
pub mod tools;
mod transport;

use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use config::{ConfigStore, LoadOptions};
use egress::TcpDial;
use planner::{Handler, Planner, Receipts};
use serde_json::Value;
use strata_client::{Options, Strata};
use strata_model::{
    ApplyOpts, ChangeSet, FacetKind, FacetRef, Locator, Producer, TaskReason, Timestamp, VersionSel,
};

pub use api::{
    CommitterStatus, ContentCounts, ContentFilter, ContentPurgeReport, EgressCheck, EgressStatus,
    QueueState, RoundOutcome, RunOutcome, StoragePaths, SweepReport, TaskRange, Upstream,
};
pub use error::{Error, invalid_input};
pub use exclusive::DataLock;
pub use listen::{serve_proxy, serve_push};
pub use plans::{
    GateReport, capacities, dry_run_migration_gate, flush_interval, snapshot_interval,
};
pub use transport::{EgressGw, policy_of};

use execute::{FetchState, FollowWork, NoSession};
use queue::{Hot, StrataQueue};
use stage::DiskStaging;
use transport::{HttpTransport, PaidBridge, PaidGw, SystemResolver};

/// 领域类型出口。能力层只依赖 `assembly`，不直接依赖数据层 crate。
pub mod domain {
    pub use planner::SourceStatus;
    pub use strata_client::{TaskFilter, TaskPage, TaskRow, TaskStats, known_reason, known_status};
    pub use strata_model::{
        AccessTask, ChangeSet, CommitResult, QueueName, Rid, TaskId, Timestamp, Track,
    };
}

/// 三个环回监听地址。
pub struct Binds {
    pub http: SocketAddr,
    pub proxy: SocketAddr,
    pub push: SocketAddr,
}

/// 拒绝非环回地址。不创建数据目录。
pub fn require_loopback(addr: SocketAddr) -> Result<(), Error> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(Error::new("监听地址不是环回地址"))
    }
}

pub struct Services {
    data_dir: PathBuf,
    config_dir: PathBuf,
    load_options: LoadOptions,
    config: Arc<ConfigStore>,
    strata: Arc<Strata>,
    planner: Planner<StrataQueue, Hot>,
    egress: Arc<EgressGw>,
    paid: Arc<PaidGw>,
    proxy: Mutex<String>,
    push: accessors_builtin::PushAccessor,
    browser_program: Mutex<PathBuf>,
    /// 结构化识别引擎（RawPrism）。组合根在 Host 就绪后注入；未注入表示能力缺失。
    prism: Mutex<Option<Arc<dyn adapters::Prism>>>,
    /// 作业事件出口（raw.ready / normalized.ready / job.failed / job.cancelled）。
    pub events: events::EventBus,
    /// 数据目录的独占写锁：同一份数据只允许由一个采集服务进程写入。
    /// 停机时显式交还写入权，随 Services 一起释放。
    data_lock: exclusive::DataLock,
}

impl Services {
    pub async fn open(data: &Path, config_dir: &Path, binds: Binds) -> Result<Arc<Self>, Error> {
        let load_options = LoadOptions::from_process();
        // 阶段 01（01-15）：同一份数据只允许由一个采集服务进程写入。顺序是
        // 「只读检查 → 存储位置校验 → 取得写入权 → 才允许写」：前两步不落任何文件，
        // 因此校验不过时不会留下数据目录；写入权拿到之后才做配置恢复与退役清理，
        // 避免两个进程在取锁之前就并发改数据目录。
        let inspection = recover::inspect(data, config_dir, &load_options)?;
        strata_client::check_storage(inspection.system(), data).map_err(Error::new)?;
        // 阶段 01（01-17）：HTTP 监听允许非环回地址以支持跨机部署；
        // 写接口的服务令牌由 API 层 service_token_guard 按监听地址强制。
        // 代理与推送端口仍要求环回，避免无意间对外暴露。
        require_loopback(binds.proxy)?;
        require_loopback(binds.push)?;
        // 到这里能判定的都判定完了，确实要写数据目录才取独占锁。拿不到说明已有
        // 进程在写，短命令应发到那个进程，而不是再拉起一份写出两套结果。
        let data_lock = exclusive::DataLock::acquire(data)?;
        let snapshot = recover::apply(inspection, data, config_dir, &load_options)?;
        let config = Arc::new(ConfigStore::open(config_dir, load_options.clone())?);
        let opening = policy_of(&snapshot.system);
        let strata = Arc::new(Strata::open(data, Options::from_system(&snapshot.system)?).await?);
        let planner = Planner::new(
            StrataQueue(Arc::clone(&strata)),
            Hot::new(Arc::clone(&strata), "planner"),
        );
        let egress = Arc::new(egress::Gateway::new(
            Hot::new(Arc::clone(&strata), "egress"),
            HttpTransport::new(Arc::clone(&config)),
            SystemResolver,
            TcpDial,
            opening.clone(),
        ));
        let proxy_setting = transport::proxy_setting(&snapshot.system);
        let upstream = egress::probe(&proxy_setting);
        tracing::info!(
            mode = proxy_setting.label(),
            upstream = upstream.as_ref().map(egress::ProxyRoute::display),
            "出站代理"
        );
        let paid = Arc::new(paid::Gateway::new(
            Hot::new(Arc::clone(&strata), "paid"),
            PaidBridge {
                egress: Arc::clone(&egress),
                fallback: opening,
            },
            transport::call_policy_from(&snapshot.system, &Value::Null),
        ));
        let browser = std::env::var("MODALPRISM_MOLI").unwrap_or_else(|_| "moli".into());
        Ok(Arc::new(Self {
            data_dir: normalize(data),
            config_dir: config_dir.to_path_buf(),
            load_options,
            config,
            strata,
            planner,
            egress,
            paid,
            proxy: Mutex::new(format!("http://{}", binds.proxy)),
            push: accessors_builtin::PushAccessor::new(),
            browser_program: Mutex::new(PathBuf::from(browser)),
            prism: Mutex::new(None),
            events: events::EventBus::new(),
            data_lock,
        }))
    }

    pub fn config(&self) -> Arc<ConfigStore> {
        Arc::clone(&self.config)
    }

    pub fn strata(&self) -> Arc<Strata> {
        Arc::clone(&self.strata)
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 配置目录：声明文件的唯一位置，由组合根交给领域 API。
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn set_proxy(&self, url: impl Into<String>) {
        *self.proxy.lock().expect("代理") = url.into();
    }

    /// 注入结构化识别引擎。只写一次：Host 就绪后由组合根接线。
    pub fn set_prism(&self, prism: Arc<dyn adapters::Prism>) {
        if let Ok(mut slot) = self.prism.lock() {
            *slot = Some(prism);
        }
    }

    /// 当前可用的识别引擎。未装载时为 None，调用方按基础检测降级。
    pub fn prism(&self) -> Option<Arc<dyn adapters::Prism>> {
        self.prism.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn proxy_url(&self) -> String {
        self.proxy.lock().expect("代理").clone()
    }

    /// 全局代理设置。每次读取当前配置代际，改配置即生效。
    pub fn proxy_setting(&self) -> egress::ProxySetting {
        transport::proxy_setting(&self.config.applied().system)
    }

    /// 探测当前代际下的上游代理，供启动日志与状态接口展示。
    pub fn upstream_proxy(&self) -> Option<egress::ProxyRoute> {
        egress::probe(&self.proxy_setting())
    }

    pub fn set_browser_program(&self, program: impl Into<PathBuf>) {
        *self.browser_program.lock().expect("浏览器") = program.into();
    }

    pub async fn shutdown(&self) -> Result<(), Error> {
        self.planner.shutdown(Timestamp::now()).await?;
        // 停机即交还写入权：同一进程重新拉起时不能被自己的锁挡住，
        // 其他进程也能在本次工作结束后接手这份数据。
        self.data_lock.release();
        Ok(())
    }

    /// 数据目录当前是否由本进程独占写入。
    pub fn holds_write_lock(&self) -> bool {
        self.data_lock.is_held()
    }

    pub(crate) fn fetch_state(&self, timeout: Duration) -> FetchState {
        FetchState {
            snapshot: self.config.applied(),
            egress: Arc::clone(&self.egress),
            paid: Arc::clone(&self.paid),
            staging_dir: self.data_dir.join("staging"),
            proxy: self.proxy_url(),
            browser: self.browser_program.lock().expect("浏览器").clone(),
            timeout,
            prism: self.prism.lock().ok().and_then(|slot| slot.clone()),
            events: self.events.clone(),
        }
    }

    pub(crate) fn access_context(&self) -> accessors::AccessContext {
        accessors::AccessContext {
            egress: self.egress.clone(),
            paid: self.paid.clone(),
            sessions: Arc::new(NoSession),
            staging: Arc::new(DiskStaging {
                dir: self.data_dir.join("staging"),
            }),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(crate) fn push(&self) -> &accessors_builtin::PushAccessor {
        &self.push
    }

    pub(crate) async fn commit_inbound(
        &self,
        source_id: &str,
        envelopes: &[strata_model::RawEnvelope],
    ) -> Result<(), Error> {
        let snapshot = self.config.applied();
        let module = snapshot
            .modules
            .get(source_id)
            .cloned()
            .ok_or_else(|| Error::new("config"))?;
        let state = self.fetch_state(Duration::from_secs(30));
        let ops = execute::inbound_ops(&state, source_id, &module, envelopes)
            .await
            .map_err(|error| Error::new(error.message))?;
        if ops.is_empty() {
            return Ok(());
        }
        self.strata
            .apply(
                ChangeSet {
                    producer: Producer {
                        module: "push".into(),
                        version: "1".into(),
                        config_generation: snapshot.generation,
                    },
                    idempotency_key: None,
                    ack: None,
                    ops,
                },
                ApplyOpts::default(),
            )
            .await?;
        self.strata.flush().await?;
        Ok(())
    }

    pub fn egress_gateway(&self) -> Arc<EgressGw> {
        Arc::clone(&self.egress)
    }
}

impl types::ReadCtx for Services {
    fn config(&self) -> &ConfigStore {
        self.config.as_ref()
    }

    fn strata(&self) -> &Strata {
        self.strata.as_ref()
    }

    fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    fn load_options(&self) -> &LoadOptions {
        &self.load_options
    }
}

struct TaskHandler {
    state: FetchState,
    strata: Arc<Strata>,
}

#[async_trait]
impl Handler for TaskHandler {
    async fn execute(
        &self,
        task: &strata_model::AccessTask,
        cursor: Option<Value>,
    ) -> Result<planner::TaskSuccess, planner::Classified> {
        let resource = if task.reason == TaskReason::Follow {
            let key = match &task.locator {
                Locator::Url { url } => format!("url:{url}"),
                _ => String::new(),
            };
            if key.is_empty() {
                None
            } else {
                self.strata.resolve(&key).await.ok().flatten()
            }
        } else {
            None
        };
        let fetched = match execute::fetch(&self.state, task, cursor, resource).await {
            Ok(fetched) => fetched,
            Err(error) => {
                // 事件作业语义：失败与取消同样对外可见（job.failed / job.cancelled）。
                emit_job_error(&self.state.events, task, &error);
                return Err(error);
            }
        };
        let mut success = fetched.success;
        success.follows = open_follows(&self.strata, fetched.follows, fetched.max_fetches).await;
        Ok(success)
    }

    /// 批式执行：每页信封适配后立即经 runner 提交（apply + 游标），不整任务攒批。
    /// 失败语义与 `execute` 一致：错误映射为作业事件，已提交批不回滚。
    async fn execute_batched(
        &self,
        task: &strata_model::AccessTask,
        cursor: Option<Value>,
        sink: &(dyn planner::BatchCommit + Send + Sync),
    ) -> Result<planner::TaskSuccess, planner::Classified> {
        let resource = if task.reason == TaskReason::Follow {
            let key = match &task.locator {
                Locator::Url { url } => format!("url:{url}"),
                _ => String::new(),
            };
            if key.is_empty() {
                None
            } else {
                self.strata.resolve(&key).await.ok().flatten()
            }
        } else {
            None
        };
        let outcome = execute::fetch_batched(&self.state, task, cursor, resource, sink).await;
        match outcome {
            Ok(fetched) => {
                let mut success = fetched.success;
                success.follows =
                    open_follows(&self.strata, fetched.follows, fetched.max_fetches).await;
                Ok(success)
            }
            Err(error) => {
                emit_job_error(&self.state.events, task, &error);
                Err(error)
            }
        }
    }
}

/// 把执行错误映射成作业事件：取消/超时 → `job.cancelled`，其余 → `job.failed`。
/// 只对浏览器取数与详情跟页等经 planner 租约执行的任务生效；once 不经此路径。
pub fn emit_job_error(
    events: &events::EventBus,
    task: &strata_model::AccessTask,
    error: &planner::Classified,
) {
    match error.class {
        // 截止时间（limits.timeout）到期或访问器报告取消时按取消结算。
        strata_model::ErrorClass::Transient
            if error.message.contains("timeout") || error.message.contains("cancel") =>
        {
            events.job_cancelled(task, &error.message)
        }
        _ => events.job_failed(
            task,
            match error.class {
                strata_model::ErrorClass::Transient => "transient",
                strata_model::ErrorClass::Permanent => "permanent",
                strata_model::ErrorClass::Config => "config",
                strata_model::ErrorClass::Budget => "budget",
            },
            &error.message,
        ),
    }
}

async fn open_follows(
    strata: &Strata,
    works: Vec<FollowWork>,
    max_fetches: usize,
) -> Vec<strata_model::AccessTask> {
    let mut out = Vec::new();
    for work in works {
        if out.len() >= max_fetches {
            break;
        }
        if let Some(rid) = strata.resolve(&work.identity).await.ok().flatten() {
            let reference = FacetRef::new(
                rid,
                FacetKind::Struct,
                Some("page".into()),
                VersionSel::Latest,
            );
            if let Ok(reference) = reference {
                if let Ok(Some(facet)) = strata.get(&reference, true).await {
                    if needs_met(facet.value.as_ref(), &work.needs) {
                        continue;
                    }
                }
            }
        }
        out.push(work.task);
    }
    out
}

fn needs_met(value: Option<&Value>, needs: &[String]) -> bool {
    let Some(value) = value else {
        return false;
    };
    needs.iter().all(|need| {
        value.get(need).is_some_and(|item| match item {
            Value::String(text) => !text.is_empty(),
            Value::Null => false,
            _ => true,
        })
    })
}

struct PaidReceipts {
    paid: Arc<PaidGw>,
}

#[async_trait]
impl Receipts for PaidReceipts {
    async fn complete(&self, receipt_id: &str) -> Result<(), planner::PlannerError> {
        self.paid
            .complete(receipt_id)
            .await
            .map_err(|error| planner::PlannerError::with_source(error.message.clone(), error))
    }
}

fn normalize(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}
