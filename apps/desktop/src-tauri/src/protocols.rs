//! Custom `ll-img` RAM-only image protocol (docs/06-Detailed-Design.md § 6.1).
//!
//! - Zero disk writes, zero Base64 IPC bloat.
//! - Per-room 128-bit random `<session_nonce>` rotated/cleared on room leave (wrong/stale nonce => 404).
//! - Platform-aware `imgBaseUrl`:
//!   - Windows WebView2: `http://ll-img.localhost/<nonce>`
//!   - macOS WKWebView:  `ll-img://localhost/<nonce>`
//! - Sets `X-LL-Thumb-Fallback: 1` when `/full` was evicted by the 150 MiB LRU cap and falls back to `/thumb`.

use ll_proto::Platform;
use ll_room::ChatStore;
use rand::rngs::OsRng;
use rand::RngCore;
use tauri::http::{header, HeaderName, HeaderValue, Response, StatusCode};

pub const HEADER_THUMB_FALLBACK: &str = "x-ll-thumb-fallback";

/// Generates a fresh 128-bit lowercase hex session nonce (32 chars).
pub fn generate_session_nonce() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Returns the platform-specific `imgBaseUrl` for the specified platform.
pub fn platform_img_base_url_for(platform: Platform, nonce: &str) -> String {
    match platform {
        Platform::Windows => format!("http://ll-img.localhost/{nonce}"),
        Platform::Macos => format!("ll-img://localhost/{nonce}"),
    }
}

/// Returns the compile-target `imgBaseUrl` (`http://ll-img.localhost/<nonce>` on Windows,
/// `ll-img://localhost/<nonce>` on macOS).
pub fn platform_img_base_url(nonce: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        platform_img_base_url_for(Platform::Windows, nonce)
    }
    #[cfg(not(target_os = "windows"))]
    {
        platform_img_base_url_for(Platform::Macos, nonce)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImgProtocolResponse {
    pub status: u16,
    pub content_type: String,
    pub thumb_fallback: bool,
    pub body: Vec<u8>,
}

impl ImgProtocolResponse {
    fn not_found() -> Self {
        Self {
            status: 404,
            content_type: "text/plain; charset=utf-8".to_owned(),
            thumb_fallback: false,
            body: b"not found".to_vec(),
        }
    }
}

/// Resolves `/<session_nonce>/<msg_id>/<thumb|full>` straight from in-memory `ChatStore`.
pub fn resolve_ll_img_request(
    uri_path: &str,
    active_nonce: Option<&str>,
    chat: &ChatStore,
) -> ImgProtocolResponse {
    let Some(expected_nonce) = active_nonce else {
        return ImgProtocolResponse::not_found();
    };

    let clean_path = uri_path.split('?').next().unwrap_or("");
    let segments: Vec<&str> = clean_path.trim_matches('/').split('/').collect();
    if segments.len() != 3 {
        return ImgProtocolResponse::not_found();
    }

    let (nonce, msg_id, variant) = (segments[0], segments[1], segments[2]);
    if nonce != expected_nonce || msg_id.is_empty() {
        return ImgProtocolResponse::not_found();
    }

    let read = match variant {
        "thumb" => chat.read_thumb(msg_id),
        "full" => chat.read_full_or_thumb(msg_id),
        _ => return ImgProtocolResponse::not_found(),
    };

    let Some(img) = read else {
        return ImgProtocolResponse::not_found();
    };

    ImgProtocolResponse {
        status: 200,
        content_type: img.mime,
        thumb_fallback: img.fell_back_to_thumb,
        body: img.bytes,
    }
}

/// Converts [`ImgProtocolResponse`] into a Tauri HTTP response with `Cache-Control: no-store`
/// and optional `X-LL-Thumb-Fallback: 1`.
pub fn build_http_response(resp: ImgProtocolResponse) -> Response<Vec<u8>> {
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::NOT_FOUND);
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, resp.content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");

    if resp.thumb_fallback {
        builder = builder.header(
            HeaderName::from_static(HEADER_THUMB_FALLBACK),
            HeaderValue::from_static("1"),
        );
    }

    builder.body(resp.body).unwrap_or_else(|_| {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Vec::new())
            .expect("empty 500 response")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_img_base_url_matches_windows_and_macos_spec() {
        assert_eq!(
            platform_img_base_url_for(Platform::Windows, "abc123"),
            "http://ll-img.localhost/abc123"
        );
        assert_eq!(
            platform_img_base_url_for(Platform::Macos, "abc123"),
            "ll-img://localhost/abc123"
        );
    }

    #[test]
    fn serves_thumb_full_fallback_and_rejects_wrong_or_rotated_nonce() {
        // Small RAM cap to trigger full-image eviction while keeping thumbnail
        let mut chat = ChatStore::with_ram_cap(900);
        chat.push_image(
            "m1".into(),
            "peerA".into(),
            1,
            "image/png".into(),
            1920,
            1080,
            vec![1, 2, 3],
            vec![9; 600],
            &[],
            false,
        )
        .unwrap();
        chat.push_image(
            "m2".into(),
            "peerA".into(),
            2,
            "image/webp".into(),
            1280,
            720,
            vec![4, 5, 6],
            vec![8; 600],
            &[],
            false,
        )
        .unwrap();

        let nonce1 = generate_session_nonce();
        assert_eq!(nonce1.len(), 32);

        // 1. Valid thumb
        let thumb = resolve_ll_img_request(&format!("/{nonce1}/m2/thumb"), Some(&nonce1), &chat);
        assert_eq!(thumb.status, 200);
        assert_eq!(thumb.content_type, "image/webp");
        assert!(!thumb.thumb_fallback);
        assert_eq!(thumb.body, vec![4, 5, 6]);

        // 2. Valid intact full image
        let full_ok = resolve_ll_img_request(&format!("/{nonce1}/m2/full"), Some(&nonce1), &chat);
        assert_eq!(full_ok.status, 200);
        assert!(!full_ok.thumb_fallback);
        assert_eq!(full_ok.body, vec![8; 600]);

        // 3. Evicted full image gracefully falls back to thumb with X-LL-Thumb-Fallback: 1
        let fallback = resolve_ll_img_request(&format!("/{nonce1}/m1/full"), Some(&nonce1), &chat);
        assert_eq!(fallback.status, 200);
        assert!(fallback.thumb_fallback);
        assert_eq!(fallback.body, vec![1, 2, 3]);
        let http_resp = build_http_response(fallback);
        assert_eq!(
            http_resp.headers().get(HEADER_THUMB_FALLBACK).unwrap(),
            "1"
        );

        // 4. Wrong nonce => 404
        let wrong = resolve_ll_img_request("/wrong-nonce/m2/thumb", Some(&nonce1), &chat);
        assert_eq!(wrong.status, 404);

        // 5. Rotated / cleared nonce => 404
        let nonce2 = generate_session_nonce();
        let rotated = resolve_ll_img_request(&format!("/{nonce1}/m2/thumb"), Some(&nonce2), &chat);
        assert_eq!(rotated.status, 404);
        let cleared = resolve_ll_img_request(&format!("/{nonce1}/m2/thumb"), None, &chat);
        assert_eq!(cleared.status, 404);
    }
}
