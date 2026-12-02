//! 已保存原文的重新识别（协作方案第 6、8、9、11.2 节，阶段 09 冻结）。
//!
//! 对已经保存的原文再次下达加工任务。它是**加工任务**，不是采集任务：
//! 不抓取、不推进也不回退任何一套采集位置（`acceptedCursor`、`backfillCursor`）。
//!
//! 与其它入口的边界：
//!
//! - 不走 `POST /collection/runs`、`POST /collection/jobs`：那两条是采集，会推进进度。
//! - 不走 `POST /content/replays`：那是按快照重建内容版本，不是按使用方的类型与
//!   结构版本重新识别。
//! - 不按全局派生、不指定原文范围地执行：没有范围就无从判断「对哪些原文加工」，
//!   视为未就绪。
//!
//! 本模块只做范围解析与请求校验；实际识别与资格判定沿用阶段 07，送达沿用阶段 08。

use serde_json::{Value, json};

use crate::error::ApiError;
use crate::util;

/// 重新识别请求解析后的范围。
///
/// 三种范围可单用或组合；组合时须相互一致（指定的条目必须属于所给信源）。
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessScope {
    /// 信源。只给这一项时，对该信源已保存的全部原文加工。
    pub source_id: Option<String>,
    /// 指定要加工的已保存内容。
    pub content_ids: Vec<String>,
    /// 指定要加工的原文快照。
    pub snapshot_ids: Vec<String>,
}

impl ProcessScope {
    /// 是否给出了范围。没有任何范围时不得执行。
    pub fn is_empty(&self) -> bool {
        self.source_id.is_none() && self.content_ids.is_empty() && self.snapshot_ids.is_empty()
    }
}

/// 本次使用的类型与结构版本。由使用方提交，核心不解释其字段含义。
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessType {
    pub item_type: String,
    pub schema_version: String,
    /// 各字段取自哪里。缺省时只能声明式取不到任何字段，结果项会因缺必要字段留待审。
    ///
    /// 与类型、版本分开：类型与版本回答「按什么结构」，本字段回答「怎么得到」。
    pub extraction: Option<crate::extraction::ExtractionPlan>,
}

/// 解析后的重新识别请求。
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRequest {
    pub caller_task_id: String,
    pub scope: ProcessScope,
    pub types: Vec<ProcessType>,
    /// 使用方传入的数据来源编号，供送达包共用部分使用。
    pub data_source_id: Option<String>,
}

/// 解析并校验重新识别请求。
///
/// 校验的是「这次请求是否具备执行条件」，与原文是否真的存在无关——后者在执行
/// 时按范围查已保存原文，查不到同样视为未就绪，不执行。
pub fn parse(body: &Value) -> Result<ProcessRequest, ApiError> {
    let map = util::object(body)?;
    util::unknown(
        map,
        &[
            "callerTaskId",
            "sourceId",
            "contentIds",
            "snapshotIds",
            "types",
            "dataSourceId",
            // 送达地址与令牌：加工结果要送到使用方接收口，
            // 与启用数据来源时登记的是同一处。
            "ingestUrl",
            "ingestToken",
        ],
    )?;

    let caller_task_id = util::non_empty(map, "callerTaskId")?;
    let source_id = util::optional_text(map, "sourceId")?
        .map(|value| util::source_slug(&value))
        .filter(|value| !value.is_empty());
    let content_ids = string_list(map, "contentIds")?;
    let snapshot_ids = string_list(map, "snapshotIds")?;
    let scope = ProcessScope {
        source_id,
        content_ids,
        snapshot_ids,
    };
    if scope.is_empty() {
        return Err(ApiError::validation(
            "scope",
            "notReady",
            "重新识别须给出范围：sourceId、contentIds 或 snapshotIds 之一",
        ));
    }

    let types = parse_types(map)?;
    let data_source_id = util::optional_text(map, "dataSourceId")?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    Ok(ProcessRequest {
        caller_task_id,
        scope,
        types,
        data_source_id,
    })
}

