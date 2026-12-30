use crate::renderer::escape_html;

/// LIFO tag stack ensuring unclosed allowed HTML tags cannot break the surrounding layout.
#[derive(Debug, Clone, Default)]
pub struct TagState {
    stack: Vec<Tag>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    Anchor,
    Details,
    Div,
}

impl Tag {
    fn as_str(self) -> &'static str {
        match self {
            Tag::Anchor => "a",
            Tag::Details => "details",
            Tag::Div => "div",
        }
    }
}

impl TagState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&mut self, tag: Tag) {
        self.stack.push(tag);
    }

    pub fn close(&mut self, tag: Tag) -> bool {
        if let Some(idx) = self.stack.iter().rposition(|&t| t == tag) {
            self.stack.remove(idx);
            true
        } else {
            false
        }
    }

    pub fn closing_tags_for_remaining(&self) -> String {
        let mut out = String::new();
        for tag in self.stack.iter().rev() {
            out.push_str("</");
            out.push_str(tag.as_str());
            out.push_str(">\n");
        }
        out
    }
}

struct ParsedTag {
    name: String,
    attributes: Vec<(String, String)>,
}

impl ParsedTag {
    fn get(&self, key: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

fn is_html_whitespace(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{000C}')
}

/// Validates a strict HTML `id` / `name` / fragment identifier (`[A-Za-z0-9_.:-]+`).
pub fn is_safe_html_id(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-')
        })
}

/// Parses a strict HTML opening tag with quoted attributes (`name="value"` or `name='value'`).
/// Rejects nested `<`/`>`, duplicate attributes, unquoted/boolean attributes, or malformed syntax.
fn parse_opening_tag(trimmed: &str) -> Option<ParsedTag> {
    let inner = trimmed.strip_prefix('<')?.strip_suffix('>')?;
    if inner.is_empty() || inner.contains('<') || inner.contains('>') {
        return None;
    }

    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    let name_start = i;
    while i < len && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let tag_name = inner[name_start..i].to_ascii_lowercase();

    let mut attributes: Vec<(String, String)> = Vec::new();

    while i < len {
        let ws_start = i;
        while i < len && is_html_whitespace(bytes[i] as char) {
            i += 1;
        }
        if i == len {
            break;
        }
        if i == ws_start {
            return None;
        }

        let attr_start = i;
        if !bytes[i].is_ascii_alphabetic() {
            return None;
        }
        i += 1;
        while i < len
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
        {
            i += 1;
        }
        let attr_name = inner[attr_start..i].to_ascii_lowercase();
        if attributes.iter().any(|(k, _)| k == &attr_name) {
            return None;
        }

        while i < len && is_html_whitespace(bytes[i] as char) {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            return None;
        }
        i += 1;
        while i < len && is_html_whitespace(bytes[i] as char) {
            i += 1;
        }
        if i >= len || !matches!(bytes[i], b'"' | b'\'') {
            return None;
        }
        let quote = bytes[i];
        i += 1;
        let val_start = i;
        while i < len && bytes[i] != quote {
            i += 1;
        }
        if i >= len {
            return None;
        }
        let val = inner[val_start..i].to_string();
        attributes.push((attr_name, val));
        i += 1;
    }

    Some(ParsedTag {
        name: tag_name,
        attributes,
    })
}

/// Returns true when `html` contains only one or more empty canonical `<a id="..."></a>` anchors and whitespace.
pub fn is_anchor_only_html(html: &str) -> bool {
    let mut rest = html;
    let mut count = 0usize;
    loop {
        rest = rest.trim_start_matches(is_html_whitespace);
        if rest.is_empty() {
            return count > 0;
        }
        let Some(after_prefix) = rest.strip_prefix("<a id=\"") else {
            return false;
        };
        let Some(close_quote) = after_prefix.find('"') else {
            return false;
        };
        let id = &after_prefix[..close_quote];
        if !is_safe_html_id(id) {
            return false;
        }
        let after_quote = &after_prefix[close_quote + 1..];
        let Some(after_gt) = after_quote.strip_prefix('>') else {
            return false;
        };
        let after_ws = after_gt.trim_start_matches(is_html_whitespace);
        let Some(after_close) = after_ws.strip_prefix("</a>") else {
            return false;
        };
        rest = after_close;
        count += 1;
    }
}

