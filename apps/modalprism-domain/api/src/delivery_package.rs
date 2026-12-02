//! 送达结果包结构与版本规则（协作方案第 7、8、11.5 节，阶段 02 冻结）。
//!
//! 这里定义的是 ModalPrism 向使用方接收口送达的「一批加工结果」的结构：
//! 共用部分 + 按业务类型拆开的结果项。它**不是** [`crate::delivery`] 的通用
//! 内容投递载荷（title + items + sourceName/summary 的投递子系统），两者
//! 形状不同，不得互相复用或改造。
//!
//! 约定要点（见同阶段技术规格）：
//! - `dataSourceId` 是使用方的数据来源编号，`sourceId` 是 ModalPrism 的信源
//!   编号，二者含义不同，不得互相代替；
//! - 媒体以引用附着在共用部分或结果项上，不是一种业务类型，不得出现在
//!   `type` 中，包内不嵌入二进制内容；
//! - 结果项的有效性逐项判断：缺 `type`、缺 `schemaVersion` 或 `data` 无法
//!   按所标类型和版本理解时，仅该项无效，不影响同批其他有效项；
//! - 超出该版本约定的字段应忽略，不得因此拒绝整项；不存在对所有类型统一的
//!   「必须有非空正文」条件；
//! - `confidence` 只能取 `high`、`medium`、`low`；medium、low 或缺失均视为
//!   确定程度不足，不得当作 high；
//! - 业务类型与各模块数据要求由使用方提供，本模块不写死任何使用方的类型
//!   名单或字段含义；`schemaVersion` 是使用方为该类型给出的数据要求版本，
//!   与 SDK / catalog 元数据中同名无关占用区分语境，核心不保管版本清单。
//!
//! 本阶段只冻结结构与规则；加工、送达与接收实现在后续阶段。
//!
//! **接入状态**：本模块与 [`crate::ingest_delivery`]、[`crate::processing`] 已串成一条
//! 链——结构 → 资格判定 → 送达，三者的接口与判定都有测试固定。但**尚无调用方**：
//! 采集执行完成后还没有代码去组包、判定、送达。这一步要在加工链路（阶段 07 的 AI
//! 识别产出）具备后接上，届时不得让 [`crate::delivery`] 继续并行承担同一职责——
//! 同一份结果用两种形状送达，接收侧无法判断该按哪一套理解。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// 确定程度分档（阶段 02 确认项 3）。
///
/// 只有 [`Confidence::High`] 可参与后续的自动通过或批量通过考虑；
/// `medium`、`low` 以及字段缺失均视为确定程度不足。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
            Confidence::Low => "low",
        }
    }

    /// 是否为高确定度。缺失（`None`）按确定程度不足处理，返回 `false`。
    pub fn is_high(confidence: Option<Self>) -> bool {
        confidence == Some(Confidence::High)
    }
}

/// 一条媒体引用：可供取用的标识或地址，以及媒体种类（如图片、音视频）。
///
/// 只有引用字段，没有承载二进制内容的字段；以结构保证「包内不嵌媒体二进制」。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaReference {
    /// 可供取用的标识或地址（URL / 资源引用）。
    pub uri: String,
    /// 媒体种类，如图片、音视频。这是媒体种类标签，不是业务类型。
    pub kind: String,
}

/// 结果之间的关联：指向本批中若干 `itemId`，业务含义由使用方解释。
///
/// 本模块不规定、也不实现使用方的业务关联种类。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Association {
    /// 被本条关联指向的本批结果项编号，至少两个。
    pub items: Vec<String>,
}

/// 一条按业务类型拆开的结果项。
///
/// `data` 只按该项类型和版本填充，不得改写成其他类型的结构；其内部必要
/// 字段清单由使用方模块的数据要求给出，不写进 ModalPrism 核心。
///
/// 未在此处声明的多余字段（含 `data` 内超出该版本约定的字段）由使用方模块
/// 忽略，不作为拒绝整项的依据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultItem {
    /// 本项编号，本批内唯一，供关联指向。
    pub item_id: String,
    /// 业务类型，由使用方提供并解释（例如 `article`）。媒体不是业务类型。
    #[serde(rename = "type")]
    pub item_type: Option<String>,
    /// 所依据的数据要求版本，使用方为该类型给出的版本标识。
    pub schema_version: Option<String>,
    /// 按该类型组织的结构化数据。
    pub data: Option<Value>,
    /// 该项使用的媒体引用；没有时为空列表。
    #[serde(default)]
    pub media: Vec<MediaReference>,
    /// 确定程度；缺失按确定程度不足处理。
    #[serde(default)]
    pub confidence: Option<Confidence>,
}

