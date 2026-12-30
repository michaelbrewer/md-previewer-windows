use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use comrak::nodes::{AstNode, ListType, NodeValue, TableAlignment};
use comrak::{parse_document, Arena, Options};

use crate::assets::STYLESHEET;
use crate::html_sanitizer::{
    canonical_inline_html, is_anchor_only_html, is_safe_html_id, sanitize_html_block, TagState,
};
use crate::local_assets::{
    resolve_safe_asset, resolve_safe_markdown_link, LocalImageAsset, ALLOWED_IMAGE_MIMES,
    LOCAL_IMAGE_ORIGIN, LOCAL_LINK_ORIGIN, MAX_IMAGES_PER_DOCUMENT, MAX_LINKS_PER_DOCUMENT,
};

#[derive(Debug, Clone)]
pub struct RenderedMarkdown {
    pub html: String,
    pub has_mermaid: bool,
    pub has_code_blocks: bool,
    pub has_copyable_code_blocks: bool,
    pub has_nav_bar: bool,
    pub local_images: HashMap<String, LocalImageAsset>,
    pub local_links: HashMap<String, PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct RenderOptions<'a> {
    pub title: &'a str,
    pub base_directory: Option<&'a Path>,
    pub link_root: Option<&'a Path>,
    pub can_go_back: bool,
}

impl<'a> RenderOptions<'a> {
    pub fn with_title(title: &'a str) -> Self {
        Self {
            title,
            ..Self::default()
        }
    }
}

/// Renders Markdown into a self-contained HTML document with strict CSP and offline image handling.
pub fn render(markdown: &str, opts: &RenderOptions<'_>) -> RenderedMarkdown {
    let title = if opts.title.is_empty() {
        "Markdown Preview"
    } else {
        opts.title
    };
    let stripped_bom = markdown.strip_prefix('\u{FEFF}').unwrap_or(markdown);
    let (front_matter, body_source) = extract_front_matter(stripped_bom);

    let mut comrak_opts = Options::default();
    comrak_opts.extension.strikethrough = true;
    comrak_opts.extension.table = true;
    comrak_opts.extension.autolink = true;
    comrak_opts.extension.tasklist = true;

    let arena = Arena::new();
    let root = parse_document(&arena, &body_source, &comrak_opts);

    let mut visitor = HtmlVisitor {
        base_directory: opts.base_directory,
        link_root: opts.link_root,
        has_mermaid: false,
        has_code_blocks: false,
        has_copyable_code_blocks: false,
        headings: Vec::new(),
        html_state: TagState::new(),
        local_images: HashMap::new(),
        local_links: HashMap::new(),
        slug_counts: HashMap::new(),
        local_image_counter: 0,
        local_link_counter: 0,
    };

    let mut body_html = visitor.visit(root);
    // Auto-close any unclosed allowed HTML tags in LIFO order so malformed HTML cannot break layout.
    body_html.push_str(&visitor.html_state.closing_tags_for_remaining());

    let front_matter_html = front_matter
        .as_deref()
        .map(render_front_matter)
        .unwrap_or_default();
    let toc_html = render_table_of_contents(&visitor.headings);
    let nav_bar_html = if opts.can_go_back {
        format!(
            "<header class=\"nav-bar\">\n\
             <button class=\"nav-back\" type=\"button\" aria-label=\"Go back\">← Back</button>\n\
             <span class=\"nav-title\">{}</span>\n\
             </header>\n",
            escape_html(title)
        )
    } else {
        String::new()
    };
    let body_class = if opts.can_go_back {
        " class=\"has-nav-bar\""
    } else {
        ""
    };

    let full_html = format!(
        "<!DOCTYPE html>\n\
         <html lang=\"en\">\n\
         <head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src {LOCAL_IMAGE_ORIGIN} data:; style-src 'unsafe-inline'; font-src data:;\">\n\
         <title>{escaped_title}</title>\n\
         <style>\n\
         {STYLESHEET}\n\
         </style>\n\
         </head>\n\
         <body{body_class}>\n\
         {nav_bar_html}<article class=\"markdown-body\">\n\
         {front_matter_html}{toc_html}{body_html}\n\
         </article>\n\
         </body>\n\
         </html>",
        escaped_title = escape_html(title),
    );

    RenderedMarkdown {
        html: full_html,
        has_mermaid: visitor.has_mermaid,
        has_code_blocks: visitor.has_code_blocks,
        has_copyable_code_blocks: visitor.has_copyable_code_blocks,
        has_nav_bar: opts.can_go_back,
        local_images: visitor.local_images,
        local_links: visitor.local_links,
    }
}

pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn slugify(text: &str) -> String {
    let mut slug = String::new();
    for ch in text.to_lowercase().chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch);
        } else if ch == ' ' {
            slug.push('-');
        }
    }
    if slug.is_empty() {
        "section".to_string()
    } else {
        slug
    }
}

// MARK: - Table of Contents

struct HeadingItem {
    level: u8,
    text: String,
    id: String,
}

fn render_table_of_contents(headings: &[HeadingItem]) -> String {
    // Only show collapsible TOC on longer documents with at least 3 headings.
    if headings.len() < 3 {
        return String::new();
    }
    let min_level = headings.iter().map(|h| h.level).min().unwrap_or(1);
    let mut items = String::new();
    for (idx, h) in headings.iter().enumerate() {
        if idx > 0 {
            items.push('\n');
        }
        let depth = h.level.saturating_sub(min_level).min(3);
        items.push_str(&format!(
            "<li class=\"toc-d{depth}\"><a href=\"#{}\">{}</a></li>",
            escape_html(&h.id),
            escape_html(&h.text)
        ));
    }
    format!(
        "<details class=\"toc\">\n\
         <summary>Contents ({})</summary>\n\
         <nav aria-label=\"Table of contents\">\n\
         <ul>\n\
         {items}\n\
         </ul>\n\
         </nav>\n\
         </details>\n",
        headings.len()
    )
}

// MARK: - YAML Front Matter

struct FrontMatterEntry {
    key: String,
    value: String,
}

struct PendingFrontMatterEntry {
    key: String,
    is_block: bool,
    value: String,
    list_items: Vec<String>,
    lines: Vec<String>,
}

impl PendingFrontMatterEntry {
    fn append_continuation(&mut self, trimmed: &str) {
        if !self.is_block
            && self.value.is_empty()
            && self.lines.is_empty()
            && trimmed.starts_with("- ")
        {
            let item = trimmed[2..].trim();
            if !item.is_empty() {
                self.list_items.push(item.to_string());
            }
        } else if let Some(last) = self.list_items.last_mut() {
            last.push(' ');
            last.push_str(trimmed);
        } else {
            self.lines.push(trimmed.to_string());
        }
    }

    fn finalize(self) -> Option<FrontMatterEntry> {
        let final_value = if !self.list_items.is_empty() {
            self.list_items.join(", ")
        } else if !self.lines.is_empty() {
            if self.value.is_empty() {
                self.lines.join(" ")
            } else {
                let mut parts = Vec::with_capacity(self.lines.len() + 1);
                parts.push(self.value);
                parts.extend(self.lines);
                parts.join(" ")
            }
        } else {
            self.value
        };

        if final_value.is_empty() {
            None
        } else {
            Some(FrontMatterEntry {
                key: self.key,
                value: final_value,
            })
        }
    }
}

fn is_block_scalar_indicator(val: &str) -> bool {
    matches!(val, "|" | ">" | "|-" | ">-" | "|+" | ">+")
}