/// Strict canonical tag allowlist for common GitHub README / docs HTML.
/// Returns `None` for anything outside the allowlist so the caller escapes it safely.
pub fn canonical_inline_html(raw: &str, state: &mut TagState) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("<!--") && trimmed.ends_with("-->") {
        return Some(String::new());
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "<br>" | "<br/>" | "<br />" => return Some("<br>".to_string()),
        "<kbd>" => return Some("<kbd>".to_string()),
        "</kbd>" => return Some("</kbd>".to_string()),
        "<sub>" => return Some("<sub>".to_string()),
        "</sub>" => return Some("</sub>".to_string()),
        "<sup>" => return Some("<sup>".to_string()),
        "</sup>" => return Some("</sup>".to_string()),
        "<summary>" => return Some("<summary>".to_string()),
        "</summary>" => return Some("</summary>".to_string()),
        "<details>" => {
            state.open(Tag::Details);
            return Some("<details>".to_string());
        }
        "<details open>" | "<details open=\"\">" | "<details open=\"open\">" => {
            state.open(Tag::Details);
            return Some("<details open>".to_string());
        }
        "</details>" => {
            return Some(if state.close(Tag::Details) {
                "</details>".to_string()
            } else {
                String::new()
            });
        }
        "</a>" => {
            return Some(if state.close(Tag::Anchor) {
                "</a>".to_string()
            } else {
                String::new()
            });
        }
        "</div>" => {
            return Some(if state.close(Tag::Div) {
                "</div>".to_string()
            } else {
                String::new()
            });
        }
        _ => {}
    }

    let tag = parse_opening_tag(trimmed)?;
    match tag.name.as_str() {
        "a" => {
            if tag.attributes.len() != 1 {
                return None;
            }
            let id = tag.get("id").or_else(|| tag.get("name"))?;
            if !is_safe_html_id(id) {
                return None;
            }
            state.open(Tag::Anchor);
            Some(format!("<a id=\"{}\">", escape_html(id)))
        }
        "div" => {
            if !tag
                .attributes
                .iter()
                .all(|(k, _)| matches!(k.as_str(), "id" | "class" | "align"))
            {
                return None;
            }
            let mut out = String::from("<div");
            if let Some(id) = tag.get("id") {
                if !is_safe_html_id(id) {
                    return None;
                }
                out.push_str(" id=\"");
                out.push_str(&escape_html(id));
                out.push('"');
            }
            if let Some(raw_align) = tag.get("align") {
                let align = raw_align.trim().to_ascii_lowercase();
                if !matches!(align.as_str(), "left" | "center" | "right") {
                    return None;
                }
                out.push_str(" class=\"align-");
                out.push_str(&align);
                out.push('"');
            }
            out.push('>');
            state.open(Tag::Div);
            Some(out)
        }
        _ => None,
    }
}

/// Handles common GitHub README / docs HTML blocks: strips `<!-- ... -->` comments and allows
/// canonical `<details>` / `<summary>` / `<br>` / `<kbd>` / `<sub>` / `<sup>` / `<a id|name>` / `<div>` tags.
/// Any other HTML tag causes the whole block to render safely escaped.
pub fn sanitize_html_block(raw: &str, state: &mut TagState) -> Option<String> {
    let stripped = strip_html_comments(raw);
    let saw_comment = stripped.len() != raw.len();
    if stripped.trim().is_empty() {
        return Some(String::new());
    }

    let mut output = String::new();
    let mut rest = stripped.as_str();
    let mut pending_state = state.clone();
    let mut saw_allowed_tag = false;

    while !rest.is_empty() {
        if rest.starts_with('<') {
            let close = rest.find('>')?;
            let tag = &rest[..=close];
            let canonical = canonical_inline_html(tag, &mut pending_state)?;
            saw_allowed_tag = true;
            output.push_str(&canonical);
            rest = &rest[close + 1..];
        } else {
            let next_tag = rest.find('<').unwrap_or(rest.len());
            output.push_str(&escape_html(&rest[..next_tag]));
            rest = &rest[next_tag..];
        }
    }

    if !saw_allowed_tag && !saw_comment {
        return None;
    }
    *state = pending_state;
    if output.trim().is_empty() {
        Some(String::new())
    } else {
        output.push('\n');
        Some(output)
    }
}

fn strip_html_comments(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after_open) = rest.strip_prefix("<!--") {
            if let Some(end_idx) = after_open.find("-->") {
                rest = &after_open[end_idx + 3..];
                continue;
            } else {
                // Unclosed comment: drop remainder rather than leaking raw markup.
                break;
            }
        }
        // `strip_prefix("<!--")` was None, so `find` cannot return 0 and always lands on a UTF-8 boundary.
        let next = rest.find("<!--").unwrap_or(rest.len());
        result.push_str(&rest[..next]);
        rest = &rest[next..];
    }
    result
}
