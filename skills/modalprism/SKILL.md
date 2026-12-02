---
name: modalprism
description: 查询 ModalPrism 已采集的内容与信源，发起内容投递并追踪投递记录与日志。当用户需要「看最近入库的内容」「按关键词检索」「读一篇内容」「列出信源」「把内容投给模型或接口」「查看失败原因」时使用。
---

# ModalPrism

这个 Skill 做三件事：查业务资源、发起内容投递、追踪投递结果。信源、模型、外部接口、通知渠道与设置的修改在控制台完成，不通过这个 Skill 改配置。

## 前置

collector 在运行（仓库根目录 `cargo run -p modalprism-collector`）。先确认：

```sh
node scripts/prism.mjs status
```

返回 `status` 与 `version` 才继续。

基址默认 `http://127.0.0.1:17880`，用 `--base http://host:port` 或 `MODALPRISM_BASE` 覆盖；控制台地址同样是有效入口，代理不改变响应。命令一览：`node scripts/prism.mjs help`。

先通过 `GET /api/v1/projects` 获取项目列表，使用响应 `items` 中的 `id`，而非项目名称。例如（使用自己的服务基址）：

```sh
curl http://127.0.0.1:17880/api/v1/projects
```

访问非默认项目时，在命令后加 `--project <projectId>`，也支持 `--project=<projectId>`。未知参数、缺失参数值和空白项目 ID 都会报错并退出，不会回落到默认项目。脚本会在请求中携带 `x-project-id`；省略该参数时不发送项目头，沿用服务端默认行为：

```sh
node scripts/prism.mjs content --project proj_example --query "agent memory"
node scripts/prism.mjs records --project proj_example --status failed
```

项目头只对服务端按项目划分的接口生效。目前 `logs` 和 `op`（Operation）是全局查询，不按项目区分；即使传入 `--project`，查询范围也不会缩小。追踪日志时使用 `--correlation`，读取 Operation 时使用具体的 operationId。

## 任务配方

### 看信源

```sh
node scripts/prism.mjs sources --limit 20
```

每项含 `id`、`name`、`enabled`、`endpoint`、`schedule`、`health`、`nextRunAt` 与 `etag`。健康只用于筛选，不替代任务详情。

### 查内容

```sh
node scripts/prism.mjs content --query "agent memory" --limit 10
node scripts/prism.mjs content --source hugging-face --status active
node scripts/prism.mjs content-item r_01ARZ3NDEKTSV4RRFFQ69G5FAV
```

列表只返回业务字段：`id`（即 RID）、`title`、`sourceId`、`status`、`tags`、`publishedAt`、`createdAt` 与 `etag`。正文、版本、血缘与关系在详情与独立子资源里。

### 投递内容

```sh
# 1. 看可选目标：模型、外部 API、通知渠道，键为 kind:id
node scripts/prism.mjs targets

# 2. 发起投递，随后轮询 Operation
node scripts/prism.mjs deliver r_01ARZ...,r_02BQC... --targets model:model/atomcode,endpoint:endpoint_...
node scripts/prism.mjs op op_...
```

投递按目标顺序逐条提交，单个目标失败不回滚已成功的其他目标；结果里每个目标都带状态、耗时与输出摘要。内容页与计划表单做的是同一件事，区别只在入口。

### 查投递记录

```sh
node scripts/prism.mjs records --limit 20
node scripts/prism.mjs records --type auto --status failed
```

记录区分手动与自动：自动投递由计划表单里的投递目标驱动，`trigger.ruleName` 指出是哪条规则。

### 查失败原因

```sh
node scripts/prism.mjs records --status failed
node scripts/prism.mjs logs --correlation op_... --level error
node scripts/prism.mjs logs --correlation run_... --limit 50
```

`requestId`、`operationId`、`taskId`、`runId`、`deliveryId` 可以互相追踪。

### 追踪一次加工与送达

对已保存原文重新识别（`POST /content/process`）后，凭下达时传入的 `callerTaskId` 可以查到这条数据的全程状态：

```sh
# 1. 下达加工（写请求带两个校验头），记下响应里的 operationId 与 Location
#    POST /api/v1/content/process
#    {"callerTaskId": "task-xxx", "sourceId": "...", "ingestUrl": "...",
#     "types": [{"type": "article", "schemaVersion": "1", "fields": [...]}]}

# 2. 用 Location 轮询执行状态：queued/running 为进行中，succeeded/failed 为结束
curl http://127.0.0.1:17880/api/v1/operations/op_...

# 3. 结束后看三段结论：
#    resultSummary.summary     —— 加工了几条、几条可送达（deliverable）
#    resultSummary.applied     —— 几条已作为新版本落库（旧快照保留）
#    resultSummary.delivery    —— 送达状态：accepted / failed / skipped
```

判读规则：`deliverable` 为 0 说明结果项没通过使用方的数据要求（缺哪个字段在待审原因里）；`applied` 为 0 说明没有可落库的结果；`delivery.status` 为 `skipped` 说明没配接收口，`failed` 则在 `failed[].reason` 里给原因。加工与送达都不会推进或回退采集位置，重新下达同一 `callerTaskId` 是安全的。

## 直接调 HTTP

脚本未覆盖的请求走公共 HTTP，前缀 `/api/v1`：`GET /system/status`、`GET /catalog/sources`、`GET /content/items`（含 `/{id}` 与 `/{id}/body`）、`GET /delivery/targets`、`POST /delivery/jobs`、`GET /delivery/records`、`GET|POST /delivery/rules`、`GET /delivery/channels`、`GET /operations/{id}`、`GET /observability/logs`。全部方法与参数见控制台「外部调用」页。

契约约定：写请求需要 `Idempotency-Key`（8 至 200 个字符）与 `X-Request-Id`，跨机再带 `Authorization: Bearer` 服务令牌；资源读取带 `ETag`；列表统一返回 `{"items":[],"nextCursor":null}`；错误统一返回 `{"error":{"code","message","fieldErrors","requestId","retryable"}}`；异步动作返回 `202` 与 Operation。

## 边界

- 不通过 API 改信源、模型、外部接口、通知渠道或设置；这些在控制台的对应页面完成。
- 不把 `seq` 当作稳定标识；用 `id`（RID）、`operationId`、`runId` 与 `deliveryId`。
- 投递会产生真实的对外请求（模型计费、接口调用、消息推送）；确认目标后再发起。
- 报告结果时给出 `id`、`sourceId` 与 requestId，便于在日志页追踪。
