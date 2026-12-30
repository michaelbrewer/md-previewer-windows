use std::collections::HashMap;
use std::path::PathBuf;

use markdown_core::{
    is_safe_html_id, LOCAL_IMAGE_ORIGIN, LOCAL_LINK_ORIGIN, PREVIEW_DOC_ORIGIN,
};
use serde::Deserialize;

/// Maximum depth of the in-preview Back navigation stack.
pub const MAX_HISTORY_DEPTH: usize = 50;

/// Navigation action decided for `WebView2::NavigationStarting`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavigationDecision {
    /// Allow the navigation inside WebView2 (current document URL, `#fragment` on it, or `about:blank`).
    Allow,
    /// Cancel and open a pre-validated local Markdown file in-preview.
    OpenLocalMarkdown {
        path: PathBuf,
        fragment: Option<String>,
    },
    /// Cancel and open an external `http:`, `https:`, or `mailto:` URL via `ShellExecuteW`.
    OpenExternal(String),
    /// Cancel silently.
    Cancel,
}

/// Request classification for `WebView2::WebResourceRequested`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceRequest {
    /// Serve the current in-memory rendered HTML document (`https://mdpreview.invalid/doc/<gen>`).
    CurrentDocument,
    /// Serve a pre-validated local image token (`https://mdlocal.invalid/img/<token>`).
    LocalImage { token: String },
    /// Leave non-network built-in schemes (`data:`, `about:`) untouched.
    PassThrough,
    /// Block any other request (`http:`, `https:`, `file:`, stale doc generation, unknown token).
    Block,
}

/// Messages posted by injected page scripts via `window.chrome.webview.postMessage(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "type")]
pub enum WebMessage {
    #[serde(rename = "mdReady")]
    Ready { generation: String },
    #[serde(rename = "mdCopy")]
    Copy { text: String },
    #[serde(rename = "mdBack")]
    Back,
}

/// Bounded navigation history stack for clicking through linked local `.md` files.
#[derive(Debug, Default)]
pub struct NavigationHistory {
    entries: Vec<PathBuf>,
}

impl NavigationHistory {
    pub fn push(&mut self, path: PathBuf) {
        self.entries.push(path);
        if self.entries.len() > MAX_HISTORY_DEPTH {
            let overflow = self.entries.len() - MAX_HISTORY_DEPTH;
            self.entries.drain(..overflow);
        }
    }

    pub fn pop(&mut self) -> Option<PathBuf> {
        self.entries.pop()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Builds the virtual document URL for generation `gen` (`https://mdpreview.invalid/doc/<gen>`).
pub fn preview_document_url(generation: u64) -> String {
    format!("{PREVIEW_DOC_ORIGIN}/doc/{generation}")
}

/// Classifies an incoming `WebResourceRequested` URI against the active load generation.
pub fn classify_resource_request(uri: &str, current_generation: u64) -> ResourceRequest {
    let without_fragment = uri.split('#').next().unwrap_or(uri);
    let lower = without_fragment.to_ascii_lowercase();

    if lower.starts_with("data:") || lower.starts_with("about:") {
        return ResourceRequest::PassThrough;
    }

    let expected_doc = preview_document_url(current_generation);
    if without_fragment == expected_doc {
        return ResourceRequest::CurrentDocument;
    }

    let img_prefix = format!("{LOCAL_IMAGE_ORIGIN}/img/");
    if let Some(rest) = without_fragment.strip_prefix(&img_prefix) {
        let token = rest.trim_matches('/');
        if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
            return ResourceRequest::LocalImage {
                token: token.to_string(),
            };
        }
    }

    ResourceRequest::Block
}

/// Extracts the normalized authority host from an `http:`/`https:` URL, treating `\` identically
/// to `/` to defeat Windows/Chromium backslash authority tricks (`https:\\host`, `https://host\path`).
fn extract_http_host(url: &str) -> Option<&str> {
    let (_, after_scheme) = url.split_once(':')?;
    let after_slashes = after_scheme.trim_start_matches(['/', '\\']);
    if after_slashes.len() == after_scheme.len() {
        return None;
    }
    let authority = after_slashes
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once(']').map(|(ipv6, _)| ipv6)
    } else {
        Some(host_port.split(':').next().unwrap_or(host_port))
    }
}