fn extract_front_matter(source: &str) -> (Option<Vec<FrontMatterEntry>>, Cow<'_, str>) {
    if !source.starts_with("---\n") && !source.starts_with("---\r\n") {
        return (None, Cow::Borrowed(source));
    }

    let normalized = source.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return (None, Cow::Borrowed(source));
    };

    // Find the first closing `---` line (allowing trailing spaces/tabs).
    let mut offset = 0usize;
    let mut close_line_start = None;
    let mut body_start = None;

    while offset < rest.len() {
        let line_end = rest[offset..]
            .find('\n')
            .map(|i| offset + i)
            .unwrap_or(rest.len());
        let trimmed_line = rest[offset..line_end].trim_matches([' ', '\t']);
        if trimmed_line == "---" {
            close_line_start = Some(offset);
            body_start = Some(if line_end < rest.len() {
                line_end + 1
            } else {
                rest.len()
            });
            break;
        }
        if line_end == rest.len() {
            break;
        }
        offset = line_end + 1;
    }

    let (Some(close_start), Some(b_start)) = (close_line_start, body_start) else {
        return (None, Cow::Borrowed(source));
    };

    let yaml_block = &rest[..close_start];
    let mut pending: Vec<PendingFrontMatterEntry> = Vec::new();

    for raw_line in yaml_block.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if raw_line.starts_with(' ') || raw_line.starts_with('\t') || trimmed.starts_with("- ") {
            let Some(last) = pending.last_mut() else {
                return (None, Cow::Borrowed(source));
            };
            last.append_continuation(trimmed);
            continue;
        }
        let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
            return (None, Cow::Borrowed(source));
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        if key.is_empty() {
            return (None, Cow::Borrowed(source));
        }
        let is_block = is_block_scalar_indicator(val);
        pending.push(PendingFrontMatterEntry {
            key: key.to_string(),
            is_block,
            value: if is_block {
                String::new()
            } else {
                val.to_string()
            },
            list_items: Vec::new(),
            lines: Vec::new(),
        });
    }

    let entries: Vec<FrontMatterEntry> = pending.into_iter().filter_map(|p| p.finalize()).collect();
    if entries.is_empty() {
        return (None, Cow::Borrowed(source));
    }
    (Some(entries), Cow::Owned(rest[b_start..].to_string()))
}

fn render_front_matter(entries: &[FrontMatterEntry]) -> String {
    let mut rows = String::new();
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            rows.push('\n');
        }
        rows.push_str(&format!(
            "<tr><th>{}</th><td>{}</td></tr>",
            escape_html(&entry.key),
            escape_html(&entry.value)
        ));
    }
    format!(
        "<section class=\"front-matter\">\n\
         <table><tbody>\n\
         {rows}\n\
         </tbody></table>\n\
         </section>\n"
    )
}

// MARK: - AST Visitor

struct HtmlVisitor<'a> {
    base_directory: Option<&'a Path>,
    link_root: Option<&'a Path>,
    has_mermaid: bool,
    has_code_blocks: bool,
    has_copyable_code_blocks: bool,
    headings: Vec<HeadingItem>,
    html_state: TagState,
    local_images: HashMap<String, LocalImageAsset>,
    local_links: HashMap<String, PathBuf>,
    slug_counts: HashMap<String, usize>,
    local_image_counter: usize,
    local_link_counter: usize,
}

