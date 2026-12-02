//! 加工结果的资格判定（协作方案第 7、8 节，阶段 07 冻结）。
//!
//! 识别与加工在已保存原文上进行，产出一批结果项。这里只回答一个问题：
//! **这批结果里哪些可以标为已获取、可以进入送达**。送达本身在阶段 08，
//! 重新识别的任务接口在阶段 09。
//!
//! 判定分两步，都由程序执行：
//!
//! 1. 结构：该类型在该版本下是否成立（阶段 02 的 [`crate::delivery_package`]）。
//! 2. 该类型的数据要求：使用方提交的必要字段是否齐全（本模块）。
//!
//! 确定程度不参与「能否送达」：`medium`、`low` 或缺失，只要结构完整就可以标为
//! 已获取并送达，供使用方待审；它们只影响使用方能否自动通过。把两者混为一谈
//! 会让「结构完整但不够确定」的结果无法进入待审，等于丢掉待核对的线索。
//!
//! 这里不保管任何使用方的类型名单或字段清单：数据要求由使用方在启用或下达时
//! 提交，本模块只按收到的要求判断。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delivery_package::{BatchValidation, Confidence, DeliveryPackage, ItemRejection};

/// 某个类型在某个结构版本下，使用方提交的数据要求。
///
/// 字段清单来自使用方，ModalPrism 不解释字段含义，只判断齐全与类型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemRequirement {
    /// 业务类型，与结果项的 `type` 对应。
    pub item_type: String,
    /// 结构版本，与结果项的 `schemaVersion` 对应。
    pub schema_version: String,
    /// 该版本的必要字段名（`data` 内的键）。
    #[serde(default)]
    pub required_fields: Vec<String>,
}

impl ItemRequirement {
    /// 该要求是否适用于某个结果项。
    pub fn applies_to(&self, item_type: Option<&str>, schema_version: Option<&str>) -> bool {
        item_type == Some(self.item_type.as_str())
            && schema_version == Some(self.schema_version.as_str())
    }
}

/// 一项未能标为已获取的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ineligible {
    /// 结构不成立（阶段 02 的三类）。
    Structure(ItemRejection),
    /// 该类型在该版本下缺少使用方提交的数据要求——无法判断是否齐全，
    /// 因此不得据此标为已获取。宁可不送达，也不把未经要求校验的结果交出去。
    RequirementMissing,
    /// 使用方提交的必要字段缺失或为空。
    MissingField(String),
}

impl Ineligible {
    /// 供日志与后续阶段使用的原因文案。
    pub fn as_str(&self) -> String {
        match self {
            Ineligible::Structure(reason) => reason.clone().as_str().to_string(),
            Ineligible::RequirementMissing => "缺少该类型该版本的数据要求".to_string(),
            Ineligible::MissingField(field) => format!("必要字段缺失或为空: {field}"),
        }
    }
}

/// 一项的判定结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ItemVerdict {
    /// 结果项在批内的 `itemId`。
    pub item_id: String,
    /// 可否标为已获取并进入送达。
    pub eligible: bool,
    /// 不可送达时的原因；可送达时为 `None`。
    pub reason: Option<Ineligible>,
    /// 确定程度。只供使用方决定能否自动通过，不影响 `eligible`。
    pub confidence: Option<Confidence>,
}

impl ItemVerdict {
    /// 是否属于「结构完整、可直接送达」。确定程度不足不影响这一判断。
    pub fn deliverable(&self) -> bool {
        self.eligible
    }

    /// 是否可作为使用方自动通过的依据。
    ///
    /// 只有可送达且确定程度为 `high` 才算；`medium`、`low`、缺失都不算，
    /// 但它们仍可送达供人工待审。
    pub fn auto_passable(&self) -> bool {
        self.eligible && Confidence::is_high(self.confidence)
    }
}

/// 整批的资格判定结果。
#[derive(Debug, Clone, PartialEq)]
pub struct GateResult {
    /// 逐项结果，顺序与本批 `items` 一致。
    pub items: Vec<ItemVerdict>,
    /// 无效关联在 `associations` 中的下标与原因。
    ///
    /// 关联不决定某一项能否送达，但无效关联不得随包送出——它指向本批不存在
    /// 的结果项，接收侧无从解释。送达时按此剔除。
    pub bad_associations: Vec<(usize, crate::delivery_package::AssociationRejection)>,
}

impl GateResult {
    /// 可送达的项。
    pub fn deliverable(&self) -> Vec<&ItemVerdict> {
        self.items
            .iter()
            .filter(|item| item.deliverable())
            .collect()
    }

    /// 不可送达的项。
    pub fn rejected(&self) -> Vec<&ItemVerdict> {
        self.items
            .iter()
            .filter(|item| !item.deliverable())
            .collect()
    }

    /// 本批是否存在可送达项。允许部分失败，因此空批与全失败都返回 `false`。
    pub fn has_deliverable(&self) -> bool {
        self.items.iter().any(ItemVerdict::deliverable)
    }
}

