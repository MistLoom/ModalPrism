import { useCallback, useEffect, useState } from "react";

import { IconPlus, IconRefresh, IconTrash } from "../components/icons";
import { SortHeader, sortRows, useSort } from "../components/Table";
import { Card, Empty, Field, Loading, Modal, Problem, StatusBadge, Tabs, useUi } from "../components/ui";
import {
  createSubscription,
  deleteSubscription,
  disableSubscription,
  enableSubscription,
  inferSubscriptionSchema,
  listModels,
  listPlans,
  listSources,
  listStrategies,
  listSubscriptionRecords,
  listSubscriptions,
  updateSubscription,
} from "../lib/api";
import { relative, stamp } from "../lib/format";
import { useRoute } from "../lib/router";
import type { Subscription, SubscriptionRecord } from "../lib/types";

type Tab = "list" | "records";

const TARGET_KINDS: { kind: string; label: string }[] = [
  { kind: "sources", label: "信源" },
  { kind: "strategy", label: "策略" },
  { kind: "plan", label: "计划" },
];

const FORMAT_KINDS = ["json", "yaml", "csv", "md", "text"];
const CHANNEL_KINDS: { kind: string; label: string }[] = [
  { kind: "webhook", label: "Webhook" },
  { kind: "http-api", label: "HTTP API" },
  { kind: "file", label: "文件写出" },
  { kind: "cli", label: "CLI 命令" },
];

// 字段类型：引擎侧与控制台共用同一组词表。
const FIELD_TYPES: { value: string; label: string }[] = [
  { value: "string", label: "文本" },
  { value: "number", label: "数字" },
  { value: "boolean", label: "布尔" },
  { value: "date", label: "日期" },
  { value: "url", label: "链接" },
  { value: "array", label: "列表" },
  { value: "object", label: "对象" },
  { value: "enum", label: "枚举" },
];


// ---------------------------------------------------------------------
// 可视化字段编辑器的数据模型（不含 JSON 文本输入）。
// ---------------------------------------------------------------------
interface FieldDraft {
  name: string;
  description: string;
  required: boolean;
  types: string[];
  enumText: string;
  itemTypes: string[];
  itemProps: FieldDraft[];
  props: FieldDraft[];
}

function emptyField(): FieldDraft {
  return { name: "", description: "", required: true, types: ["string"], enumText: "", itemTypes: ["string"], itemProps: [], props: [] };
}

interface SchemaDraft {
  name: string;
  description: string;
  fields: FieldDraft[];
}


function emptySchemaWithName(name: string): SchemaDraft {
  return { name, description: "", fields: [emptyField()] };
}

// 引擎字段声明 → 编辑器草稿
function payloadToDraftField(raw: Record<string, unknown>): FieldDraft {
  const types = Array.isArray(raw.types) ? (raw.types as string[]) : ["string"];
  const items = (raw.items ?? {}) as Record<string, unknown>;
  return {
    name: String(raw.name ?? ""),
    description: String(raw.description ?? ""),
    required: Boolean(raw.required),
    types,
    enumText: Array.isArray(raw.enum) ? (raw.enum as unknown[]).join(", ") : "",
    itemTypes: Array.isArray(items.types) ? (items.types as string[]) : ["string"],
    itemProps: Array.isArray(items.properties) ? (items.properties as Record<string, unknown>[]).map(payloadToDraftField) : [],
    props: Array.isArray(raw.properties) ? (raw.properties as Record<string, unknown>[]).map(payloadToDraftField) : [],
  };
}

// 编辑器草稿 → 引擎字段声明
function draftFieldToPayload(fd: FieldDraft): Record<string, unknown> {
  const out: Record<string, unknown> = {
    name: fd.name.trim(),
    description: fd.description,
    required: fd.required,
    types: fd.types,
  };
  if (fd.types.includes("enum")) {
    out.enum = fd.enumText.split(/[,，]/).map((value) => value.trim()).filter(Boolean);
  }
  if (fd.types.includes("array")) {
    const items: Record<string, unknown> = { types: fd.itemTypes.length ? fd.itemTypes : ["string"] };
    if (fd.itemProps.length) items.properties = fd.itemProps.map(draftFieldToPayload);
    out.items = items;
  }
  if (fd.types.includes("object")) {
    out.properties = fd.props.map(draftFieldToPayload);
  }
  return out;
}

// 编辑器草稿 → 投递通道声明
function buildChannelPayload(channel: ChannelDraft): Record<string, unknown> {
  const built: Record<string, unknown> = { kind: channel.kind };
  if (channel.kind === "webhook" || channel.kind === "http-api") {
    built.url = channel.url;
    if (channel.tokenRef) built.tokenRef = channel.tokenRef;
  }
  if (channel.kind === "file") built.path = channel.path;
  if (channel.kind === "cli") built.command = channel.command.split(/\s+/).filter(Boolean);
  return built;
}