impl<'a> HtmlVisitor<'a> {
    fn visit<'b>(&mut self, node: &'b AstNode<'b>) -> String {
        let data = node.data.borrow();
        match &data.value {
            NodeValue::Document => {
                drop(data);
                self.visit_children(node)
            }
            NodeValue::Heading(heading) => {
                let level = heading.level.clamp(1, 6);
                drop(data);
                self.visit_heading(node, level)
            }
            NodeValue::Paragraph => {
                drop(data);
                let inner = self.visit_children(node);
                if is_anchor_only_html(&inner) {
                    format!("{}\n", inner.trim())
                } else {
                    format!("<p>{inner}</p>\n")
                }
            }
            NodeValue::Text(text) => escape_html(text),
            NodeValue::Emph(_) => {
                drop(data);
                format!("<em>{}</em>", self.visit_children(node))
            }
            NodeValue::Strong(_) => {
                drop(data);
                format!("<strong>{}</strong>", self.visit_children(node))
            }
            NodeValue::Strikethrough(_) => {
                drop(data);
                format!("<del>{}</del>", self.visit_children(node))
            }
            NodeValue::Code(code) => format!("<code>{}</code>", escape_html(&code.literal)),
            NodeValue::CodeBlock(cb) => {
                let info = cb.info.clone();
                let literal = cb.literal.clone();
                drop(data);
                self.visit_code_block(&info, &literal)
            }
            NodeValue::SoftBreak => "\n".to_string(),
            NodeValue::LineBreak => "<br>\n".to_string(),
            NodeValue::ThematicBreak(_) => "<hr>\n".to_string(),
            NodeValue::BlockQuote => {
                drop(data);
                if let Some(callout) = self.render_callout_if_matched(node) {
                    callout
                } else {
                    format!("<blockquote>\n{}</blockquote>\n", self.visit_children(node))
                }
            }
            NodeValue::List(list) => {
                let list_type = list.list_type;
                let start = list.start;
                let is_task = list.is_task_list
                    || node
                        .children()
                        .any(|c| matches!(c.data.borrow().value, NodeValue::TaskItem(_)));
                drop(data);
                let cls = if is_task { " class=\"task-list\"" } else { "" };
                match list_type {
                    ListType::Bullet => {
                        format!("<ul{cls}>\n{}</ul>\n", self.visit_children(node))
                    }
                    ListType::Ordered => {
                        let start_attr = if start == 1 {
                            String::new()
                        } else {
                            format!(" start=\"{start}\"")
                        };
                        format!(
                            "<ol{cls}{start_attr}>\n{}</ol>\n",
                            self.visit_children(node)
                        )
                    }
                }
            }
            NodeValue::Item(_) => {
                drop(data);
                format!("<li>{}</li>\n", self.visit_children(node))
            }
            NodeValue::TaskItem(task) => {
                let is_checked = task.symbol.is_some();
                drop(data);
                self.visit_task_item(node, is_checked)
            }
            NodeValue::Link(link) => {
                let url = link.url.clone();
                let title = link.title.clone();
                drop(data);
                self.visit_link(node, &url, &title)
            }
            NodeValue::Image(img) => {
                let url = img.url.clone();
                let title = img.title.clone();
                drop(data);
                self.visit_image(node, &url, &title)
            }
            NodeValue::Table(table) => {
                let alignments = table.alignments.clone();
                drop(data);
                self.visit_table(node, &alignments)
            }
            NodeValue::HtmlBlock(hb) => {
                let raw = hb.literal.clone();
                drop(data);
                if let Some(safe) = sanitize_html_block(&raw, &mut self.html_state) {
                    safe
                } else {
                    format!(
                        "<pre class=\"raw-html\"><code>{}</code></pre>\n",
                        escape_html(&raw)
                    )
                }
            }
            NodeValue::HtmlInline(hi) => {
                let raw = hi.clone();
                drop(data);
                if let Some(safe) = canonical_inline_html(&raw, &mut self.html_state) {
                    safe
                } else {
                    escape_html(&raw)
                }
            }
            _ => {
                drop(data);
                self.visit_children(node)
            }
        }
    }

    fn visit_children<'b>(&mut self, node: &'b AstNode<'b>) -> String {
        let mut out = String::new();
        for child in node.children() {
            out.push_str(&self.visit(child));
        }
        out
    }

    fn collect_plain_text<'b>(node: &'b AstNode<'b>, out: &mut String) {
        let data = node.data.borrow();
        match &data.value {
            NodeValue::Text(t) => out.push_str(t),
            NodeValue::Code(c) => out.push_str(&c.literal),
            NodeValue::SoftBreak | NodeValue::LineBreak => out.push(' '),
            _ => {
                drop(data);
                for child in node.children() {
                    Self::collect_plain_text(child, out);
                }
            }
        }
    }

    fn visit_heading<'b>(&mut self, node: &'b AstNode<'b>, level: u8) -> String {
        let mut raw_plain = String::new();
        Self::collect_plain_text(node, &mut raw_plain);
        let plain = raw_plain.trim().to_string();

        let base_slug = slugify(&plain);
        let count = *self.slug_counts.get(&base_slug).unwrap_or(&0);
        self.slug_counts.insert(base_slug.clone(), count + 1);
        let unique_id = if count == 0 {
            base_slug
        } else {
            format!("{base_slug}-{count}")
        };

        self.headings.push(HeadingItem {
            level,
            text: plain,
            id: unique_id.clone(),
        });

        let escaped_id = escape_html(&unique_id);
        let inner = self.visit_children(node);
        format!(
            "<h{level} id=\"{escaped_id}\">{inner}<a class=\"anchor\" href=\"#{escaped_id}\" aria-hidden=\"true\">#</a></h{level}>\n"
        )
    }

    fn visit_code_block(&mut self, info: &str, code: &str) -> String {
        // Take only the first whitespace-delimited token (e.g. `ts title="app.ts"` -> `ts`).
        let lang = info.split_whitespace().next().unwrap_or("");
        let escaped_code = escape_html(code);

        if lang.eq_ignore_ascii_case("mermaid") {
            self.has_mermaid = true;
            return format!(
                "<div class=\"mermaid-wrap\">\n<pre class=\"mermaid\">{escaped_code}</pre>\n</div>\n"
            );
        }

        self.has_copyable_code_blocks = true;
        let copy_button =
            "<button class=\"copy-btn\" type=\"button\" aria-label=\"Copy code\">Copy</button>";
        if lang.is_empty() {
            return format!(
                "<div class=\"code-block\">\n\
                 <div class=\"code-toolbar\">{copy_button}</div>\n\
                 <pre><code>{escaped_code}</code></pre>\n\
                 </div>\n"
            );
        }

        self.has_code_blocks = true;
        let escaped_lang = escape_html(lang);
        format!(
            "<div class=\"code-block\">\n\
             <div class=\"code-toolbar\"><span class=\"code-lang\">{escaped_lang}</span>{copy_button}</div>\n\
             <pre><code class=\"language-{escaped_lang}\">{escaped_code}</code></pre>\n\
             </div>\n"
        )
    }

    fn visit_task_item<'b>(&mut self, node: &'b AstNode<'b>, is_checked: bool) -> String {
        let checked_attr = if is_checked { " checked" } else { "" };
        let checkbox = format!("<input type=\"checkbox\" disabled{checked_attr}>");
        let mut inner = String::new();
        let mut inserted = false;

        for child in node.children() {
            let is_para = matches!(child.data.borrow().value, NodeValue::Paragraph);
            if !inserted && is_para {
                inner.push_str(&format!(
                    "<span class=\"task-row\">{checkbox}<span class=\"task-text\">{}</span></span>\n",
                    self.visit_children(child)
                ));
                inserted = true;
            } else {
                inner.push_str(&self.visit(child));
            }
        }
        if !inserted {
            inner = format!("<span class=\"task-row\">{checkbox}<span class=\"task-text\"></span></span>{inner}");
        }
        let state_class = if is_checked { " is-checked" } else { "" };
        format!("<li class=\"task-list-item{state_class}\">{inner}</li>\n")
    }

    fn visit_link<'b>(&mut self, node: &'b AstNode<'b>, url: &str, title: &str) -> String {
        let sanitized = sanitize_url(url);
        let href = self
            .resolve_local_link_if_applicable(&sanitized)
            .unwrap_or(sanitized);
        let title_attr = if title.is_empty() {
            String::new()
        } else {
            format!(" title=\"{}\"", escape_html(title))
        };
        format!(
            "<a href=\"{}\"{title_attr}>{}</a>",
            escape_html(&href),
            self.visit_children(node)
        )
    }

    fn resolve_local_link_if_applicable(&mut self, sanitized_href: &str) -> Option<String> {
        let base_dir = self.base_directory?;
        if self.local_link_counter >= MAX_LINKS_PER_DOCUMENT {
            return None;
        }
        let resolved = resolve_safe_markdown_link(sanitized_href, base_dir, self.link_root)?;
        self.local_link_counter += 1;
        let token = self.local_link_counter.to_string();
        self.local_links.insert(token.clone(), resolved.path);
        match resolved.fragment {
            Some(ref frag) if is_safe_html_id(frag) => {
                Some(format!("{LOCAL_LINK_ORIGIN}/doc/{token}#{frag}"))
            }
            _ => Some(format!("{LOCAL_LINK_ORIGIN}/doc/{token}")),
        }
    }

    fn visit_image<'b>(&mut self, node: &'b AstNode<'b>, url: &str, title: &str) -> String {
        let mut raw_alt = String::new();
        Self::collect_plain_text(node, &mut raw_alt);
        let alt_text = raw_alt.trim();
        let alt = escape_html(alt_text);
        let title_attr = if title.is_empty() {
            String::new()
        } else {
            format!(" title=\"{}\"", escape_html(title))
        };
        let raw = url.trim();

        if let Some(resolved_src) = self.resolve_image_source(raw) {
            return format!(
                "<img src=\"{}\" alt=\"{alt}\"{title_attr} loading=\"lazy\" decoding=\"async\">",
                escape_html(&resolved_src)
            );
        }

        render_image_placeholder(alt_text, raw)
    }

    fn resolve_image_source(&mut self, trimmed: &str) -> Option<String> {
        if trimmed.is_empty() {
            return None;
        }

        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("data:") {
            for mime in ALLOWED_IMAGE_MIMES {
                if lower.starts_with(&format!("data:{mime};")) {
                    return Some(trimmed.to_string());
                }
            }
            return None;
        }

        let sanitized = sanitize_url(trimmed);
        if sanitized == "#" {
            return None;
        }

        let sanitized_lower = sanitized.to_ascii_lowercase();
        if sanitized_lower.starts_with("http://") || sanitized_lower.starts_with("https://") {
            return None;
        }

        let base_dir = self.base_directory?;
        if self.local_image_counter >= MAX_IMAGES_PER_DOCUMENT {
            return None;
        }
        let asset = resolve_safe_asset(&sanitized, base_dir)?;
        self.local_image_counter += 1;
        let token = self.local_image_counter.to_string();
        self.local_images.insert(token.clone(), asset);
        Some(format!("{LOCAL_IMAGE_ORIGIN}/img/{token}"))
    }

    fn visit_table<'b>(&mut self, node: &'b AstNode<'b>, alignments: &[TableAlignment]) -> String {
        let mut head_html = String::new();
        let mut body_html = String::new();

        for row in node.children() {
            let is_header = match row.data.borrow().value {
                NodeValue::TableRow(ref r) => r.header,
                _ => continue,
            };
            let cell_tag = if is_header { "th" } else { "td" };
            let target = if is_header {
                &mut head_html
            } else {
                &mut body_html
            };
            target.push_str("<tr>\n");
            for (idx, cell) in row.children().enumerate() {
                let align = align_attr(alignments.get(idx).copied());
                target.push_str(&format!(
                    "<{cell_tag}{align}>{}</{cell_tag}>\n",
                    self.visit_children(cell)
                ));
            }
            target.push_str("</tr>\n");
        }

        format!(
            "<div class=\"table-wrap\"><table>\n\
             <thead>\n{head_html}</thead>\n\
             <tbody>\n{body_html}</tbody>\n\
             </table></div>\n"
        )
    }

    fn render_callout_if_matched<'b>(&mut self, block_quote: &'b AstNode<'b>) -> Option<String> {
        let children: Vec<&AstNode<'b>> = block_quote.children().collect();
        let first_para = *children.first()?;
        if !matches!(first_para.data.borrow().value, NodeValue::Paragraph) {
            return None;
        }
        let para_children: Vec<&AstNode<'b>> = first_para.children().collect();
        let first_node = *para_children.first()?;
        let first_text = match &first_node.data.borrow().value {
            NodeValue::Text(t) => t.to_string(),
            _ => return None,
        };

        const TYPES: &[(&str, &str, &str)] = &[
            ("[!NOTE]", "note", "Note"),
            ("[!TIP]", "tip", "Tip"),
            ("[!IMPORTANT]", "important", "Important"),
            ("[!WARNING]", "warning", "Warning"),
            ("[!CAUTION]", "caution", "Caution"),
        ];

        let trimmed = first_text.trim_matches([' ', '\t']);
        let upper = trimmed.to_ascii_uppercase();
        let (tag, cls, label) = TYPES
            .iter()
            .copied()
            .find(|(tag, _, _)| upper == *tag || upper.starts_with(&format!("{tag} ")))?;

        let remainder_text = trimmed[tag.len()..].trim_matches([' ', '\t']);
        let mut first_para_html = String::new();
        if !remainder_text.is_empty() {
            first_para_html.push_str(&escape_html(remainder_text));
        }
        for &node in &para_children[1..] {
            let is_break = matches!(
                node.data.borrow().value,
                NodeValue::SoftBreak | NodeValue::LineBreak
            );
            if first_para_html.is_empty() && is_break {
                continue;
            }
            first_para_html.push_str(&self.visit(node));
        }

        let mut body_html = String::new();
        if !first_para_html.trim().is_empty() {
            body_html.push_str(&format!("<p>{first_para_html}</p>\n"));
        }
        for &child in &children[1..] {
            body_html.push_str(&self.visit(child));
        }

        Some(format!(
            "<div class=\"callout callout-{cls}\">\n\
             <div class=\"callout-title\">{label}</div>\n\
             {body_html}</div>\n"
        ))
    }
}