/// 判定一批结果中哪些可以标为已获取。
///
/// `requirements` 是使用方为涉及的类型提交的数据要求，可以只包含本批出现的类型。
/// 项级判定互不影响：一项失败不拖累同批其他项（阶段 02 的部分有效规则）。
pub fn gate(package: &DeliveryPackage, requirements: &[ItemRequirement]) -> GateResult {
    let structure: BatchValidation = crate::delivery_package::check_batch(package);

    let mut items = Vec::with_capacity(package.items.len());
    for (index, item) in package.items.iter().enumerate() {
        // 结构阶段先判：缺类型、缺版本、data 无法按该结构理解，都不必再看数据要求。
        if let Some((_, reason)) = structure
            .invalid
            .iter()
            .find(|(position, _)| *position == index)
        {
            items.push(ItemVerdict {
                item_id: item.item_id.clone(),
                eligible: false,
                reason: Some(Ineligible::Structure(reason.clone())),
                confidence: item.confidence,
            });
            continue;
        }

        let reason = check_requirement(item, requirements);
        items.push(ItemVerdict {
            item_id: item.item_id.clone(),
            eligible: reason.is_none(),
            reason,
            confidence: item.confidence,
        });
    }

    GateResult {
        items,
        bad_associations: structure.bad_associations,
    }
}

