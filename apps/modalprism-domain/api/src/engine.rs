//! 可插拔的识别引擎。
//!
//! 「怎么把已保存原文变成结果项」是加工链路里唯一允许有多种答案的地方：
//! 默认引擎只做声明式抽取（不涉及模型，同一条原文两次加工得到同一结果），
//! 外部系统可以换成自带模型的引擎，而不改写加工、判定与送达的其余环节。
//!
//! 引擎的职责边界：给一份原文、一组类型声明，产出该条的加工结果。
//! 引擎不推进、不回退采集位置，也不决定「谁接收结果」——那两件事分别
//! 属于采集结算与送达层。

use async_trait::async_trait;

use crate::process::{ContentResult, ProcessInput, RawContent};

/// 识别引擎。
///
/// `produce` 对单条原文执行一次完整加工：按 `input.plans` 的每个类型声明
/// 产出结果项，组包并给出判定。实现必须遵守两条不变量：
///
/// 1. 只读已保存原文，不改写任何采集位置与已获取标记；
/// 2. 同一条原文、同一组声明，产出结果保持一致（需要模型参与时，
///    以声明里给出的字段说明为准，不引入声明之外的自由发挥）。
#[async_trait]
pub trait RecognitionEngine: Send + Sync {
    /// 引擎名，随操作记录写入，供追溯「这条结果是谁产出的」。
    fn name(&self) -> &str;

    /// 对一份已保存原文执行加工。
    async fn produce(&self, input: &ProcessInput, raw: &RawContent) -> ContentResult;
}

/// 默认引擎：纯声明式抽取。
///
/// 直接复用既有的 `assemble_declarative`，行为与抽象前完全一致；
/// 需要模型补齐的字段留在待审，不假装识别成功。
pub struct DeclarativeEngine;

#[async_trait]
impl RecognitionEngine for DeclarativeEngine {
    fn name(&self) -> &str {
        "declarative"
    }

    async fn produce(&self, input: &ProcessInput, raw: &RawContent) -> ContentResult {
        crate::process::assemble_declarative(input, raw)
    }
}

/// 当前生效的引擎。
///
/// 单引擎配置：后续要接入模型引擎时，在这里按配置选择实现，
/// 调用方（`process::run`）与测试不用改。
pub fn active() -> &'static dyn RecognitionEngine {
    &DeclarativeEngine
}