fn align_attr(alignment: Option<TableAlignment>) -> &'static str {
    match alignment {
        Some(TableAlignment::Left) => " style=\"text-align:left\"",
        Some(TableAlignment::Center) => " style=\"text-align:center\"",
        Some(TableAlignment::Right) => " style=\"text-align:right\"",
        _ => "",
    }
}

/// Strict URL allowlist: permits `#fragment`, `http`, `https`, `mailto`, and relative paths.
/// Strips ASCII control characters first to defeat entity-encoded scheme bypasses (e.g. `java&#x09;script:`).
/// Rejects protocol-relative (`//`, `\\`, `/\`, `\/`) URLs and spoofed `.invalid` virtual hosts.
pub(crate) fn sanitize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "#".to_string();
    }

    let cleaned: String = trimmed
        .chars()
        .filter(|&ch| (ch as u32) > 0x1F && (ch as u32) != 0x7F)
        .collect();
    if cleaned.is_empty() {
        return "#".to_string();
    }

    if cleaned.starts_with('#') {
        return cleaned;
    }

    if cleaned.starts_with("//")
        || cleaned.starts_with("\\\\")
        || cleaned.starts_with("/\\")
        || cleaned.starts_with("\\/")
    {
        return "#".to_string();
    }

    let delim_idx = cleaned
        .find(['/', '\\', '?', '#'])
        .unwrap_or(cleaned.len());
    if let Some(colon_idx) = cleaned[..delim_idx].find(':') {
        let scheme = cleaned[..colon_idx].to_ascii_lowercase();
        if scheme == "mailto" {
            return cleaned;
        }
        if scheme == "http" || scheme == "https" {
            // Prevent Markdown authors from forging internal `*.invalid` preview/link/image URLs
            // (including backslash tricks such as `https:\\mdlink.invalid/doc/1`).
            if let Some(host) = extract_url_host(&cleaned) {
                let normalized_host = host.trim_end_matches('.').to_ascii_lowercase();
                if normalized_host == "invalid" || normalized_host.ends_with(".invalid") {
                    return "#".to_string();
                }
            }
            return cleaned;
        }
        return "#".to_string();
    }

    cleaned
}