/// 按使用方提交的数据要求检查一项的必要字段。
fn check_requirement(
    item: &crate::delivery_package::ResultItem,
    requirements: &[ItemRequirement],
) -> Option<Ineligible> {
    let Some(requirement) = requirements.iter().find(|requirement| {
        requirement.applies_to(item.item_type.as_deref(), item.schema_version.as_deref())
    }) else {
        // 找不到对应要求不是「通过」，而是「无法判断是否齐全」——结论同样是不放行，
        // 但原因须可核对：缺要求与缺字段是两件事。
        return Some(Ineligible::RequirementMissing);
    };
    let object = match item.data.as_ref() {
        Some(Value::Object(map)) => map,
        // 结构阶段已拦下非对象；走到这里说明两边不一致，按不可理解处理而不是放行。
        _ => return Some(Ineligible::Structure(ItemRejection::DataNotUnderstandable)),
    };
    for field in &requirement.required_fields {
        match object.get(field) {
            None | Some(Value::Null) => return Some(Ineligible::MissingField(field.clone())),
            Some(Value::String(text)) if text.trim().is_empty() => {
                return Some(Ineligible::MissingField(field.clone()));
            }
            Some(Value::Array(items)) if items.is_empty() => {
                return Some(Ineligible::MissingField(field.clone()));
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery_package::{ResultItem, check_batch};
    use serde_json::json;

    fn requirement(item_type: &str, version: &str, fields: &[&str]) -> ItemRequirement {
        ItemRequirement {
            item_type: item_type.into(),
            schema_version: version.into(),
            required_fields: fields.iter().map(|field| field.to_string()).collect(),
        }
    }

    fn item(
        id: &str,
        item_type: &str,
        version: &str,
        data: Value,
        confidence: Option<Confidence>,
    ) -> ResultItem {
        ResultItem {
            item_id: id.into(),
            item_type: Some(item_type.into()),
            schema_version: Some(version.into()),
            data: Some(data),
            media: vec![],
            confidence,
        }
    }

    fn package(items: Vec<ResultItem>) -> DeliveryPackage {
        DeliveryPackage {
            caller_task_id: "task-07".into(),
            data_source_id: "ds-any".into(),
            source_id: "src-any".into(),
            source_url: "https://example.com/p".into(),
            resource_id: "res-1".into(),
            content_fingerprint: "sha256:abc".into(),
            snapshot_id: "snap-1".into(),
            delivered_at: "2026-11-30T10:00:00+08:00".into(),
            media: vec![],
            associations: vec![],
            items,
        }
    }

    // 07-03：结构通过且必要字段齐全才可标为已获取。
    #[test]
    fn complete_item_is_eligible() {
        let pkg = package(vec![item(
            "i1",
            "article",
            "1",
            json!({"title": "t", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"}),
            Some(Confidence::High),
        )]);
        let gate = gate(
            &pkg,
            &[requirement(
                "article",
                "1",
                &["title", "body", "publishedAt"],
            )],
        );
        assert_eq!(gate.items.len(), 1);
        assert!(gate.items[0].deliverable());
        assert!(gate.items[0].auto_passable());
        assert!(gate.has_deliverable());
    }

    // 07-05：必要字段缺失或为空，该项不得标为已获取。
    #[test]
    fn missing_or_empty_field_blocks() {
        let pkg = package(vec![
            item(
                "i1",
                "article",
                "1",
                json!({"body": "b", "publishedAt": "2026-11-01T00:00:00Z"}),
                None,
            ),
            item(
                "i2",
                "article",
                "1",
                json!({"title": "  ", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"}),
                None,
            ),
            item(
                "i3",
                "article",
                "1",
                json!({"title": null, "body": "b", "publishedAt": "2026-11-01T00:00:00Z"}),
                None,
            ),
        ]);
        let gate = gate(
            &pkg,
            &[requirement(
                "article",
                "1",
                &["title", "body", "publishedAt"],
            )],
        );
        for verdict in &gate.items {
            assert!(!verdict.deliverable(), "{} 不应可送达", verdict.item_id);
            assert!(matches!(verdict.reason, Some(Ineligible::MissingField(_))));
        }
        assert!(!gate.has_deliverable());
    }

    // 07-07：同批一项失败不拖累其他项。
    #[test]
    fn partial_failure_keeps_other_items() {
        let pkg = package(vec![
            item(
                "ok",
                "article",
                "1",
                json!({"title": "t", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"}),
                Some(Confidence::High),
            ),
            // 缺正文。
            item(
                "bad",
                "article",
                "1",
                json!({"title": "t", "publishedAt": "2026-11-01T00:00:00Z"}),
                None,
            ),
        ]);
        let gate = gate(
            &pkg,
            &[requirement(
                "article",
                "1",
                &["title", "body", "publishedAt"],
            )],
        );
        assert_eq!(gate.deliverable().len(), 1);
        assert_eq!(gate.deliverable()[0].item_id, "ok");
        assert_eq!(gate.rejected().len(), 1);
        assert_eq!(gate.rejected()[0].item_id, "bad");
    }

    // 07-09：确定程度不足仍可送达，但不得作为自动通过依据。
    #[test]
    fn low_confidence_is_deliverable_but_not_auto_passable() {
        let data = json!({"title": "t", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"});
        let requirement = requirement("article", "1", &["title", "body", "publishedAt"]);
        for confidence in [Some(Confidence::Medium), Some(Confidence::Low), None] {
            let pkg = package(vec![item("i1", "article", "1", data.clone(), confidence)]);
            let gate = gate(&pkg, std::slice::from_ref(&requirement));
            assert!(gate.items[0].deliverable(), "结构完整应可送达");
            assert!(!gate.items[0].auto_passable(), "确定程度不足不得自动通过");
        }
    }

    // 07-10：类型与字段清单完全来自使用方提交的要求，核心不认识任何具体类型。
    #[test]
    fn requirements_drive_the_check_not_a_hardcoded_type_list() {
        // 一个核心从未听说过的类型，只要使用方给出要求就按它判定。
        let pkg = package(vec![item(
            "i1",
            "invented-type",
            "v9",
            json!({"sku": "X1"}),
            Some(Confidence::High),
        )]);
        let loose = super::gate(&pkg, &[requirement("invented-type", "v9", &["sku"])]);
        assert!(loose.items[0].deliverable());

        // 同一份数据，换一套要求就判为缺字段——判定随要求变化，而非随类型名。
        let strict = super::gate(
            &pkg,
            &[requirement("invented-type", "v9", &["sku", "price"])],
        );
        assert!(!strict.items[0].deliverable());
    }

    // 缺少该类型该版本的要求时不得标为已获取：无法判断齐全，就不能放行。
    #[test]
    fn missing_requirement_blocks_eligibility() {
        let pkg = package(vec![item(
            "i1",
            "article",
            "1",
            json!({"anything": 1}),
            None,
        )]);
        let gate = gate(&pkg, &[]);
        assert!(!gate.items[0].deliverable());
        assert_eq!(gate.items[0].reason, Some(Ineligible::RequirementMissing));
    }

    // 结构阶段先拦：缺类型/版本或 data 不可理解时，不必再看数据要求。
    #[test]
    fn structure_failures_are_reported_as_structure() {
        let mut no_type = item("i1", "article", "1", json!({"title": "t"}), None);
        no_type.item_type = None;
        let pkg = package(vec![no_type]);
        let gate = gate(&pkg, &[requirement("article", "1", &["title"])]);
        assert!(matches!(
            gate.items[0].reason,
            Some(Ineligible::Structure(ItemRejection::MissingType))
        ));
    }

    // 07-06：无配图不得被当成缺少必要字段——媒体不在 `data` 必要字段里。
    #[test]
    fn media_is_not_a_required_data_field() {
        let pkg = package(vec![item(
            "i1",
            "article",
            "1",
            json!({"title": "t", "body": "b", "publishedAt": "2026-11-01T00:00:00Z"}),
            Some(Confidence::High),
        )]);
        assert!(pkg.media.is_empty());
        let gate = gate(
            &pkg,
            &[requirement(
                "article",
                "1",
                &["title", "body", "publishedAt"],
            )],
        );
        assert!(gate.items[0].deliverable(), "无配图不应被判为缺必要字段");
        // 交叉核对结构层：空媒体也不影响结构有效性。
        assert!(check_batch(&pkg).has_valid_items());
    }
}
