//! 按使用方提交的数据要求，从已保存原文产出结构化结果项。
//!
//! 三层责任，按「确定性优先」排序：
//!
//! 1. **声明式映射**：使用方在该类型的数据要求里给出「`data` 的哪个键取自原文的哪个位置」
//!    （`extract`）。大多数类型的前几个必要字段（标题、正文、发布时间、官方编号）
//!    都在原文的结构化提示里有位置，这一段完全可确定，不需要模型。
//! 2. **模型兜底**：声明式取不到的复杂字段（产品参数、事件要素）交给模型，
//!    由使用方在要求里说明该字段的含义；提示词由使用方给出，本模块只负责调用与解析。
//! 3. **校验**：产出按 `processing::gate` 判定是否可送达。缺必要字段的结果项保留并标为不可送达，
//!    而不是静默丢掉——使用方需要知道「取到了但没识别出」。
//!
//! 本模块不认识任何具体业务类型：类型、版本、必要字段、字段取自哪里、
//! 用什么提示词，全部来自使用方提交的 `ItemRequirement`。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 一个字段的抽取方式。
///
/// 声明式优先：能从原文结构里取到的，不调模型——同一条原文两次抽取应得到同一个结果，
/// 而模型每次输出都可能不同。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum FieldSource {
    /// 从原文的结构化提示里按路径取（例如 `hints/title`）。
    ///
    /// 原文的结构由访问器与适配器产出，路径由使用方按自己的信源声明给出。
    Prompt { path: String },
    /// 从原文的原始内容（正文）里按 JSON 路径取。
    Text { path: String },
    /// 取固定值（例如类型标记）。
    Const { value: Value },
    /// 交给模型按该项类型与版本的要求抽取。
    ///
    /// 提示词由使用方给出：模型需要知道「这个字段在他们的业务里指什么」，
    /// 那是使用方的业务知识，不属于通用采集器。
    Model { hint: String },
}

/// 一个字段的抽取声明。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldExtraction {
    /// `data` 里的键名，由使用方定义。
    pub key: String,
    /// 该字段怎么取。
    pub from: FieldSource,
}

/// 一个类型的抽取声明。
///
/// 与数据要求（类型、版本、必要字段）分开：数据要求回答「需要什么」，
/// 本结构回答「怎么得到」。两者都可能由使用方提交，也都可能缺失——
/// 缺失时按「只能声明式取到多少算多少」处理，交给校验判定能否送达。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractionPlan {
    /// 业务类型，与结果项的 `type` 对应。
    pub item_type: String,
    /// 结构版本。
    pub schema_version: String,
    /// 各字段的取值方式。
    #[serde(default)]
    pub fields: Vec<FieldExtraction>,
}

impl ExtractionPlan {
    /// 该声明是否适用于某个类型与版本。
    pub fn applies_to(&self, item_type: &str, schema_version: &str) -> bool {
        self.item_type == item_type && self.schema_version == schema_version
    }
}

/// 原文的一份视图，供声明式映射取值。
///
/// 只包含「已保存原文里能直接读到的东西」，不含业务判断——判断在字段声明与模型里。
#[derive(Clone, Debug, Default)]
pub struct RawView {
    /// 结构化提示（访问器与适配器产出的 `struct.hints` 形态）。
    pub hints: Value,
    /// 原文正文；可能是文本，也可能是结构化 JSON。
    pub body: Value,
    /// 原文对应的官方来源网址。
    pub source_url: String,
}

impl RawView {
    /// 按路径取值：先查提示，再查正文。
    ///
    /// 路径用 `/` 分隔，与 JSON Pointer 的 `~1` 写法保持一致但不带前导斜杠，
    /// 因为使用方在信源声明里写的是字段名而不是指针。
    pub fn lookup(&self, source: &FieldSource) -> Option<Value> {
        match source {
            FieldSource::Prompt { path } => pointer(&self.hints, path),
            FieldSource::Text { path } => pointer(&self.body, path).or_else(|| {
                // 正文是纯文本时，按顶层键取不到任何东西，此时整段正文即为该字段的值。
                if path.is_empty() || path == "/" {
                    Some(Value::String(as_text(&self.body)))
                } else {
                    None
                }
            }),
            FieldSource::Const { value } => Some(value.clone()),
            // 模型字段不在声明式阶段取值。
            FieldSource::Model { .. } => None,
        }
    }
}

fn pointer(root: &Value, path: &str) -> Option<Value> {
    let trimmed = path.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return (!root.is_null()).then(|| root.clone());
    }
    root.pointer(&format!("/{}", trimmed.replace('/', "/")))
        .cloned()
}

fn as_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

/// 一次抽取的产物：`data` 与「哪些字段没能取到」。
#[derive(Clone, Debug, PartialEq)]
pub struct Extracted {
    /// 按该类型结构组织的 `data`。
    pub data: Value,
    /// 声明式阶段取不到、需要模型补的字段。
    pub needs_model: Vec<(String, String)>,
}

/// 声明式阶段：按声明取值，产出 `data` 并列出需要模型补的字段。
///
/// 不做任何过滤：取到的空值也写进去，交给校验判定必要字段是否齐全。
/// 在这里提前丢弃会让「为什么这项不可送达」变得无从判断。
pub fn extract_declarative(plan: &ExtractionPlan, raw: &RawView) -> Extracted {
    let mut data = Map::new();
    let mut needs_model = Vec::new();
    for field in &plan.fields {
        match &field.from {
            FieldSource::Model { hint } => {
                needs_model.push((field.key.clone(), hint.clone()));
            }
            other => {
                if let Some(value) = raw.lookup(other) {
                    data.insert(field.key.clone(), value);
                }
            }
        }
    }
    Extracted {
        data: Value::Object(data),
        needs_model,
    }
}