// ---------------------------------------------------------------------
// 页面
// ---------------------------------------------------------------------
export function SubscriptionsPage() {
  const { params } = useRoute();
  const { notify } = useUi();
  const [tab, setTab] = useState<Tab>((params.get("tab") as Tab) || "list");
  const [items, setItems] = useState<Subscription[]>([]);
  const [records, setRecords] = useState<SubscriptionRecord[]>([]);
  const [error, setError] = useState<unknown>(null);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState<string | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [editing, setEditing] = useState<Subscription | "new" | null>(null);
  const [subDetail, setSubDetail] = useState<Subscription | null>(null);
  const [recordDetail, setRecordDetail] = useState<SubscriptionRecord | null>(null);
  const { sort, toggle } = useSort({ key: "createdAt", direction: "desc" });

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const [subs, recordPage] = await Promise.all([
        listSubscriptions({ limit: 100 }),
        listSubscriptionRecords({ limit: 50 }),
      ]);
      setItems(subs.items);
      setRecords(recordPage.items);
      setSelected(new Set());
      setError(null);
    } catch (problem) {
      setError(problem);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  async function act(label: string, action: () => Promise<unknown>) {
    setBusy(label);
    try {
      await action();
      notify("ok", `${label}：完成`);
      await load();
    } catch (problem) {
      notify("bad", `${label}：失败`, problem instanceof Error ? problem.message : undefined);
    } finally {
      setBusy(null);
    }
  }

  function toggleSelected(id: string) {
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function toggleAll() {
    setSelected((current) => (current.size === rows.length ? new Set() : new Set(rows.map((row) => row.id))));
  }

  async function batch(label: string, action: (id: string) => Promise<unknown>) {
    for (const id of [...selected]) {
      try {
        await action(id);
      } catch (problem) {
        notify("bad", `${label} ${id}：失败`, problem instanceof Error ? problem.message : undefined);
      }
    }
    notify("ok", `${label}：完成`);
    await load();
  }

  const rows = sortRows(items, sort, (row, key) => {
    if (key === "createdAt") return row.createdAt;
    if (key === "name") return row.name;
    if (key === "enabled") return String(row.enabled);
    return "";
  });

  return (
    <div className="page">
      <header className="page-head">
        <div className="page-head-text">
          <div className="kicker">subscriptions · 数据订阅</div>
          <h1 className="page-title">数据订阅</h1>
          <p className="page-lede">
            声明所需数据结构（字段含说明、必填与类型，支持嵌套），按策略、计划或手动勾选的信源订阅；
            引擎增量识别抽取后按期望格式投递到目标端点。
          </p>
        </div>
        <div className="page-actions">
          <button type="button" className="btn" onClick={() => void load()} disabled={loading}>
            <IconRefresh size={14} /> 刷新
          </button>
          <button type="button" className="btn btn-primary" onClick={() => setEditing("new")}>
            <IconPlus size={14} /> 新建订阅
          </button>
        </div>
      </header>

      {error ? <Problem error={error} onRetry={() => void load()} /> : null}

      <Tabs
        value={tab}
        onChange={(value) => setTab(value as Tab)}
        items={[
          { id: "list" as Tab, label: "订阅", count: items.length },
          { id: "records" as Tab, label: "处理记录", count: records.length },
        ]}
      />

      {loading ? (
        <div className="card">
          <div className="card-body">
            <Loading lines={4} />
          </div>
        </div>
      ) : tab === "list" ? (
        rows.length === 0 ? (
          <Empty title="还没有订阅" text="新建一个订阅，声明所需的数据结构后即可开始接收结构化投递。" />
        ) : (
          <Card>
            {selected.size > 0 ? (
              <div className="card-body row-actions" style={{ gap: 8, padding: 8 }}>
                <span className="muted">已选 {selected.size} 个：</span>
                <button
                  type="button"
                  className="btn btn-sm"
                  onClick={() => {
                    setSelected(new Set());
                    void batch("批量启用", (id) => enableSubscription(id));
                  }}
                >
                  批量启用
                </button>
                <button
                  type="button"
                  className="btn btn-sm"
                  onClick={() => {
                    setSelected(new Set());
                    void batch("批量停用", (id) => disableSubscription(id));
                  }}
                >
                  批量停用
                </button>
                <button
                  type="button"
                  className="btn btn-sm btn-danger"
                  onClick={() => {
                    if (!window.confirm(`删除选中的 ${selected.size} 个订阅？`)) return;
                    setSelected(new Set());
                    void batch("批量删除", (id) => deleteSubscription(id));
                  }}
                >
                  批量删除
                </button>
              </div>
            ) : null}
            <table className="table">
              <thead>
                <tr>
                  <th style={{ width: 32 }}>
                    <input type="checkbox" checked={selected.size === rows.length && rows.length > 0} onChange={toggleAll} />
                  </th>
                  <SortHeader label="名称" sortKey="name" sort={sort} onSort={toggle} />
                  <th>目标</th>
                  <th>结构 / 格式</th>
                  <SortHeader label="状态" sortKey="enabled" sort={sort} onSort={toggle} />
                  <SortHeader label="创建时间" sortKey="createdAt" sort={sort} onSort={toggle} />
                  <th />
                </tr>
              </thead>
              <tbody>
                {rows.map((row) => (
                  <tr key={row.id}>
                    <td>
                      <input type="checkbox" checked={selected.has(row.id)} onChange={() => toggleSelected(row.id)} />
                    </td>
                    <td>
                      <div className="stack-1">
                        <a
                          href="#"
                          onClick={(event) => {
                            event.preventDefault();
                            setSubDetail(row);
                          }}
                        >
                          <strong>{row.name}</strong>
                        </a>
                        {row.description ? <span className="muted">{row.description}</span> : null}
                      </div>
                    </td>
                    <td>
                      <span className="badge">
                        {TARGET_KINDS.find((item) => item.kind === row.target.kind)?.label ?? row.target.kind} · {row.target.ids.length}
                      </span>
                    </td>
                    <td>
                      <div className="stack-1">
                        <span className="muted">{row.schemas.map((schema) => schema.name).join("、")}</span>
                        <span className="badge">{row.delivery.format}</span>
                      </div>
                    </td>
                    <td>
                      <StatusBadge status={row.enabled ? "succeeded" : "cancelled"} />
                    </td>
                    <td title={stamp(row.createdAt)}>{relative(row.createdAt)}</td>
                    <td>
                      <div className="row-actions">
                        <button
                          type="button"
                          className="btn btn-sm"
                          disabled={busy === row.id}
                          onClick={() =>
                            void act(
                              row.enabled ? "停用" : "启用",
                              () => (row.enabled ? disableSubscription(row.id) : enableSubscription(row.id)),
                            )
                          }
                        >
                          {row.enabled ? "停用" : "启用"}
                        </button>
                        <button type="button" className="btn btn-sm" onClick={() => setEditing(row)}>
                          编辑
                        </button>
                        <button
                          type="button"
                          className="btn btn-sm btn-danger"
                          disabled={busy === row.id}
                          onClick={() => {
                            if (window.confirm(`删除订阅「${row.name}」？`)) {
                              void act("删除", () => deleteSubscription(row.id));
                            }
                          }}
                        >
                          <IconTrash size={13} />
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </Card>
        )
      ) : records.length === 0 ? (
        <Empty title="暂无处理记录" />
      ) : (
        <Card>
          <table className="table">
            <thead>
              <tr>
                <th>订阅</th>
                <th>状态</th>
                <th>处理 / 成功</th>
                <th>时间</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {records.map((record) => (
                <tr key={record.id}>
                  <td>{record.subscriptionName ?? record.subscriptionId}</td>
                  <td>
                    <StatusBadge status={record.status} />
                  </td>
                  <td>
                    {record.processed} / {record.succeeded}
                  </td>
                  <td title={stamp(record.createdAt)}>{relative(record.createdAt)}</td>
                  <td>
                    <button type="button" className="btn btn-sm" onClick={() => setRecordDetail(record)}>
                      详情
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}

      {editing ? (
        <SubscriptionModal
          existing={editing === "new" ? null : editing}
          onClose={() => setEditing(null)}
          onSaved={() => {
            setEditing(null);
            void load();
          }}
        />
      ) : null}

      {subDetail ? (
        <Modal title={`订阅详情：${subDetail.name}`} onClose={() => setSubDetail(null)} wide>
          <SubscriptionDetailBody sub={subDetail} />
        </Modal>
      ) : null}

      {recordDetail ? (
        <Modal title={`处理记录：${recordDetail.createdAt}`} onClose={() => setRecordDetail(null)} wide>
          <RecordDetailBody record={recordDetail} />
        </Modal>
      ) : null}
    </div>
  );
}

// ---------------------------------------------------------------------
// 详情视图（与站点字段风格一致）
// ---------------------------------------------------------------------
function SubscriptionDetailBody({ sub }: { sub: Subscription }) {
  return (
    <div className="stack" style={{ gap: 12 }}>
      <Field label="说明">
        <div>{sub.description || <span className="muted">（无）</span>}</div>
      </Field>
      <Field label="目标">
        <div>
          {TARGET_KINDS.find((item) => item.kind === sub.target.kind)?.label ?? sub.target.kind}：
          {sub.target.ids.map((id) => (
            <span key={id} className="badge" style={{ marginRight: 4 }}>
              {id}
            </span>
          ))}
        </div>
      </Field>
      <Field label="抽取模型">
        <div>{sub.pipeline?.extract?.modelId || <span className="muted">（未配置：走 struct 透传 + 校验）</span>}</div>
      </Field>
      {sub.schemas.map((schema) => (
        <Field key={schema.name} label={`结构：${schema.name}`}>
          <FieldTreeView fields={schema.fields} />
        </Field>
      ))}
      <Field label="投递">
        <div>
          {sub.delivery.format} → {sub.delivery.channels.map((channel) => channel.kind).join("、")}
        </div>
      </Field>
      <Field label="最近运行">
        <div>{sub.lastRunAt || <span className="muted">（未运行）</span>}</div>
      </Field>
    </div>
  );
}

/// 递归渲染字段树：名称 + 类型标签 + 说明；嵌套对象/列表缩进展示。
function FieldTreeView({
  fields,
  depth = 0,
}: {
  fields: { name: string; description?: string; required?: boolean; types?: string[]; properties?: unknown[]; items?: unknown }[];
  depth?: number;
}) {
  if (depth > 4) return null;
  return (
    <div
      className="stack"
      style={{ gap: 4, paddingLeft: depth * 16, borderLeft: depth ? "2px solid var(--border, #ddd)" : undefined }}
    >
      {fields.map((field) => (
        <div key={field.name} className="stack-1">
          <span>
            <span className="mono">{field.name}</span>
            {(field.types ?? []).length ? <span className="badge">{(field.types ?? []).join(" | ")}</span> : null}
            {field.required ? <span className="badge">必填</span> : <span className="badge neutral">可选</span>}
            {field.description ? <span className="muted"> {field.description}</span> : null}
          </span>
          {(field.properties ?? []).length ? <FieldTreeView fields={field.properties as never} depth={depth + 1} /> : null}
          {field.items ? <FieldTreeView fields={(field.items as { properties?: never[] }).properties ?? []} depth={depth + 1} /> : null}
        </div>
      ))}
    </div>
  );
}

function DataRows({ data }: { data: Record<string, unknown> }) {
  return (
    <div className="stack" style={{ gap: 4 }}>
      {Object.entries(data).map(([key, value]) => (
        <div key={key} className="stack-1">
          <span className="mono">{key}</span>
          <span>{typeof value === "object" && value !== null ? JSON.stringify(value) : String(value)}</span>
        </div>
      ))}
    </div>
  );
}

function RecordDetailBody({ record }: { record: SubscriptionRecord }) {
  return (
    <div className="stack" style={{ gap: 12 }}>
      <Field label="订阅">
        <div>{record.subscriptionName ?? record.subscriptionId}</div>
      </Field>
      <Field label="状态">
        <StatusBadge status={record.status} />
      </Field>
      {record.results.map((result) => (
        <div key={result.contentId} className="card">
          <div className="card-body">
            <div className="stack-1">
              <strong>{result.contentId}</strong>
              <StatusBadge status={result.status} />
              {result.detail ? <div className="muted">{result.detail}</div> : null}
              {(result.records ?? []).map((extracted, index) => (
                <div key={index} className="card">
                  <div className="card-body">
                    <div className="stack-1">
                      <span className="badge">{extracted.schema}</span>
                      <StatusBadge status={extracted.status} />
                    </div>
                    {Object.keys(extracted.data ?? {}).length ? <DataRows data={extracted.data} /> : null}
                    {(extracted.errors ?? []).length > 0 ? (
                      <div className="muted">{extracted.errors.join("；")}</div>
                    ) : null}
                  </div>
                </div>
              ))}
            </div>
          </div>
        </div>
      ))}
    </div>
  );
}

// ---------------------------------------------------------------------
// 新建/编辑弹窗：可视化结构编辑器（多结构卡片 + 嵌套字段），无 JSON 文本输入。
// ---------------------------------------------------------------------
interface ChannelDraft {
  kind: string;
  url: string;
  tokenRef: string;
  path: string;
  command: string;
}

function emptyChannel(): ChannelDraft {
  return { kind: "webhook", url: "", tokenRef: "", path: "", command: "" };
}

function SubscriptionModal({
  existing,
  onClose,
  onSaved,
}: {
  existing: Subscription | null;
  onClose: () => void;
  onSaved: () => void;
}) {
  const { notify } = useUi();
  const [name, setName] = useState(existing?.name ?? "");
  const [description, setDescription] = useState(existing?.description ?? "");
  const [targetKind, setTargetKind] = useState<string>(existing?.target.kind ?? "sources");
  const [targetIds, setTargetIds] = useState<Set<string>>(new Set(existing?.target.ids ?? []));
  const [modelId, setModelId] = useState(existing?.pipeline?.extract?.modelId ?? "");
  const [schemas, setSchemas] = useState<SchemaDraft[]>(
    existing
      ? existing.schemas.map((schema) => ({
          name: schema.name,
          description: schema.description,
          fields: schema.fields.map((field) => payloadToDraftField(field as unknown as Record<string, unknown>)),
        }))
      : [emptySchemaWithName("record")],
  );
  const [format, setFormat] = useState(existing?.delivery.format ?? "json");
  const [channels, setChannels] = useState<ChannelDraft[]>(
    existing?.delivery.channels.map((channel) => ({
      kind: channel.kind,
      url: channel.url ?? "",
      tokenRef: channel.tokenRef ?? "",
      path: channel.path ?? "",
      command: (channel.command ?? []).join(" "),
    })) ?? [emptyChannel()],
  );
  const [sources, setSources] = useState<{ id: string; name?: string }[]>([]);
  const [strategies, setStrategies] = useState<{ id: string; name?: string }[]>([]);
  const [plans, setPlans] = useState<{ id: string; name?: string }[]>([]);
  const [models, setModels] = useState<{ id: string; name?: string }[]>([]);
  const [sampleOpen, setSampleOpen] = useState(false);
  const [sampleText, setSampleText] = useState("");
  const [busy, setBusy] = useState<string | null>(null);

  useEffect(() => {
    void (async () => {
      const [sourcePage, strategyPage, planPage, modelPage] = await Promise.allSettled([
        listSources({ limit: 200 }),
        listStrategies(),
        listPlans({ limit: 200 }),
        listModels(),
      ]);
      if (sourcePage.status === "fulfilled")
        setSources(sourcePage.value.items.map((item) => ({ id: item.id, name: item.name ?? undefined })));
      if (strategyPage.status === "fulfilled")
        setStrategies(strategyPage.value.items.map((item) => ({ id: item.id, name: item.name ?? undefined })));
      if (planPage.status === "fulfilled")
        setPlans(planPage.value.items.map((item) => ({ id: item.id, name: item.name })));
      if (modelPage.status === "fulfilled")
        setModels(modelPage.value.items.map((item) => ({ id: item.id, name: item.name ?? item.id })));
    })();
  }, []);

  function targetOptions(): { id: string; name?: string }[] {
    if (targetKind === "sources") return sources;
    if (targetKind === "strategy") return strategies;
    return plans;
  }

  function toggleTargetId(id: string) {
    setTargetIds((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function updateSchema(index: number, mutate: (schema: SchemaDraft) => SchemaDraft) {
    setSchemas((current) => current.map((schema, position) => (position === index ? mutate(schema) : schema)));
  }

  function applyInfer(index: number) {
    try {
      const parsed = JSON.parse(sampleText);
      setBusy("infer");
      void inferSubscriptionSchema(parsed, schemas[index]?.name || "record")
        .then((result) => {
          updateSchema(index, (schema) => ({
            ...schema,
            name: schema.name || result.schema.name,
            fields: result.schema.fields.map((field) => payloadToDraftField(field as unknown as Record<string, unknown>)),
          }));
          notify("ok", "样本识别完成，已自动填充字段表单");
        })
        .catch((problem) => {
          notify("bad", "样本识别失败", problem instanceof Error ? problem.message : undefined);
        })
        .finally(() => setBusy(null));
    } catch (parseError) {
      notify("bad", "样本不是合法 JSON", parseError instanceof Error ? parseError.message : undefined);
    }
  }

  function submit() {
    if (!name.trim()) {
      notify("bad", "名称不能为空");
      return;
    }
    const badSchema = schemas.find((schema) => !schema.name.trim());
    if (badSchema) {
      notify("bad", "存在未命名的数据结构");
      return;
    }
    const payload = {
      name,
      description,
      target: { kind: targetKind, ids: [...targetIds] },
      schemas: schemas.map((schema) => ({
        name: schema.name.trim(),
        description: schema.description,
        fields: schema.fields.map(draftFieldToPayload),
      })),
      pipeline: modelId ? { extract: { modelId } } : {},
      delivery: { format, channels: channels.map(buildChannelPayload) },
    };
    setBusy("submit");
    void (existing ? updateSubscription(existing.id, payload) : createSubscription(payload))
      .then(() => {
        notify("ok", existing ? "保存订阅：完成" : "新建订阅：完成");
        onSaved();
      })
      .catch((problem) => {
        notify("bad", "保存订阅：失败", problem instanceof Error ? problem.message : undefined);
      })
      .finally(() => setBusy(null));
  }

  return (
    <Modal title={existing ? `编辑订阅：${existing.name}` : "新建数据订阅"} onClose={onClose} wide>
      <div className="stack" style={{ gap: 12 }}>
        <div className="grid-2">
          <Field label="名称">
            <input className="input" value={name} onChange={(event) => setName(event.target.value)} placeholder="AI 论文记录" />
          </Field>
          <Field label="说明">
            <input className="input" value={description} onChange={(event) => setDescription(event.target.value)} placeholder="用途一句话说明" />
          </Field>
        </div>
        <Field label="订阅目标（勾选；周期策略至少一个）">
          <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
            {TARGET_KINDS.map((item) => (
              <label key={item.kind} className="switch">
                <input
                  type="radio"
                  name="sub-target-kind"
                  checked={targetKind === item.kind}
                  onChange={() => setTargetKind(item.kind)}
                />
                <span>{item.label}</span>
              </label>
            ))}
          </div>
          <div className="stack" style={{ gap: 4, maxHeight: 160, overflow: "auto", marginTop: 6 }}>
            {targetOptions().map((option) => (
              <label key={option.id} className="row" style={{ gap: 6 }}>
                <input type="checkbox" checked={targetIds.has(option.id)} onChange={() => toggleTargetId(option.id)} />
                <span>{option.name ?? option.id}</span>
                <span className="badge neutral">{option.id}</span>
              </label>
            ))}
            {targetOptions().length === 0 ? <span className="small muted">暂无可选目标。</span> : null}
          </div>
        </Field>
        <Field label="抽取模型（留空 = struct 透传 + 校验）">
          <select className="input" value={modelId} onChange={(event) => setModelId(event.target.value)}>
            <option value="">（不使用 AI 抽取）</option>
            {models.map((model) => (
              <option key={model.id} value={model.id}>
                {model.name ?? model.id}
              </option>
            ))}
          </select>
        </Field>
        <Field label="数据结构（每个结构一张卡片；字段类型可多选，支持嵌套）">
          <div className="stack" style={{ gap: 10 }}>
            {schemas.map((schema, index) => (
              <div key={index} className="card">
                <div className="card-body stack" style={{ gap: 8 }}>
                  <div className="grid-2">
                    <Field label="结构名">
                      <input
                        className="input"
                        value={schema.name}
                        onChange={(event) => updateSchema(index, (schema) => ({ ...schema, name: event.target.value }))}
                        placeholder="如 person / conclusion"
                      />
                    </Field>
                    <Field label="结构说明">
                      <input
                        className="input"
                        value={schema.description}
                        onChange={(event) => updateSchema(index, (schema) => ({ ...schema, description: event.target.value }))}
                      />
                    </Field>
                  </div>
                  <SchemaTreeEditor
                    fields={schema.fields}
                    onChange={(fields) => updateSchema(index, (schema) => ({ ...schema, fields }))}
                  />
                  {schemas.length > 1 ? (
                    <button
                      type="button"
                      className="btn btn-sm btn-danger"
                      onClick={() => setSchemas((current) => current.filter((_, position) => position !== index))}
                    >
                      <IconTrash size={12} /> 移除结构
                    </button>
                  ) : null}
                </div>
              </div>
            ))}
            <button type="button" className="btn" onClick={() => setSchemas((current) => [...current, emptySchemaWithName("record")])}>
              <IconPlus size={12} /> 添加数据结构
            </button>
          </div>
        </Field>
        <Field label="样本自动填充（辅助：偶尔使用，粘贴一条数据样本自动填充第一个结构的表单）">
          <div className="stack" style={{ gap: 6 }}>
            <button type="button" className="btn btn-sm" onClick={() => setSampleOpen((open) => !open)}>
              {sampleOpen ? "收起样本输入" : "使用样本填充…"}
            </button>
            {sampleOpen ? (
              <div className="stack" style={{ gap: 6 }}>
                <textarea
                  className="mono"
                  rows={4}
                  value={sampleText}
                  onChange={(event) => setSampleText(event.target.value)}
                  placeholder='{"title": "...", "people": [{"name": "...", "bio": "..."}]}'
                />
                <button type="button" className="btn btn-sm" onClick={() => applyInfer(0)} disabled={!sampleText.trim()}>
                  识别并填充第一个结构
                </button>
              </div>
            ) : null}
          </div>
        </Field>
        <div className="grid-2">
          <Field label="投递格式">
            <select className="input" value={format} onChange={(event) => setFormat(event.target.value)}>
              {FORMAT_KINDS.map((value) => (
                <option key={value} value={value}>
                  {value}
                </option>
              ))}
            </select>
          </Field>
        </div>
        <Field label="投递通道（可添加多个）">
          <div className="stack" style={{ gap: 8 }}>
            {channels.map((channel, index) => (
              <div key={index} className="stack" style={{ gap: 6, padding: 8, border: "1px solid var(--border, #ddd)" }}>
                <div className="row" style={{ gap: 8, flexWrap: "wrap" }}>
                  <select
                    className="input"
                    style={{ maxWidth: 160 }}
                    value={channel.kind}
                    onChange={(event) =>
                      setChannels((current) => current.map((item, position) => (position === index ? { ...item, kind: event.target.value } : item)))
                    }
                  >
                    {CHANNEL_KINDS.map((item) => (
                      <option key={item.kind} value={item.kind}>
                        {item.label}
                      </option>
                    ))}
                  </select>
                  {channels.length > 1 ? (
                    <button
                      type="button"
                      className="btn btn-sm btn-danger"
                      onClick={() => setChannels((current) => current.filter((_, position) => position !== index))}
                    >
                      <IconTrash size={12} />
                    </button>
                  ) : null}
                </div>
                {channel.kind === "webhook" || channel.kind === "http-api" ? (
                  <div className="grid-2">
                    <Field label="端点 URL">
                      <input
                        className="input"
                        value={channel.url}
                        onChange={(event) =>
                          setChannels((current) => current.map((item, position) => (position === index ? { ...item, url: event.target.value } : item)))
                        }
                      />
                    </Field>
                    <Field label="令牌环境变量（可选）">
                      <input
                        className="input"
                        value={channel.tokenRef}
                        onChange={(event) =>
                          setChannels((current) => current.map((item, position) => (position === index ? { ...item, tokenRef: event.target.value } : item)))
                        }
                      />
                    </Field>
                  </div>
                ) : null}
                {channel.kind === "file" ? (
                  <Field label="输出目录">
                    <input
                      className="input"
                      value={channel.path}
                      onChange={(event) =>
                        setChannels((current) => current.map((item, position) => (position === index ? { ...item, path: event.target.value } : item)))
                      }
                    />
                  </Field>
                ) : null}
                {channel.kind === "cli" ? (
                  <Field label="命令（空格分隔）">
                    <input
                      className="input"
                      value={channel.command}
                      onChange={(event) =>
                        setChannels((current) => current.map((item, position) => (position === index ? { ...item, command: event.target.value } : item)))
                      }
                    />
                  </Field>
                ) : null}
              </div>
            ))}
            <button
              type="button"
              className="btn btn-sm"
              onClick={() => setChannels((current) => [...current, emptyChannel()])}
            >
              <IconPlus size={12} /> 添加通道
            </button>
          </div>
        </Field>
      </div>
      <div className="modal-actions">
        <button type="button" className="btn" onClick={onClose}>
          取消
        </button>
        <button type="button" className="btn btn-primary" onClick={submit} disabled={busy === "submit"}>
          {existing ? "保存修改" : "创建订阅"}
        </button>
      </div>
    </Modal>
  );
}

// ---------------------------------------------------------------------
// 树状结构编辑器：左侧字段树（点击选中定位），右侧所选字段的详细表单。
// 嵌套通过树的层级表达，避免层层内嵌表单导致的混乱。
// ---------------------------------------------------------------------
const TYPE_LABEL: Record<string, string> = Object.fromEntries(FIELD_TYPES.map((item) => [item.value, item.label]));

type PathStep = { via: "props" | "itemProps"; index: number };

function samePath(a: PathStep[] | null, b: PathStep[]): boolean {
  if (!a || a.length !== b.length) return false;
  return a.every((step, index) => step.via === b[index].via && step.index === b[index].index);
}

function nodeAt(fields: FieldDraft[], path: PathStep[]): FieldDraft | null {
  let list = fields;
  let node: FieldDraft | null = null;
  for (let index = 0; index < path.length; index += 1) {
    const step = path[index];
    node = list[step.index] ?? null;
    if (!node) return null;
    // 下一步落在当前节点的哪个子列表，由下一步的 via 决定（步骤的 via 描述其所属列表）。
    const next = path[index + 1];
    if (next) list = next.via === "props" ? node.props : node.itemProps;
  }
  return node;
}

function updateNodeAt(fields: FieldDraft[], path: PathStep[], mutate: (field: FieldDraft) => FieldDraft): FieldDraft[] {
  if (path.length === 0) return fields;
  const [head, ...rest] = path;
  return fields.map((field, index) => {
    if (index !== head.index) return field;
    if (rest.length === 0) return mutate(field);
    const childList = rest[0].via === "props" ? field.props : field.itemProps;
    const updated = updateNodeAt(childList, rest, mutate);
    return rest[0].via === "props" ? { ...field, props: updated } : { ...field, itemProps: updated };
  });
}

function removeNodeAt(fields: FieldDraft[], path: PathStep[]): FieldDraft[] {
  if (path.length === 0) return fields;
  const parentPath = path.slice(0, -1);
  const last = path[path.length - 1];
  if (parentPath.length === 0) return fields.filter((_, index) => index !== last.index);
  const parent = nodeAt(fields, parentPath);
  if (!parent) return fields;
  const list = last.via === "props" ? parent.props : parent.itemProps;
  const updated = list.filter((_, index) => index !== last.index);
  return updateNodeAt(fields, parentPath, (field) =>
    last.via === "props" ? { ...field, props: updated } : { ...field, itemProps: updated },
  );
}

function addChildAt(fields: FieldDraft[], parentPath: PathStep[], child: FieldDraft): FieldDraft[] {
  if (parentPath.length === 0) return [...fields, child];
  const parent = nodeAt(fields, parentPath);
  if (!parent) return [...fields, child];
  if (parent.types.includes("array") && parent.itemTypes.includes("object")) {
    return updateNodeAt(fields, parentPath, (field) => ({ ...field, itemProps: [...field.itemProps, child] }));
  }
  if (parent.types.includes("object")) {
    return updateNodeAt(fields, parentPath, (field) => ({ ...field, props: [...field.props, child] }));
  }
  return fields;
}

function SchemaTreeEditor({ fields, onChange }: { fields: FieldDraft[]; onChange: (fields: FieldDraft[]) => void }) {
  const [selectedPath, setSelectedPath] = useState<PathStep[] | null>(null);
  const selected = selectedPath ? nodeAt(fields, selectedPath) : null;

  function updateSelected(mutate: (field: FieldDraft) => FieldDraft) {
    if (!selectedPath) return;
    onChange(updateNodeAt(fields, selectedPath, mutate));
  }

  function addChild() {
    if (!selectedPath || selectedPath.length === 0) {
      onChange([...fields, emptyField()]);
      setSelectedPath([{ via: "props", index: fields.length }]);
      return;
    }
    const parent = nodeAt(fields, selectedPath);
    if (!parent) return;
    const via: "props" | "itemProps" =
      parent.types.includes("array") && parent.itemTypes.includes("object") ? "itemProps" : "props";
    onChange(addChildAt(fields, selectedPath, emptyField()));
    setSelectedPath([
      ...selectedPath,
      { via, index: via === "props" ? parent.props.length : parent.itemProps.length },
    ]);
  }

  function deleteSelected() {
    if (!selectedPath) return;
    onChange(removeNodeAt(fields, selectedPath));
    setSelectedPath(null);
  }

  function addSibling() {
    const target = selectedPath ?? [];
    const last = target[target.length - 1];
    const parentPath = target.slice(0, -1);
    if (parentPath.length === 0) {
      // 选中的是根字段（或无选中）：直接追加到根列表
      onChange([...fields, emptyField()]);
      setSelectedPath([{ via: "props", index: fields.length }]);
      return;
    }
    const parent = nodeAt(fields, parentPath);
    const list = last && last.via === "props" ? parent?.props : parent?.itemProps;
    onChange(
      updateNodeAt(fields, parentPath, (field) =>
        last && last.via === "itemProps"
          ? { ...field, itemProps: [...field.itemProps, emptyField()] }
          : { ...field, props: [...field.props, emptyField()] },
      ),
    );
    setSelectedPath([...parentPath, { via: last.via, index: list ? list.length : 0 }]);
  }

  const canAddChild = Boolean(
    selected && (selected.types.includes("object") || (selected.types.includes("array") && (selected.itemTypes ?? []).includes("object"))),
  );

  const crumb = selectedPath ? pathCrumb(fields, selectedPath) : "";

  return (
    <div className="schema-editor">
      <div className="schema-tree">
        <div className="schema-panel-head">
          <span className="schema-panel-title">字段树</span>
          <button
            type="button"
            className="btn btn-sm"
            onClick={() => {
              onChange([...fields, emptyField()]);
              setSelectedPath([{ via: "props", index: fields.length }]);
            }}
          >
            <IconPlus size={12} /> 添加根字段
          </button>
        </div>
        <div className="schema-tree-scroll">
          <SchemaTreeLevel list={fields} parentPath={[]} via="props" selectedPath={selectedPath} onSelect={setSelectedPath} isRoot />
        </div>
      </div>
      <div className="schema-detail">
        <div className="schema-panel-head">
          <span className="schema-panel-title">字段属性</span>
          {selected ? <span className="schema-crumb">{crumb}</span> : null}
        </div>
        {selected ? (
          <>
            <div className="schema-detail-scroll">
              <div className="schema-row">
                <span className="schema-row-label">字段名</span>
                <input className="input" value={selected.name} onChange={(event) => updateSelected((current) => ({ ...current, name: event.target.value }))} />
              </div>
              <div className="schema-row">
                <span className="schema-row-label">说明</span>
                <input className="input" value={selected.description} onChange={(event) => updateSelected((current) => ({ ...current, description: event.target.value }))} placeholder="该字段业务含义（供 AI 理解）" />
              </div>
              <div className="schema-row">
                <span className="schema-row-label">类型</span>
                <div className="schema-chips">
                  {FIELD_TYPES.map((item) => (
                    <label key={item.value}>
                      <input
                        type="checkbox"
                        checked={selected.types.includes(item.value)}
                        onChange={(event) =>
                          updateSelected((current) => ({
                            ...current,
                            types: event.target.checked
                              ? current.types.includes(item.value)
                                ? current.types
                                : [...current.types, item.value]
                              : current.types.filter((value) => value !== item.value),
                          }))
                        }
                      />
                      <span className="small">{item.label}</span>
                    </label>
                  ))}
                </div>
              </div>
              <div className="schema-row">
                <span className="schema-row-label">必填</span>
                <label className="switch">
                  <input
                    type="checkbox"
                    checked={selected.required}
                    onChange={(event) => updateSelected((current) => ({ ...current, required: event.target.checked }))}
                  />
                  <span>数据中必须存在该字段</span>
                </label>
              </div>
              {selected.types.includes("enum") ? (
                <div className="schema-row">
                  <span className="schema-row-label">候选值</span>
                  <input className="input" value={selected.enumText} onChange={(event) => updateSelected((current) => ({ ...current, enumText: event.target.value }))} placeholder="逗号分隔候选值" />
                </div>
              ) : null}
              {selected.types.includes("array") ? (
                <div className="schema-row">
                  <span className="schema-row-label">列表元素</span>
                  <div className="schema-chips">
                    {FIELD_TYPES.filter((item) => item.value !== "array").map((item) => (
                      <label key={item.value}>
                        <input
                          type="checkbox"
                          checked={(selected.itemTypes ?? []).includes(item.value)}
                          onChange={(event) =>
                            updateSelected((current) => ({
                              ...current,
                              itemTypes: event.target.checked
                                ? current.itemTypes.includes(item.value)
                                  ? current.itemTypes
                                  : [...current.itemTypes, item.value]
                                : current.itemTypes.filter((value) => value !== item.value),
                            }))
                          }
                        />
                        <span className="small">{item.label}</span>
                      </label>
                    ))}
                  </div>
                </div>
              ) : null}
            </div>
            <div className="schema-actions">
              {canAddChild ? (
                <button type="button" className="btn btn-sm" onClick={addChild}>
                  <IconPlus size={12} /> 添加子字段
                </button>
              ) : null}
              <button type="button" className="btn btn-sm" onClick={addSibling}>
                <IconPlus size={12} /> 添加同级字段
              </button>
              <button type="button" className="btn btn-sm btn-danger" onClick={deleteSelected}>
                <IconTrash size={12} /> 删除此字段
              </button>
            </div>
          </>
        ) : (
          <div className="schema-detail-empty">
            <Empty title="未选中字段" text="在左侧字段树中点击选择一个字段进行编辑。" />
          </div>
        )}
      </div>
    </div>
  );
}

/// 选中字段的层级路径面包屑：按树路径逐级取字段名。
function pathCrumb(fields: FieldDraft[], path: PathStep[]): string {
  const parts: string[] = [];
  let list = fields;
  for (let index = 0; index < path.length; index += 1) {
    const node = list[path[index].index];
    if (!node) break;
    parts.push(node.name || "（未命名）");
    const next = path[index + 1];
    if (next) list = next.via === "props" ? node.props : node.itemProps;
  }
  return parts.join(" / ");
}
function SchemaTreeLevel({
  list,
  parentPath,
  via,
  selectedPath,
  onSelect,
  isRoot = false,
}: {
  list: FieldDraft[];
  parentPath: PathStep[];
  via: "props" | "itemProps";
  selectedPath: PathStep[] | null;
  onSelect: (path: PathStep[]) => void;
  isRoot?: boolean;
}) {
  return (
    <div className={isRoot ? "stack" : "schema-tree-level"}>
      {list.map((field, index) => {
        const nodePath: PathStep[] = [...parentPath, { via, index }];
        const isSel = samePath(selectedPath, nodePath);
        return (
          <div key={index}>
            <button
              type="button"
              className={`schema-node${isSel ? " is-selected" : ""}`}
              onClick={() => onSelect(nodePath)}
            >
              <span className="mono">{field.name || "（未命名）"}</span>
              {field.types.map((t) => (
                <span className="badge" key={t}>
                  {TYPE_LABEL[t] ?? t}
                </span>
              ))}
              {field.required ? null : <span className="badge neutral">可选</span>}
              {field.props.length ? <span className="small muted">{field.props.length} 子字段</span> : null}
              {field.itemProps.length ? <span className="small muted">元素字段 {field.itemProps.length}</span> : null}
            </button>
            {field.props.length ? (
              <SchemaTreeLevel list={field.props} parentPath={nodePath} via="props" selectedPath={selectedPath} onSelect={onSelect} />
            ) : null}
            {field.itemProps.length ? (
              <SchemaTreeLevel
                list={field.itemProps}
                parentPath={nodePath}
                via="itemProps"
                selectedPath={selectedPath}
                onSelect={onSelect}
              />
            ) : null}
          </div>
        );
      })}
    </div>
  );
}