/// 一批送达结果的共用部分。
///
/// `callerTaskId`、`dataSourceId` 由使用方在下达任务时传入，送达时原样带回；
/// ModalPrism 不改写，也不保管数据来源定义。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryPackage {
    /// 使用方任务编号，下达时传入，原样带回。
    pub caller_task_id: String,
    /// 使用方的数据来源编号，不是信源编号，不得缺省。
    ///
    /// 数据来源是使用方自己的业务概念；ModalPrism 只负责原样带回，不保管其定义。
    pub data_source_id: String,
    /// ModalPrism 的信源编号。
    pub source_id: String,
    /// 该条内容对应的官方来源网址，不得缺省。
    pub source_url: String,
    /// 指向 ModalPrism 中已保存的那份原文或资源。
    pub resource_id: String,
    /// 内容指纹，用于判断内容是否变化、是否同一条。
    pub content_fingerprint: String,
    /// 原文快照编号，用于多次送达时判断先后；本阶段要求必须带上。
    pub snapshot_id: String,
    /// 送达时间，带时区的 ISO 8601（RFC 3339）日期时间。
    pub delivered_at: String,
    /// 共用的媒体引用；没有时为空列表，不得用内嵌二进制代替引用。
    #[serde(default)]
    pub media: Vec<MediaReference>,
    /// 结果之间的关联；没有时为空列表。
    #[serde(default)]
    pub associations: Vec<Association>,
    /// 按类型拆开的结果项。
    pub items: Vec<ResultItem>,
}

/// 一个结果项无效的原因（规格第 3 节的三种情形）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemRejection {
    /// 缺少业务类型。
    MissingType,
    /// 缺少数据要求版本。
    MissingSchemaVersion,
    /// `data` 无法按所标类型、所标版本的结构理解。
    ///
    /// 本阶段的结构性检查为：`data` 必须是 JSON 对象。各类型的正式必要字段
    /// 清单在后续阶段公布后，由使用方模块在其数据要求中进一步校验。
    DataNotUnderstandable,
}

impl ItemRejection {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemRejection::MissingType => "missing type",
            ItemRejection::MissingSchemaVersion => "missing schemaVersion",
            ItemRejection::DataNotUnderstandable => "data not understandable for type/version",
        }
    }
}

/// 一条关联无效的原因（规格第 5 节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssociationRejection {
    /// 关联指向的结果项不足两个。
    TooFewItems,
    /// 关联指向的本批中不存在的 `itemId`。
    UnknownItem(String),
}

/// 同一批结果的逐项校验结果：各有效项与各无效项分开记录，允许部分有效。
#[derive(Debug, Default, PartialEq)]
pub struct BatchValidation {
    /// 有效结果项在本批 `items` 中的下标。
    pub valid: Vec<usize>,
    /// 无效结果项的下标与原因；仅该项无效，不拖累其他项。
    pub invalid: Vec<(usize, ItemRejection)>,
    /// 无效关联的下标与原因。
    pub bad_associations: Vec<(usize, AssociationRejection)>,
}

impl BatchValidation {
    /// 同一批中是否存在至少一个有效项。
    pub fn has_valid_items(&self) -> bool {
        !self.valid.is_empty()
    }
}

/// 校验送达时间：必须为带时区的 ISO 8601（RFC 3339）。
pub fn validate_delivered_at(delivered_at: &str) -> Result<OffsetDateTime, time::error::Parse> {
    OffsetDateTime::parse(delivered_at, &Rfc3339)
}

/// 校验单个结果项的结构有效性（规格第 3 节）。
///
/// 不做「必须有非空正文」之类的统一条件，也不检查任何使用方的类型名单：
/// 类型与数据要求的深入校验由使用方模块按其数据要求进行。
pub fn check_item(item: &ResultItem) -> Result<(), ItemRejection> {
    if item
        .item_type
        .as_deref()
        .map_or(true, |t| t.trim().is_empty())
    {
        return Err(ItemRejection::MissingType);
    }
    if item
        .schema_version
        .as_deref()
        .map_or(true, |v| v.trim().is_empty())
    {
        return Err(ItemRejection::MissingSchemaVersion);
    }
    match &item.data {
        // `data` 必须是按该类型、该版本组织的结构；本阶段以「JSON 对象」
        // 作为可理解的结构下限，字符串、数字等裸值不构成结构。
        Some(Value::Object(_)) => {}
        _ => return Err(ItemRejection::DataNotUnderstandable),
    }
    Ok(())
}