/// `types` 是本次使用的类型与结构版本；未给出时不执行。
///
/// 不给类型就无从决定按哪套数据要求加工；核心没有默认类型，也不替使用方挑选。
fn parse_types(map: &serde_json::Map<String, Value>) -> Result<Vec<ProcessType>, ApiError> {
    let Some(items) = map.get("types") else {
        return Err(ApiError::validation(
            "types",
            "required",
            "重新识别须给出本次使用的类型与结构版本",
        ));
    };
    let Some(items) = items.as_array() else {
        return Err(ApiError::validation("types", "type", "types 必须是数组"));
    };
    if items.is_empty() {
        return Err(ApiError::validation(
            "types",
            "required",
            "types 不能为空：须给出至少一个类型与结构版本",
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(ApiError::validation("types", "type", "每个类型须为对象"));
        };
        let item_type = object
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ApiError::validation("types", "required", "缺少 type"))?;
        let version = object
            .get("schemaVersion")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| ApiError::validation("types", "required", "缺少 schemaVersion"))?;
        // 抽取声明可选：不给时只能靠声明式取到空集，结果项会因缺必要字段留待审，
        // 而不是被当成「按该类型完整识别过」。
        let extraction = match object.get("fields") {
            None | Some(Value::Null) => None,
            Some(fields) => {
                let plan: crate::extraction::ExtractionPlan =
                    serde_json::from_value(serde_json::json!({
                        "itemType": item_type,
                        "schemaVersion": version,
                        "fields": fields,
                    }))
                    .map_err(|error| {
                        ApiError::validation("types", "format", format!("fields 无法解析: {error}"))
                    })?;
                Some(plan)
            }
        };
        out.push(ProcessType {
            item_type: item_type.to_string(),
            schema_version: version.to_string(),
            extraction,
        });
    }
    Ok(out)
}

fn string_list(map: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<String>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(ApiError::validation(key, "type", "列表项必须是字符串"));
                };
                let text = text.trim();
                if !text.is_empty() {
                    out.push(text.to_string());
                }
            }
            Ok(out)
        }
        Some(_) => Err(ApiError::validation(key, "type", "必须是字符串数组")),
    }
}

