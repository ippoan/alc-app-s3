//! 短い HTTPS 要求 (blocking) の共通部。auth_link (auth-worker) と env (環境センサー) が使う。
//!
//! 応答は [`MAX_BODY`] までの文字列。firmware のような大きい本文は流し込みで受ける
//! [`crate::ota`] が別に持つ。**TLS のハンドシェイクが呼び出しスレッドのスタックを使う**
//! ので、スレッドは 20KB を確保すること。

use anyhow::{Context, Result};
use esp_idf_svc::http::client::{Configuration, EspHttpConnection};
use esp_idf_svc::http::Method;

const TIMEOUT_S: u64 = 15;
/// 応答本文の上限 (想定外の巨大応答でヒープを食わないため)
const MAX_BODY: usize = 8 * 1024;

/// 要求を 1 回送り、(HTTP status, 本文) を返す。`bearer` があれば Authorization に、
/// `json` があれば JSON の本文にする。非 2xx でも Ok で返す (解釈は呼び出し側)
pub fn request(
    method: Method,
    url: &str,
    bearer: Option<&str>,
    json: Option<&str>,
) -> Result<(u16, String)> {
    let mut conn = EspHttpConnection::new(&Configuration {
        crt_bundle_attach: Some(esp_idf_svc::sys::esp_crt_bundle_attach),
        timeout: Some(core::time::Duration::from_secs(TIMEOUT_S)),
        ..Default::default()
    })
    .context("HTTP 接続の初期化に失敗")?;

    let auth = bearer.map(|b| format!("Bearer {b}"));
    let len = json.map(|b| b.len().to_string());
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(auth) = &auth {
        headers.push(("Authorization", auth));
    }
    if let Some(len) = &len {
        headers.push(("Content-Type", "application/json"));
        headers.push(("Content-Length", len));
    }
    conn.initiate_request(method, url, &headers)
        .context("リクエスト送信に失敗")?;
    if let Some(body) = json {
        conn.write_all(body.as_bytes()).context("本文送信に失敗")?;
    }
    conn.initiate_response().context("応答受信に失敗")?;

    let status = conn.status();
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let n = conn.read(&mut buf).context("本文読み出しに失敗")?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        anyhow::ensure!(out.len() <= MAX_BODY, "応答が大きすぎます");
    }
    Ok((status, String::from_utf8_lossy(&out).into_owned()))
}