/// 对整批结果做逐项校验（部分有效允许；规格第 3、5 节）。
pub fn check_batch(pkg: &DeliveryPackage) -> BatchValidation {
    let mut out = BatchValidation::default();
    let item_ids: Vec<&str> = pkg.items.iter().map(|i| i.item_id.as_str()).collect();

    for (idx, item) in pkg.items.iter().enumerate() {
        match check_item(item) {
            Ok(()) => out.valid.push(idx),
            Err(reason) => out.invalid.push((idx, reason)),
        }
    }

    for (idx, assoc) in pkg.associations.iter().enumerate() {
        if assoc.items.len() < 2 {
            out.bad_associations
                .push((idx, AssociationRejection::TooFewItems));
            continue;
        }
        if let Some(missing) = assoc
            .items
            .iter()
            .find(|id| !item_ids.contains(&id.as_str()))
        {
            out.bad_associations
                .push((idx, AssociationRejection::UnknownItem(missing.clone())));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn media(uri: &str, kind: &str) -> MediaReference {
        MediaReference {
            uri: uri.into(),
            kind: kind.into(),
        }
    }

    fn item(id: &str, item_type: &str, version: &str, data: Value) -> ResultItem {
        ResultItem {
            item_id: id.into(),
            item_type: Some(item_type.into()),
            schema_version: Some(version.into()),
            data: Some(data),
            media: vec![],
            confidence: None,
        }
    }

    fn package(items: Vec<ResultItem>) -> DeliveryPackage {
        DeliveryPackage {
            caller_task_id: "task-001".into(),
            data_source_id: "ds-openai-news".into(),
            source_id: "src-openai-blog".into(),
            source_url: "https://openai.com/news/post-1".into(),
            resource_id: "res-1".into(),
            content_fingerprint: "sha256:abc".into(),
            snapshot_id: "snap-1".into(),
            delivered_at: "2026-11-28T10:00:00+08:00".into(),
            media: vec![],
            associations: vec![],
            items,
        }
    }

    // 02-01：共用部分齐全，dataSourceId 与 sourceId 同时存在且含义不同。
    #[test]
    fn package_carries_both_data_source_and_source_ids() {
        let pkg = package(vec![item("i1", "article", "v1", json!({}))]);
        assert_eq!(pkg.data_source_id, "ds-openai-news");
        assert_eq!(pkg.source_id, "src-openai-blog");
        assert_ne!(pkg.data_source_id, pkg.source_id);

        let raw = serde_json::to_value(&pkg).unwrap();
        assert_eq!(raw["callerTaskId"], json!("task-001"));
        assert_eq!(raw["dataSourceId"], json!("ds-openai-news"));
        assert_eq!(raw["sourceId"], json!("src-openai-blog"));
        assert_eq!(raw["deliveredAt"], json!("2026-11-28T10:00:00+08:00"));
        // 反序列化回读，确认 JSON 字段名即为冻结的驼峰名。
        let back: DeliveryPackage = serde_json::from_value(raw).unwrap();
        assert_eq!(back, pkg);
    }

    // 02-02：缺 dataSourceId 或 sourceUrl 的包结构上不成立，二者不可由其他字段代替。
    #[test]
    fn missing_data_source_id_or_source_url_is_rejected() {
        let raw = serde_json::to_value(package(vec![])).unwrap();
        for field in ["dataSourceId", "sourceUrl"] {
            let mut broken = raw.clone();
            broken.as_object_mut().unwrap().remove(field);
            let result: Result<DeliveryPackage, _> = serde_json::from_value(broken);
            assert!(result.is_err(), "缺少 {field} 时不得成立");
        }
    }

    // 02-04 / 02-06：缺 type 或 schemaVersion 仅该项无效，同批有效项不受影响。
    #[test]
    fn partial_validity_per_item() {
        let mut missing_type = item("i2", "article", "v1", json!({"title": "t"}));
        missing_type.item_type = None;
        let mut missing_version = item("i3", "article", "v1", json!({"title": "t"}));
        missing_version.schema_version = None;

        let pkg = package(vec![
            item("i1", "article", "v1", json!({"title": "t"})),
            missing_type,
            missing_version,
        ]);
        let v = check_batch(&pkg);
        assert_eq!(v.valid, vec![0]);
        assert_eq!(v.invalid[0].0, 1);
        assert_eq!(v.invalid[0].1, ItemRejection::MissingType);
        assert_eq!(v.invalid[1].0, 2);
        assert_eq!(v.invalid[1].1, ItemRejection::MissingSchemaVersion);
        assert!(v.has_valid_items());
    }

    // 02-05：data 无法按所标类型、版本的结构理解时该项无效。
    #[test]
    fn non_object_data_is_not_understandable() {
        let mut bad = item("i1", "article", "v1", json!("just a string"));
        bad.data = Some(json!("just a string"));
        assert_eq!(check_item(&bad), Err(ItemRejection::DataNotUnderstandable));
        let mut none = bad;
        none.data = None;
        assert_eq!(check_item(&none), Err(ItemRejection::DataNotUnderstandable));
    }

    // 02-07：data 中超出该版本约定的字段应被忽略，不得因此拒绝整项。
    #[test]
    fn unknown_fields_in_data_do_not_reject_item() {
        let item = item(
            "i1",
            "article",
            "v1",
            json!({"title": "t", "futureField": {"nested": true}}),
        );
        assert!(check_item(&item).is_ok());
    }

    // 02-09：不存在「必须有非空正文」的统一有效性条件。
    #[test]
    fn no_universal_non_empty_body_condition() {
        // 非资讯类型（此处以占位类型示意）没有标题、正文，仍是结构有效项；
        // 必要字段清单由使用方模块的数据要求决定，核心不做统一正文检查。
        let item = item("i1", "product", "v1", json!({"sku": "X1"}));
        assert!(check_item(&item).is_ok());
    }

    // 02-12：媒体是引用，不是类型；包内无承载二进制的字段。
    #[test]
    fn media_is_reference_only() {
        let raw = serde_json::to_value(media("https://example.com/a.png", "image")).unwrap();
        assert_eq!(raw["uri"], json!("https://example.com/a.png"));
        assert_eq!(raw["kind"], json!("image"));
        // 引用结构只有 uri / kind 两个引用字段，没有二进制内容字段。
        assert_eq!(raw.as_object().unwrap().len(), 2);
    }

    // 02-13：medium、low 或缺失均为确定程度不足，不得当作 high。
    #[test]
    fn insufficient_confidence_is_not_high() {
        assert!(Confidence::is_high(Some(Confidence::High)));
        assert!(!Confidence::is_high(Some(Confidence::Medium)));
        assert!(!Confidence::is_high(Some(Confidence::Low)));
        assert!(!Confidence::is_high(None));
        assert_eq!(
            serde_json::to_value(Confidence::High).unwrap(),
            json!("high")
        );
        let parsed: Confidence = serde_json::from_value(json!("medium")).unwrap();
        assert_eq!(parsed, Confidence::Medium);
    }

    // 规格第 2.1 节：deliveredAt 必须带时区。
    #[test]
    fn delivered_at_requires_timezone() {
        assert!(validate_delivered_at("2026-11-28T10:00:00+08:00").is_ok());
        assert!(validate_delivered_at("2026-11-28T10:00:00Z").is_ok());
        assert!(validate_delivered_at("2026-11-28T10:00:00").is_err());
    }

    // 规格第 5 节：关联至少两个 itemId，且须指向本批已有项。
    #[test]
    fn associations_must_reference_existing_batch_items() {
        let mut pkg = package(vec![
            item("i1", "article", "v1", json!({})),
            item("i2", "product", "v1", json!({})),
        ]);
        pkg.associations = vec![
            Association {
                items: vec!["i1".into(), "i2".into()],
            },
            Association {
                items: vec!["i1".into()],
            },
        ];
        let v = check_batch(&pkg);
        assert_eq!(v.bad_associations[0].0, 1);
        assert_eq!(v.bad_associations[0].1, AssociationRejection::TooFewItems);
    }

    // 规格第 7 节：schemaVersion 是使用方给出的不透明版本标识，核心不改写、
    // 不解读；同批可并存不同版本，旧版本项不因版本更高而失效。
    #[test]
    fn schema_versions_are_opaque_and_can_coexist() {
        let pkg = package(vec![
            item("i1", "article", "2026-11-01", json!({"title": "old"})),
            item("i2", "article", "2026-12-01", json!({"title": "new"})),
        ]);
        let v = check_batch(&pkg);
        assert_eq!(v.valid, vec![0, 1]);
        assert!(v.invalid.is_empty());
    }

    // 02-14：使用方的类型名单不进入核心。
    //
    // 核心只按「所标类型 + 所标版本」判断结构，不认识任何具体业务类型：换个类型名
    // 判定结果不变。这条由结构保证，不靠人工审查——把名单写进核心后它会立刻失败。
    #[test]
    fn core_does_not_know_any_business_types() {
        // AIEPOCH 的名单与任意杜撰类型在核心看来完全等价。
        for item_type in [
            "epoch",
            "event",
            "person",
            "article",
            "product",
            "exmarket",
            "contamination",
            "site_doc",
            "invented-type",
        ] {
            let pkg = package(vec![item("i1", item_type, "v1", json!({"any": 1}))]);
            let v = check_batch(&pkg);
            assert_eq!(v.valid, vec![0], "类型 {item_type} 不应被核心区别对待");
            assert!(v.invalid.is_empty(), "{pkg:?}");
        }

        // 反向：不满足结构下限时，任何类型都判无效——核心不按名单放行。
        for item_type in ["article", "product", "invented-type"] {
            let pkg = package(vec![item("i1", item_type, "v1", json!("not a structure"))]);
            let v = check_batch(&pkg);
            assert_eq!(
                v.invalid,
                vec![(0, ItemRejection::DataNotUnderstandable)],
                "类型 {item_type} 不应因名单豁免结构校验"
            );
        }
    }
}
