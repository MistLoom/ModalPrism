//! 统一的出站 HTTP。
//!
//! 模型、通知与工作流里的 HTTP 步骤共用：同一个超时语义、同一份代理设置，
//! 不各自新开一套请求参数。

use std::time::Duration;

use egress::ProxySetting;
use url::Url;

use crate::error::{Error, Result};

/// 一次出站请求的结果。
pub struct Reply {
    pub status: u16,
    pub body: String,
}

/// 是否跟随重定向。
///
/// 默认跟随，供模型端点与通知渠道使用——这类地址常有到 CDN 或区域节点的跳转。
/// 需要「把重定向本身当作结论」的调用（例如送达接收口：3xx 就是没接受）应显式
/// 关闭跟随，否则一次 302 被跟到最终 2xx 会被误判成送达成功。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redirects {
    Follow,
    Stop,
}

impl Reply {
    /// 2xx 视为成功，其余带上响应正文的片段。
    pub fn ok(self, what: &str) -> Result<String> {
        if (200..300).contains(&self.status) {
            Ok(self.body)
        } else {
            Err(Error::Remote(format!(
                "{what} 返回 {}: {}",
                self.status,
                clip(&self.body, 300)
            )))
        }
    }
}

pub async fn request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<String>,
    timeout: Duration,
    proxy: &ProxySetting,
) -> Result<Reply> {
    request_with(
        method,
        url,
        headers,
        body,
        timeout,
        proxy,
        Redirects::Follow,
    )
    .await
}

/// 同 [`request`]，但可指定是否跟随重定向。
pub async fn request_with(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<String>,
    timeout: Duration,
    proxy: &ProxySetting,
    redirects: Redirects,
) -> Result<Reply> {
    let parsed = Url::parse(url).map_err(|error| Error::invalid(format!("地址无效: {error}")))?;
    let policy = match redirects {
        Redirects::Follow => reqwest::redirect::Policy::limited(5),
        // 不跟随：把 3xx 原样返回，让调用方按自己的成功条件判断。
        Redirects::Stop => reqwest::redirect::Policy::none(),
    };
    let mut builder = reqwest::Client::builder().redirect(policy).timeout(timeout);
    if let Some(route) = egress::route(proxy, &parsed) {
        let item = reqwest::Proxy::all(route.url.as_str())
            .map_err(|error| Error::local(format!("上游代理不可用: {error}")))?;
        builder = builder.proxy(item);
    }
    let client = builder
        .build()
        .map_err(|error| Error::local(format!("请求器不可用: {error}")))?;
    let verb = reqwest::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
        .map_err(|_| Error::invalid(format!("方法无效: {method}")))?;
    let mut request = client.request(verb, parsed);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| Error::Remote(format!("请求失败: {error}")))?;
    let status = response.status().as_u16();
    let body = response
        .text()
        .await
        .map_err(|error| Error::Remote(format!("读取响应失败: {error}")))?;
    Ok(Reply { status, body })
}

pub fn clip(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::clip;

    #[test]
    fn clip_keeps_char_boundaries() {
        assert_eq!(clip("摘要内容", 2), "摘要…");
        assert_eq!(clip("短", 8), "短");
    }
}