/// 把模型返回的 JSON 合进 `data`。
///
/// 只接受对象：模型返回数组或文本时不猜，原样保留为空——把一段自由文本当字段值
/// 写进去，使用方拿到的是看似有值、实际无法解析的数据。
pub fn merge_model_output(data: &mut Value, output: &str) -> Vec<String> {
    let Some(object) = data.as_object_mut() else {
        return Vec::new();
    };
    let parsed: Value = match serde_json::from_str(output.trim()) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let Some(map) = parsed.as_object() else {
        return Vec::new();
    };
    let mut filled = Vec::new();
    for (key, value) in map {
        if value.is_null() {
            continue;
        }
        object.insert(key.clone(), value.clone());
        filled.push(key.clone());
    }
    filled
}

/// 组装一条结果项的提示词。
///
/// 提示词由使用方给出的字段说明拼成，本模块只补「原文在那、按 JSON 返回」这类
/// 与业务无关的约束：模型需要知道输出形状，但不需要知道这是哪个使用方的业务。
pub fn model_prompt(plan: &ExtractionPlan, hints: &[(String, String)], raw: &RawView) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "You are extracting structured data of type \"{}\" (schema version {}).",
        plan.item_type, plan.schema_version
    ));
    lines.push(
        "Return ONLY a JSON object whose keys are exactly the field names listed below.".into(),
    );
    lines.push(
        "If a field cannot be determined from the text, omit it or set it to null. Do not invent values."
            .into(),
    );
    lines.push(String::new());
    lines.push("Fields:".into());
    for (key, hint) in hints {
        lines.push(format!("- {key}: {hint}"));
    }
    lines.push(String::new());
    lines.push("Source text:".into());
    lines.push(as_text(&raw.body).chars().take(12000).collect());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn raw() -> RawView {
        RawView {
            hints: json!({"title": "标题 A", "publishedAt": "2026-11-20T08:00:00Z"}),
            body: json!({"text": "正文内容", "meta": {"official": "gpt-5"}}),
            source_url: "https://example.com/a".into(),
        }
    }

    fn plan() -> ExtractionPlan {
        ExtractionPlan {
            item_type: "article".into(),
            schema_version: "1".into(),
            fields: vec![
                FieldExtraction {
                    key: "title".into(),
                    from: FieldSource::Prompt {
                        path: "title".into(),
                    },
                },
                FieldExtraction {
                    key: "body".into(),
                    from: FieldSource::Text {
                        path: "text".into(),
                    },
                },
                FieldExtraction {
                    key: "published_at".into(),
                    from: FieldSource::Prompt {
                        path: "publishedAt".into(),
                    },
                },
                FieldExtraction {
                    key: "official_id".into(),
                    from: FieldSource::Text {
                        path: "meta/official".into(),
                    },
                },
                FieldExtraction {
                    key: "specs".into(),
                    from: FieldSource::Model {
                        hint: "technical specifications".into(),
                    },
                },
            ],
        }
    }

    // 简单字段全部由声明式取出，不需要模型。
    #[test]
    fn declarative_covers_simple_fields() {
        let got = extract_declarative(&plan(), &raw());
        let data = got.data.as_object().unwrap();
        assert_eq!(data["title"], json!("标题 A"));
        assert_eq!(data["body"], json!("正文内容"));
        assert_eq!(data["published_at"], json!("2026-11-20T08:00:00Z"));
        assert_eq!(data["official_id"], json!("gpt-5"));
        assert_eq!(got.needs_model.len(), 1);
        assert_eq!(got.needs_model[0].0, "specs");
    }

    // 模型输出只接受对象；非对象不得被当作字段值写入。
    #[test]
    fn model_output_must_be_object() {
        let mut data = json!({"title": "t"});
        assert!(merge_model_output(&mut data, "[1,2]").is_empty());
        assert_eq!(data, json!({"title": "t"}));

        let filled = merge_model_output(&mut data, r#"{"specs": {"ctx": 8192}}"#);
        assert_eq!(filled, vec!["specs".to_string()]);
        assert_eq!(data["specs"]["ctx"], json!(8192));
    }

    // 模型把字段填成 null 时不覆盖已有值，也不制造「有值」的假象。
    #[test]
    fn model_null_does_not_count_as_filled() {
        let mut data = json!({"title": "t"});
        assert!(merge_model_output(&mut data, r#"{"specs": null}"#).is_empty());
        assert!(data.get("specs").is_none());
    }

    // 提示词携带使用方给出的字段说明，且不含任何本模块自造的业务判断。
    #[test]
    fn prompt_carries_field_hints() {
        let text = model_prompt(
            &plan(),
            &[("specs".into(), "technical specifications".into())],
            &raw(),
        );
        assert!(text.contains("article"));
        assert!(text.contains("specs: technical specifications"));
        assert!(text.contains("正文内容"));
    }

    // 缺声明时不产出任何键：不套用别的类型的结构。
    #[test]
    fn empty_plan_produces_empty_data() {
        let plan = ExtractionPlan {
            item_type: "unknown".into(),
            schema_version: "1".into(),
            fields: Vec::new(),
        };
        let got = extract_declarative(&plan, &raw());
        assert_eq!(got.data, json!({}));
        assert!(got.needs_model.is_empty());
    }
}