fn extract_url_host(url: &str) -> Option<&str> {
    let (_, after_scheme) = url.split_once(':')?;
    let after_slashes = after_scheme.trim_start_matches(['/', '\\']);
    if after_slashes.len() == after_scheme.len() {
        return None;
    }
    let authority_end = after_slashes
        .find(['/', '\\', '?', '#'])
        .unwrap_or(after_slashes.len());
    let authority = &after_slashes[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once(']').map(|(ipv6, _)| ipv6)
    } else {
        Some(host_port.split_once(':').map(|(h, _)| h).unwrap_or(host_port))
    }
}

fn render_image_placeholder(alt_text: &str, raw_source: &str) -> String {
    let lower = raw_source.to_ascii_lowercase();
    let is_remote = lower.starts_with("http://") || lower.starts_with("https://");
    let label = if !alt_text.is_empty() {
        alt_text
    } else if is_remote {
        extract_url_host(raw_source).unwrap_or("Remote image")
    } else {
        raw_source
    };
    let clean_label = if label.is_empty() { "Image" } else { label };
    let hint = if is_remote {
        "Remote image blocked (offline mode)"
    } else {
        "Local image unavailable"
    };
    format!(
        "<span class=\"img-placeholder\" title=\"{}\">{}</span>",
        escape_html(hint),
        escape_html(clean_label)
    )
}