/// 把请求转成操作动作。
///
/// 动作里保留范围与类型，执行时据此查已保存原文；`callerTaskId` 由阶段 01 的
/// 通用约定原样带回。
pub fn action(request: &ProcessRequest, run_id: &str) -> Value {
    json!({
        "kind": "content.process",
        "runId": run_id,
        "callerTaskId": request.caller_task_id,
        "sourceId": request.scope.source_id,
        "contentIds": request.scope.content_ids,
        "snapshotIds": request.scope.snapshot_ids,
        // 类型里必须带字段说明：执行时按它取值，丢了就只能空手而归。
        "types": request
            .types
            .iter()
            .map(|item| {
                let mut doc = json!({
                    "type": item.item_type,
                    "schemaVersion": item.schema_version,
                });
                if let Some(plan) = &item.extraction {
                    if let Ok(fields) = serde_json::to_value(&plan.fields) {
                        doc["fields"] = fields;
                    }
                }
                doc
            })
            .collect::<Vec<_>>(),
        "dataSourceId": request.data_source_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Value {
        json!({
            "callerTaskId": "task-09-001",
            "sourceId": "source/blog",
            "types": [{"type": "article", "schemaVersion": "1"}],
        })
    }

    // 动作必须把字段说明带下去：丢了就只能空手而归，且报错指向「未给出字段说明」，
    // 而调用方明明给了——这种不一致会让排障从错误的一侧开始。
    #[test]
    fn action_keeps_field_declarations() {
        let body = json!({
            "callerTaskId": "task-09-fields",
            "sourceId": "blog",
            "types": [{
                "type": "article",
                "schemaVersion": "1",
                "fields": [
                    {"key": "title", "from": {"kind": "prompt", "path": "title"}}
                ]
            }]
        });
        let request = parse(&body).unwrap();
        let act = action(&request, "run-1");
        let types = act["types"].as_array().expect("应带类型");
        let fields = types[0]["fields"].as_array().expect("应带字段说明");
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0]["key"], json!("title"));
        assert_eq!(fields[0]["from"]["kind"], json!("prompt"));
    }

    // 09-01：给出信源范围即可，类型与版本随请求。
    #[test]
    fn accepts_source_scope_with_types() {
        let request = parse(&base()).unwrap();
        assert_eq!(request.caller_task_id, "task-09-001");
        assert_eq!(request.scope.source_id.as_deref(), Some("blog"));
        assert_eq!(request.types.len(), 1);
        assert_eq!(request.types[0].item_type, "article");
        assert_eq!(request.types[0].schema_version, "1");
    }

    // 09-03：没有范围时不执行。
    #[test]
    fn requires_scope() {
        let mut body = base();
        body.as_object_mut().unwrap().remove("sourceId");
        let error = parse(&body).expect_err("无范围应拒绝");
        assert_eq!(error.body()["error"]["code"], "validationFailed");
        let fields = error.body()["error"]["fieldErrors"].to_string();
        assert!(fields.contains("scope"), "{fields}");
    }

    // 09-08：可以只指定部分条目。
    #[test]
    fn accepts_content_scope() {
        let body = json!({
            "callerTaskId": "t",
            "contentIds": ["r_1", "r_2"],
            "types": [{"type": "article", "schemaVersion": "1"}],
        });
        let request = parse(&body).unwrap();
        assert_eq!(
            request.scope.content_ids,
            vec!["r_1".to_string(), "r_2".to_string()]
        );
        assert!(request.scope.source_id.is_none());
    }

    #[test]
    fn accepts_snapshot_scope() {
        let body = json!({
            "callerTaskId": "t",
            "snapshotIds": ["snap_1"],
            "types": [{"type": "article", "schemaVersion": "1"}],
        });
        let request = parse(&body).unwrap();
        assert_eq!(request.scope.snapshot_ids, vec!["snap_1".to_string()]);
    }

    // 不给类型与版本时不执行：核心没有默认类型。
    #[test]
    fn requires_types() {
        let mut body = base();
        body.as_object_mut().unwrap().remove("types");
        let error = parse(&body).expect_err("缺 types 应拒绝");
        assert!(
            error.body()["error"]["fieldErrors"]
                .to_string()
                .contains("types")
        );

        // 空数组同样不可执行。
        let body = json!({
            "callerTaskId": "t",
            "sourceId": "s",
            "types": [],
        });
        assert!(parse(&body).is_err(), "空 types 不应通过");
    }

    // 类型的版本必须给出：缺版本无法决定按哪套要求加工。
    #[test]
    fn type_requires_schema_version() {
        let body = json!({
            "callerTaskId": "t",
            "sourceId": "s",
            "types": [{"type": "article"}],
        });
        let error = parse(&body).expect_err("缺 schemaVersion 应拒绝");
        assert!(
            error.body()["error"]["fieldErrors"]
                .to_string()
                .contains("schemaVersion")
        );
    }

    // 使用方任务编号必填：后续送达要原样带回。
    #[test]
    fn requires_caller_task_id() {
        let mut body = base();
        body.as_object_mut().unwrap().remove("callerTaskId");
        assert!(parse(&body).is_err());
    }

    // 未知字段拒绝：避免调用方误以为某个未实现的能力生效。
    #[test]
    fn rejects_unknown_fields() {
        let mut body = base();
        body["track"] = json!("backfill");
        assert!(parse(&body).is_err(), "重新识别不接受采集类字段");
    }

    // 动作保留了范围与类型，供执行时查已保存原文。
    #[test]
    fn action_carries_scope_and_types() {
        let request = parse(&base()).unwrap();
        let action = action(&request, "run_1");
        assert_eq!(action["kind"], "content.process");
        assert_eq!(action["callerTaskId"], "task-09-001");
        assert_eq!(action["sourceId"], "blog");
        assert_eq!(action["types"][0]["type"], "article");
        assert_eq!(action["types"][0]["schemaVersion"], "1");
        // 重新识别不携带采集轨道或进度字段。
        assert!(action.get("track").is_none());
        assert!(action.get("cursor").is_none());
    }
}