/// Decides how `NavigationStarting` should handle `uri`.
pub fn decide_navigation(
    uri: &str,
    current_generation: u64,
    local_links: &HashMap<String, PathBuf>,
) -> NavigationDecision {
    let trimmed = uri.trim();
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return NavigationDecision::Allow;
    }

    if trimmed.starts_with("//")
        || trimmed.starts_with("\\\\")
        || trimmed.starts_with("/\\")
        || trimmed.starts_with("\\/")
    {
        return NavigationDecision::Cancel;
    }

    let expected_doc = preview_document_url(current_generation);
    if trimmed == expected_doc {
        return NavigationDecision::Allow;
    }
    if let Some(frag) = trimmed.strip_prefix(&format!("{expected_doc}#")) {
        return if !frag.is_empty() {
            NavigationDecision::Allow
        } else {
            NavigationDecision::Cancel
        };
    }

    let link_prefix = format!("{LOCAL_LINK_ORIGIN}/doc/");
    if let Some(rest) = trimmed.strip_prefix(&link_prefix) {
        let (token_part, frag_part) = match rest.split_once('#') {
            Some((t, f)) => (t, Some(f)),
            None => (rest, None),
        };
        let token = token_part.trim_matches('/');
        if let Some(target_path) = local_links.get(token) {
            let fragment = frag_part
                .filter(|f| !f.is_empty() && is_safe_html_id(f))
                .map(str::to_string);
            return NavigationDecision::OpenLocalMarkdown {
                path: target_path.clone(),
                fragment,
            };
        }
        return NavigationDecision::Cancel;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mailto:") {
        return NavigationDecision::OpenExternal(trimmed.to_string());
    }
    if lower.starts_with("http:") || lower.starts_with("https:") {
        // Require standard `http://` or `https://` and never shell-open `.invalid` virtual hosts.
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            return NavigationDecision::Cancel;
        }
        if let Some(host) = extract_http_host(&lower) {
            let normalized = host.trim_end_matches('.');
            if normalized == "invalid" || normalized.ends_with(".invalid") {
                return NavigationDecision::Cancel;
            }
        } else {
            return NavigationDecision::Cancel;
        }
        return NavigationDecision::OpenExternal(trimmed.to_string());
    }

    NavigationDecision::Cancel
}

/// Parses a JSON payload received in WebView2 `WebMessageReceived`.
pub fn parse_web_message(json: &str) -> Option<WebMessage> {
    serde_json::from_str(json).ok()
}

/// Builds the JS statement that safely scrolls to an element ID.
pub fn scroll_to_fragment_script(fragment: &str) -> Option<String> {
    if fragment.is_empty() || !is_safe_html_id(fragment) {
        return None;
    }
    let literal = serde_json::to_string(fragment).ok()?;
    Some(format!("document.getElementById({literal})?.scrollIntoView();"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_virtual_resources_and_blocks_external_requests() {
        assert_eq!(
            classify_resource_request("https://mdpreview.invalid/doc/7", 7),
            ResourceRequest::CurrentDocument
        );
        assert_eq!(
            classify_resource_request("https://mdpreview.invalid/doc/7#intro", 7),
            ResourceRequest::CurrentDocument
        );
        // Stale generation is blocked.
        assert_eq!(
            classify_resource_request("https://mdpreview.invalid/doc/6", 7),
            ResourceRequest::Block
        );
        assert_eq!(
            classify_resource_request("https://mdlocal.invalid/img/12", 7),
            ResourceRequest::LocalImage {
                token: "12".to_string()
            }
        );
        assert_eq!(
            classify_resource_request("https://mdlocal.invalid/img/../secret", 7),
            ResourceRequest::Block
        );
        assert_eq!(
            classify_resource_request("https://example.com/tracker.png", 7),
            ResourceRequest::Block
        );
        assert_eq!(
            classify_resource_request("data:image/png;base64,AAAA", 7),
            ResourceRequest::PassThrough
        );
    }

    #[test]
    fn routes_document_fragments_local_links_and_external_urls() {
        let mut links = HashMap::new();
        links.insert("1".to_string(), PathBuf::from("/docs/guide.md"));

        assert_eq!(
            decide_navigation("https://mdpreview.invalid/doc/3", 3, &links),
            NavigationDecision::Allow
        );
        assert_eq!(
            decide_navigation("https://mdpreview.invalid/doc/3#install", 3, &links),
            NavigationDecision::Allow
        );
        assert_eq!(
            decide_navigation("https://mdpreview.invalid/doc/3#", 3, &links),
            NavigationDecision::Cancel
        );
        assert_eq!(
            decide_navigation("about:blank", 3, &links),
            NavigationDecision::Allow
        );
        assert_eq!(
            decide_navigation("https://mdlink.invalid/doc/1#install-steps", 3, &links),
            NavigationDecision::OpenLocalMarkdown {
                path: PathBuf::from("/docs/guide.md"),
                fragment: Some("install-steps".to_string()),
            }
        );
        assert_eq!(
            decide_navigation("https://mdlink.invalid/doc/99", 3, &links),
            NavigationDecision::Cancel
        );
        assert_eq!(
            decide_navigation("https://example.com/docs", 3, &links),
            NavigationDecision::OpenExternal("https://example.com/docs".to_string())
        );
        assert_eq!(
            decide_navigation("mailto:user@example.com", 3, &links),
            NavigationDecision::OpenExternal("mailto:user@example.com".to_string())
        );
        assert_eq!(
            decide_navigation("https://mdpreview.invalid/doc/2", 3, &links),
            NavigationDecision::Cancel
        );
        // Protocol-relative and backslash host spoofing are cancelled.
        assert_eq!(
            decide_navigation("//mdlink.invalid/doc/1", 3, &links),
            NavigationDecision::Cancel
        );
        assert_eq!(
            decide_navigation(r"https://mdlink.invalid\doc/1", 3, &links),
            NavigationDecision::Cancel
        );
        assert_eq!(
            decide_navigation(r"https:\\mdlink.invalid/doc/1", 3, &links),
            NavigationDecision::Cancel
        );
        assert_eq!(
            decide_navigation("file:///C:/Windows/win.ini", 3, &links),
            NavigationDecision::Cancel
        );
        assert_eq!(
            decide_navigation("javascript:alert(1)", 3, &links),
            NavigationDecision::Cancel
        );
    }

    #[test]
    fn parses_web_messages_and_caps_history() {
        assert_eq!(
            parse_web_message(r#"{"type":"mdReady","generation":"42"}"#),
            Some(WebMessage::Ready {
                generation: "42".to_string()
            })
        );
        assert_eq!(
            parse_web_message(r#"{"type":"mdCopy","text":"echo hi"}"#),
            Some(WebMessage::Copy {
                text: "echo hi".to_string()
            })
        );
        assert_eq!(
            parse_web_message(r#"{"type":"mdBack"}"#),
            Some(WebMessage::Back)
        );
        assert_eq!(parse_web_message(r#"{"type":"unknown"}"#), None);

        let mut hist = NavigationHistory::default();
        for i in 0..(MAX_HISTORY_DEPTH + 10) {
            hist.push(PathBuf::from(format!("doc-{i}.md")));
        }
        assert_eq!(hist.len(), MAX_HISTORY_DEPTH);
        assert_eq!(
            hist.pop(),
            Some(PathBuf::from(format!("doc-{}.md", MAX_HISTORY_DEPTH + 9)))
        );

        assert_eq!(
            scroll_to_fragment_script("install-steps").as_deref(),
            Some("document.getElementById(\"install-steps\")?.scrollIntoView();")
        );
        assert!(scroll_to_fragment_script("bad\"quote").is_none());
    }
}
