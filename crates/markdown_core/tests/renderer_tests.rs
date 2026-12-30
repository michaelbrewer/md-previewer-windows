use std::fs;
use std::io::Cursor;
use std::path::PathBuf;

use image::{ImageBuffer, ImageFormat, Rgb};
use markdown_core::{
    decode_markdown_bytes, load_image_data, mermaid_init_script, read_markdown_from_path,
    read_markdown_from_reader, render, resolve_safe_asset, RenderOptions, LOCAL_IMAGE_ORIGIN,
    LOCAL_LINK_ORIGIN, MAX_FILE_BYTES, MAX_SVG_BYTES,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "md-previewer-win-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn renders_gfm_elements_front_matter_and_read_only_checklists() {
    let md = r#"---
title: Spec
# comment line ignored
author: Alice
---

# Hello

*Italic*, **bold**, ~~strike~~, and `inline`.

- [x] Done
- [ ] Todo
  - [x] Nested done

3. Third item
4. Fourth item

Zero-based list:

0. Zero item
1. One item

| Left | Center | Right |
| :--- | :---: | ---: |
| A | B | 1 |

```swift title="Example.swift"
let x = 1 < 2
```
"#;

    let result = render(md, &RenderOptions::with_title("spec.md"));
    assert!(!result.has_mermaid);
    assert!(result.has_code_blocks);
    assert!(result.has_copyable_code_blocks);
    assert!(result.html.contains("<section class=\"front-matter\">"));
    assert!(result.html.contains("<th>title</th><td>Spec</td>"));
    assert!(result.html.contains("<th>author</th><td>Alice</td>"));
    assert!(!result.html.contains("comment line ignored"));
    assert!(result.html.contains("<h1 id=\"hello\">Hello"));
    assert!(result.html.contains("<em>Italic</em>"));
    assert!(result.html.contains("<strong>bold</strong>"));
    assert!(result.html.contains("<del>strike</del>"));
    assert!(result.html.contains("<code>inline</code>"));
    assert!(result.html.contains("<input type=\"checkbox\" disabled checked>"));
    assert!(result.html.contains("<input type=\"checkbox\" disabled>"));
    assert!(result.html.contains("class=\"task-list-item is-checked\""));
    assert!(result.html.contains("<ol start=\"3\">"));
    assert!(result.html.contains("<ol start=\"0\">"));
    assert!(result.html.contains("style=\"text-align:left\""));
    assert!(result.html.contains("style=\"text-align:center\""));
    assert!(result.html.contains("style=\"text-align:right\""));
    assert!(result.html.contains("<span class=\"code-lang\">swift</span>"));
    assert!(result.html.contains("class=\"language-swift\""));
    assert!(result.html.contains("class=\"copy-btn\""));
    assert!(result.html.contains("let x = 1 &lt; 2"));
}

#[test]
fn renders_collapsible_toc_and_deduplicated_heading_slugs() {
    let md = "# Overview\n\n## Setup\n\n## Setup\n\n### Deep Dive\n";
    let result = render(md, &RenderOptions::default());
    assert!(result.html.contains("<details class=\"toc\">"));
    assert!(result.html.contains("<summary>Contents (4)</summary>"));
    assert!(result.html.contains("id=\"overview\""));
    assert!(result.html.contains("id=\"setup\""));
    assert!(result.html.contains("id=\"setup-1\""));
    assert!(result.html.contains("id=\"deep-dive\""));
    assert!(result.html.contains("href=\"#setup-1\""));

    let short = render("# Only One\n\n## Two\n", &RenderOptions::default());
    assert!(!short.html.contains("<details class=\"toc\">"));
}

#[test]
fn renders_safe_github_html_strips_comments_and_escapes_unsafe_tags() {
    let md = r#"<!-- markdownlint-disable MD033 -->

Press <kbd>Space</kbd> for H<sub>2</sub>O<sup>2</sup><br/>next line.

<details>
<summary>Expand me</summary>

Inside details.

</details>

<details onclick="alert(1)"><summary>Bad attr</summary></details>
"#;

    let result = render(md, &RenderOptions::default());
    assert!(!result.html.contains("markdownlint-disable"));
    assert!(result.html.contains("<kbd>Space</kbd>"));
    assert!(result.html.contains("H<sub>2</sub>O<sup>2</sup><br>next line."));
    assert!(result.html.contains("<details>\n<summary>Expand me</summary>"));
    assert!(result.html.contains("</details>"));
    assert!(result
        .html
        .contains("&lt;details onclick=&quot;alert(1)&quot;&gt;"));
}

#[test]
fn auto_closes_unclosed_details_tags() {
    let md = "<details>\n<summary>Never closed</summary>\n\nStill inside.\n";
    let result = render(md, &RenderOptions::default());
    assert!(result.html.contains("<details>"));
    assert!(result.html.contains("<p>Still inside.</p>\n</details>"));
}

#[test]
fn renders_safe_anchor_tags_and_escapes_unsafe_anchors() {
    let md = r#"<a id="what-is-a-support-bundle"></a>

## Bundle contents

<a name="legacy"></a>

<a id='single-quote_1.2:a'></a>

Inline <a id="mid"></a>text.

<a id="ok" href="javascript:alert(1)">bad</a>

<a onclick="alert(1)">bad2</a>

<a id="has space"></a>

<a id="dangling">
"#;

    let result = render(md, &RenderOptions::default());
    assert!(result
        .html
        .contains("<a id=\"what-is-a-support-bundle\"></a>\n<h2 id=\"bundle-contents\">"));
    assert!(!result
        .html
        .contains("<p><a id=\"what-is-a-support-bundle\"></a></p>"));
    assert!(result.html.contains("<a id=\"legacy\"></a>\n"));
    assert!(result.html.contains("<a id=\"single-quote_1.2:a\"></a>\n"));
    assert!(result.html.contains("<p>Inline <a id=\"mid\"></a>text.</p>"));
    assert!(!result
        .html
        .contains("&lt;a id=&quot;what-is-a-support-bundle&quot;"));
    assert!(!result.html.contains("&lt;a name=&quot;legacy&quot;"));
    assert!(result
        .html
        .contains("&lt;a id=&quot;ok&quot; href=&quot;javascript:alert(1)&quot;&gt;"));
    assert!(result
        .html
        .contains("&lt;a onclick=&quot;alert(1)&quot;&gt;"));
    assert!(result
        .html
        .contains("&lt;a id=&quot;has space&quot;&gt;"));
    assert!(result.html.contains("<a id=\"dangling\">"));
    assert!(result.html.contains("</a>\n\n</article>"));

    let unmatched = render("Hello</a>world", &RenderOptions::default());
    assert!(!unmatched.html.contains("</a>"));
}

#[test]
fn renders_safe_structural_divs_and_escapes_unsafe_divs() {
    let md = r#"<div class="cards">

- One
- Two

</div>

<div align="center">

Centered copy.

</div>

<div id="sec" class="external-class" align="RIGHT">

Section body.

</div>

<div onclick="alert(1)">bad click</div>

<div style="position:fixed">bad style</div>

<div data-x="1">bad data</div>

<div align="justify">bad align</div>

<div id="has space">bad id</div>

<div id="unclosed">

Still open.
"#;

    let result = render(md, &RenderOptions::default());
    assert!(result.html.contains("<div>\n\n<ul>"));
    assert!(!result.html.contains("cards"));
    assert!(!result.html.contains("external-class"));
    assert!(result.html.contains("<div class=\"align-center\">"));
    assert!(result
        .html
        .contains("<div id=\"sec\" class=\"align-right\">"));
    assert!(result.html.contains(".align-center { text-align: center; }"));
    assert!(result
        .html
        .contains("&lt;div onclick=&quot;alert(1)&quot;&gt;"));
    assert!(result
        .html
        .contains("&lt;div style=&quot;position:fixed&quot;&gt;"));
    assert!(result
        .html
        .contains("&lt;div data-x=&quot;1&quot;&gt;"));
    assert!(result
        .html
        .contains("&lt;div align=&quot;justify&quot;&gt;"));
    assert!(result
        .html
        .contains("&lt;div id=&quot;has space&quot;&gt;"));
    assert!(result.html.contains("<div id=\"unclosed\">"));
    assert!(result
        .html
        .contains("<p>Still open.</p>\n</div>\n\n</article>"));

    // Nested unclosed tags auto-close in LIFO order.
    let nested = render(
        "<details>\n<summary>S</summary>\n\n<div>\n\nBody",
        &RenderOptions::default(),
    );
    assert!(nested
        .html
        .contains("<p>Body</p>\n</div>\n</details>\n\n</article>"));

    // Unmatched closing </div> is dropped, not emitted raw.
    let unmatched = render("</div>\n\nHello", &RenderOptions::default());
    assert!(!unmatched.html.contains("</div>"));
    assert!(!unmatched.html.contains("raw-html"));
}

#[test]
fn front_matter_handles_bom_crlf_and_ignores_plain_horizontal_rule() {
    let hr_doc = "---\n\nNot front matter.\n\n---\n";
    let hr_result = render(hr_doc, &RenderOptions::default());
    assert!(!hr_result.html.contains("<section class=\"front-matter\">"));
    assert!(hr_result.html.contains("<hr>"));

    let bom_crlf = "\u{FEFF}---\r\ntitle: BOM\r\n---   \r\n\r\n# Body\r\n";
    let bom_result = render(bom_crlf, &RenderOptions::default());
    assert!(bom_result.html.contains("<th>title</th><td>BOM</td>"));
    assert!(bom_result.html.contains("<h1 id=\"body\">Body"));
}

#[test]
fn front_matter_parses_lists_multiline_scalars_and_drops_empty_keys() {
    let md = r#"---
title: Guide
tags:
  - rust
  - windows
description: >
  Line one
  Line two
notes: |-
  Alpha
  Beta
summary: Run build.ps1
  - fast
authors:
  - name: Alice
    role: Maintainer
  - name: Bob
empty:
empty_block: >
---

# Body
"#;

    let result = render(md, &RenderOptions::default());
    assert!(result.html.contains("<th>title</th><td>Guide</td>"));
    assert!(result.html.contains("<th>tags</th><td>rust, windows</td>"));
    assert!(result
        .html
        .contains("<th>description</th><td>Line one Line two</td>"));
    assert!(result.html.contains("<th>notes</th><td>Alpha Beta</td>"));
    assert!(result
        .html
        .contains("<th>summary</th><td>Run build.ps1 - fast</td>"));
    assert!(result
        .html
        .contains("<th>authors</th><td>name: Alice role: Maintainer, name: Bob</td>"));
    assert!(!result.html.contains("<th>empty</th>"));
    assert!(!result.html.contains("<th>empty_block</th>"));
    assert!(result.html.contains("<h1 id=\"body\">Body"));

    let leading_list = "---\n- one\n- two\n---\n";
    let leading_result = render(leading_list, &RenderOptions::default());
    assert!(!leading_result
        .html
        .contains("<section class=\"front-matter\">"));
}

#[test]
fn renders_all_github_callouts_including_hard_line_break_after_tag() {
    let md = "> [!NOTE]  \n> A note after hard break.\n\n\
              > [!TIP]\n> A tip.\n\n\
              > [!IMPORTANT]\n> Important info.\n\n\
              > [!WARNING]\n> Watch out.\n\n\
              > [!CAUTION]\n> Danger zone.\n\n\
              > Ordinary quote.\n";

    let result = render(md, &RenderOptions::default());
    assert!(result
        .html
        .contains("<div class=\"callout-title\">Note</div>\n<p>A note after hard break.</p>"));
    assert!(result.html.contains("class=\"callout callout-tip\""));
    assert!(result.html.contains("class=\"callout callout-important\""));
    assert!(result.html.contains("class=\"callout callout-warning\""));
    assert!(result.html.contains("class=\"callout callout-caution\""));
    assert!(result
        .html
        .contains("<blockquote>\n<p>Ordinary quote.</p>\n</blockquote>"));
}

#[test]
fn flags_mermaid_copyable_and_highlightable_code_blocks_independently() {
    let mermaid_only = "```MERMAID\nflowchart LR\n  A[Line 1<br/>Line 2] --> B[(DB)]\n```\n";
    let mermaid_result = render(mermaid_only, &RenderOptions::default());
    assert!(mermaid_result.has_mermaid);
    assert!(!mermaid_result.has_code_blocks);
    assert!(!mermaid_result.has_copyable_code_blocks);
    assert!(mermaid_result.html.contains("<div class=\"mermaid-wrap\">"));
    assert!(mermaid_result
        .html
        .contains("A[Line 1&lt;br/&gt;Line 2] --&gt; B[(DB)]"));

    let unlabeled_code = "```\nplain log line\n```\n";
    let unlabeled_result = render(unlabeled_code, &RenderOptions::default());
    assert!(!unlabeled_result.has_code_blocks);
    assert!(unlabeled_result.has_copyable_code_blocks);
    assert!(!unlabeled_result.has_mermaid);
    assert!(unlabeled_result.html.contains("class=\"copy-btn\""));
}

#[test]
fn blocks_entity_encoded_unsafe_and_spoofed_virtual_urls() {
    let md = r#"<script>alert(1)</script>

Inline <b>tag</b> here.

[js](javascript:alert(1))
[ent](java&#x09;script:alert(1))
[vb](vbscript:msgbox(1))
[file](file:///C:/Windows/win.ini)
[data](data:text/html,<script>x</script>)
[spoof1](https://mdlink.invalid/doc/1)
[spoof2](https://MDLOCAL.INVALID./img/1)
[spoof3](https://mdpreview.invalid/doc/1)
[spoof4](//mdlink.invalid/doc/1)
[spoof5](https://mdlink.invalid\doc/1)
[spoof6](https:\\mdlink.invalid/doc/1)
[ctrl](https://exa&#x09;mple.com/ok)
[mail](mailto:hi@example.com)
[anchor](#section-1)
[safe](https://example.com "Example")
"#;

    let result = render(md, &RenderOptions::default());
    assert!(result.html.contains(
        "default-src 'none'; img-src https://mdlocal.invalid data:; style-src 'unsafe-inline'; font-src data:;"
    ));
    assert!(!result.html.contains("<script>"));
    assert!(result.html.contains("&lt;script&gt;"));
    assert!(result.html.contains("&lt;b&gt;tag&lt;/b&gt;"));
    assert!(!result.html.contains("javascript:"));
    assert!(!result.html.contains("java\tscript:"));
    assert!(!result.html.contains("vbscript:"));
    assert!(!result.html.contains("file:///"));
    assert!(!result.html.contains("data:text/html"));
    assert!(result.html.contains("<a href=\"#\">spoof1</a>"));
    assert!(result.html.contains("<a href=\"#\">spoof2</a>"));
    assert!(result.html.contains("<a href=\"#\">spoof3</a>"));
    assert!(result.html.contains("<a href=\"#\">spoof4</a>"));
    assert!(result.html.contains("<a href=\"#\">spoof5</a>"));
    assert!(result.html.contains("<a href=\"#\">spoof6</a>"));
    assert!(result.html.contains("href=\"https://example.com/ok\""));
    assert!(result.html.contains("href=\"mailto:hi@example.com\""));
    assert!(result.html.contains("href=\"#section-1\""));
    assert!(result
        .html
        .contains("href=\"https://example.com\" title=\"Example\""));
}

#[test]
fn registers_safe_local_images_and_renders_placeholders_for_remote_or_blocked_images() {
    let temp = TempDir::new("img");
    let outside = TempDir::new("img-outside");

    let img_path = temp.path().join("my pixel.png");
    fs::write(&img_path, [0x89, 0x50, 0x4E, 0x47]).unwrap();

    let svg_path = temp.path().join("diagram.svg");
    fs::write(
        &svg_path,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"></svg>",
    )
    .unwrap();

    let secret_path = outside.path().join("secret.png");
    fs::write(&secret_path, [0x89, 0x50, 0x4E, 0x47]).unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret_path, temp.path().join("escape.png")).unwrap();

    let md = "![ok](my%20pixel.png#gh-dark-mode-only)\n\
              ![vec](diagram.svg)\n\
              ![sym](escape.png)\n\
              ![nope](../etc/passwd)\n\
              ![drive](C:/Windows/test.png)\n\
              ![badge](https://img.shields.io/badge/build-passing-brightgreen)\n\
              ![](https://cdn.example.com/pixel.png)\n\
              ![js](javascript:alert(1))\n";

    let opts = RenderOptions {
        base_directory: Some(temp.path()),
        ..RenderOptions::default()
    };
    let result = render(md, &opts);

    assert_eq!(result.local_images.len(), 2);
    assert_eq!(result.local_images["1"].mime, "image/png");
    assert_eq!(result.local_images["2"].mime, "image/svg+xml");
    assert!(result.html.contains(&format!(
        "src=\"{LOCAL_IMAGE_ORIGIN}/img/1\" alt=\"ok\" loading=\"lazy\" decoding=\"async\""
    )));
    assert!(result.html.contains(&format!(
        "src=\"{LOCAL_IMAGE_ORIGIN}/img/2\" alt=\"vec\" loading=\"lazy\" decoding=\"async\""
    )));
    assert!(!result.html.contains("src=\"https://img.shields.io"));
    assert!(!result.html.contains("javascript:"));
    assert!(result.html.contains(
        "class=\"img-placeholder\" title=\"Remote image blocked (offline mode)\">badge</span>"
    ));
    assert!(result.html.contains(
        "class=\"img-placeholder\" title=\"Remote image blocked (offline mode)\">cdn.example.com</span>"
    ));
    assert!(result
        .html
        .contains("class=\"img-placeholder\" title=\"Local image unavailable\">sym</span>"));
    assert!(result
        .html
        .contains("class=\"img-placeholder\" title=\"Local image unavailable\">drive</span>"));
}

#[test]
fn downscales_oversized_raster_images_to_max_pixel_size() {
    let temp = TempDir::new("downscale");
    let big_path = temp.path().join("large.png");

    let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_pixel(2400, 1200, Rgb([50, 100, 200]));
    img.save_with_format(&big_path, ImageFormat::Png).unwrap();

    let asset = resolve_safe_asset("large.png", temp.path()).expect("asset should resolve");
    let (data, mime) = load_image_data(&asset).expect("image should load and downscale");
    assert_eq!(mime, "image/jpeg");

    let dims = image::ImageReader::new(Cursor::new(&data))
        .with_guessed_format()
        .unwrap()
        .into_dimensions()
        .unwrap();
    assert_eq!(dims, (1920, 960));
}

#[test]
fn resolve_safe_asset_rejects_empty_oversized_svg_and_directory() {
    let temp = TempDir::new("asset-limits");

    fs::write(temp.path().join("empty.png"), []).unwrap();
    assert!(resolve_safe_asset("empty.png", temp.path()).is_none());

    fs::write(
        temp.path().join("huge.svg"),
        vec![b' '; (MAX_SVG_BYTES + 1) as usize],
    )
    .unwrap();
    assert!(resolve_safe_asset("huge.svg", temp.path()).is_none());

    fs::create_dir(temp.path().join("dir.png")).unwrap();
    assert!(resolve_safe_asset("dir.png", temp.path()).is_none());
}

#[test]
fn resolves_safe_relative_markdown_links_and_blocks_escapes_or_non_markdown() {
    let root = TempDir::new("links-root");
    let outside = TempDir::new("links-outside");
    let sub_dir = root.path().join("docs").join("sub");
    fs::create_dir_all(&sub_dir).unwrap();

    fs::write(sub_dir.join("foo.md"), "# Foo").unwrap();
    fs::write(root.path().join("docs").join("guide.md"), "# Guide").unwrap();
    fs::write(root.path().join("docs").join("LICENSE"), "MIT").unwrap();
    fs::write(outside.path().join("secret.md"), "# Secret").unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(
        outside.path().join("secret.md"),
        sub_dir.join("escape.md"),
    )
    .unwrap();

    let outside_name = outside.path().file_name().unwrap().to_string_lossy();
    let md = format!(
        "- [Foo](foo.md)\n\
         - [Guide](../guide.md#install-steps)\n\
         - [Missing](nope.md)\n\
         - [License](../LICENSE)\n\
         - [Escape](escape.md)\n\
         - [ParentEscape](../../../{outside_name}/secret.md)\n\
         - [Injected](https://mdlink.invalid/doc/1)\n\
         - [External](https://github.com/michaelbrewer/md-previewer-windows/blob/main/LICENSE)\n"
    );

    let result = render(
        &md,
        &RenderOptions {
            title: "sub.md",
            base_directory: Some(&sub_dir),
            link_root: Some(root.path()),
            can_go_back: true,
        },
    );

    assert!(result.has_nav_bar);
    assert!(result.html.contains("<header class=\"nav-bar\">"));
    assert!(result.html.contains("<button class=\"nav-back\""));
    assert_eq!(result.local_links.len(), 2);
    assert_eq!(
        result.local_links["1"].file_name().unwrap().to_str(),
        Some("foo.md")
    );
    assert_eq!(
        result.local_links["2"].file_name().unwrap().to_str(),
        Some("guide.md")
    );
    assert!(result
        .html
        .contains(&format!("href=\"{LOCAL_LINK_ORIGIN}/doc/1\"")));
    assert!(result
        .html
        .contains(&format!("href=\"{LOCAL_LINK_ORIGIN}/doc/2#install-steps\"")));
    assert!(result.html.contains("<a href=\"#\">Injected</a>"));
    assert!(result.html.contains(
        "href=\"https://github.com/michaelbrewer/md-previewer-windows/blob/main/LICENSE\""
    ));
    assert!(!result
        .html
        .contains(&format!("href=\"{LOCAL_LINK_ORIGIN}/doc/3\"")));

    let root_doc = render(
        "# Root",
        &RenderOptions {
            title: "root.md",
            base_directory: Some(&sub_dir),
            link_root: Some(root.path()),
            can_go_back: false,
        },
    );
    assert!(!root_doc.has_nav_bar);
    assert!(!root_doc.html.contains("<header class=\"nav-bar\">"));
}

#[test]
fn reads_utf8_utf16_latin1_and_truncates_over_10mb() {
    let temp = TempDir::new("file-io");

    let utf8_path = temp.path().join("utf8.md");
    fs::write(&utf8_path, "# Café 🚀\n").unwrap();
    assert_eq!(read_markdown_from_path(&utf8_path).unwrap(), "# Café 🚀\n");

    let latin1_path = temp.path().join("latin1.md");
    fs::write(&latin1_path, [0x23, 0x20, 0x43, 0x61, 0x66, 0xE9]).unwrap();
    assert_eq!(read_markdown_from_path(&latin1_path).unwrap(), "# Café");

    // UTF-16 LE BOM
    let mut utf16_le = vec![0xFF, 0xFE];
    for u in "# Hi".encode_utf16() {
        utf16_le.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(decode_markdown_bytes(&utf16_le, false), "# Hi");

    // UTF-16 BE BOM
    let mut utf16_be = vec![0xFE, 0xFF];
    for u in "# Hi".encode_utf16() {
        utf16_be.extend_from_slice(&u.to_be_bytes());
    }
    assert_eq!(decode_markdown_bytes(&utf16_be, false), "# Hi");

    // > 10 MB reader appends truncation callout
    let mut oversized = vec![b'x'; MAX_FILE_BYTES + 16];
    // Place a multi-byte UTF-8 sequence starting right before the 10 MB cut to verify clean boundary slicing.
    oversized[MAX_FILE_BYTES - 1] = 0xF0;
    oversized[MAX_FILE_BYTES] = 0x9F;
    oversized[MAX_FILE_BYTES + 1] = 0x9A;
    oversized[MAX_FILE_BYTES + 2] = 0x80;
    let out = read_markdown_from_reader(Cursor::new(oversized)).unwrap();
    assert!(out.ends_with("> Preview truncated at 10 MB.\n"));
    assert_eq!(out.matches('x').count(), MAX_FILE_BYTES - 1);
}

#[test]
fn preserves_svg_gif_and_alpha_png_during_image_loading() {
    let temp = TempDir::new("img-formats");

    // Transparent oversized PNG stays PNG after downscaling.
    let alpha_path = temp.path().join("alpha.png");
    let alpha_img: ImageBuffer<image::Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(2200, 1100, image::Rgba([20, 40, 80, 128]));
    alpha_img
        .save_with_format(&alpha_path, ImageFormat::Png)
        .unwrap();
    let alpha_asset = resolve_safe_asset("alpha.png", temp.path()).unwrap();
    let (alpha_data, alpha_mime) = load_image_data(&alpha_asset).unwrap();
    assert_eq!(alpha_mime, "image/png");
    let dims = image::ImageReader::new(Cursor::new(&alpha_data))
        .with_guessed_format()
        .unwrap()
        .into_dimensions()
        .unwrap();
    assert_eq!(dims, (1920, 960));

    // GIF and SVG bytes pass through untouched.
    let gif_bytes = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;";
    fs::write(temp.path().join("anim.gif"), gif_bytes).unwrap();
    let gif_asset = resolve_safe_asset("anim.gif", temp.path()).unwrap();
    let (loaded_gif, gif_mime) = load_image_data(&gif_asset).unwrap();
    assert_eq!(gif_mime, "image/gif");
    assert_eq!(loaded_gif, gif_bytes);

    let svg_bytes = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
    fs::write(temp.path().join("icon.svg"), svg_bytes).unwrap();
    let svg_asset = resolve_safe_asset("icon.svg", temp.path()).unwrap();
    let (loaded_svg, svg_mime) = load_image_data(&svg_asset).unwrap();
    assert_eq!(svg_mime, "image/svg+xml");
    assert_eq!(loaded_svg, svg_bytes);

    // Inline data: image URIs are allowed, non-image data: URIs are blocked.
    let md = "![ok](data:image/png;base64,iVBORw0KGgo=)\n![bad](data:text/html,<svg>)";
    let rendered = render(md, &RenderOptions::default());
    assert!(rendered
        .html
        .contains("src=\"data:image/png;base64,iVBORw0KGgo=\""));
    assert!(!rendered.html.contains("data:text/html"));
}

#[test]
fn mermaid_init_script_posts_generation_token() {
    assert!(mermaid_init_script(0).contains("generation: '0'"));
    assert!(mermaid_init_script(42).contains("generation: '42'"));
    assert!(mermaid_init_script(42).contains("window.chrome?.webview?.postMessage"));
}

#[test]
fn strips_html_comments_around_multibyte_utf8_without_panicking() {
    let md = "<div><!-- secret-a -->🚀</div>\n\n<!-- secret-b -->é\n\n<div>é<!-- secret-c -->🎉</div>\n";
    let result = render(md, &RenderOptions::default());
    assert!(!result.html.contains("secret-a"));
    assert!(!result.html.contains("secret-b"));
    assert!(!result.html.contains("secret-c"));
    assert!(result.html.contains("<div>🚀</div>"));
    assert!(result.html.contains("é"));
    assert!(result.html.contains("<div>é🎉</div>"));
}

#[test]
fn resolves_chained_canonicalized_base_dir_and_outside_profile_fallback() {
    let root = TempDir::new("chained");
    let sub = root.path().join("docs").join("sub");
    fs::create_dir_all(sub.join("img")).unwrap();
    fs::write(sub.join("img").join("pic.png"), [0x89, 0x50, 0x4E, 0x47]).unwrap();
    fs::write(sub.join("sibling.md"), "# Sibling").unwrap();
    fs::write(root.path().join("docs").join("parent.md"), "# Parent").unwrap();

    // Canonicalized base_dir (simulating follow-link navigation where base_dir came from canonicalize).
    let canon_sub = fs::canonicalize(&sub).unwrap();
    let img_asset = resolve_safe_asset("./img/pic.png", &canon_sub).expect("chained sub image");
    assert_eq!(img_asset.mime, "image/png");

    let parent_link = markdown_core::resolve_safe_markdown_link(
        "../parent.md#sec",
        &canon_sub,
        Some(root.path()),
    )
    .expect("chained parent markdown link");
    assert_eq!(
        parent_link.path.file_name().and_then(|s| s.to_str()),
        Some("parent.md")
    );
    assert_eq!(parent_link.fragment.as_deref(), Some("sec"));

    // Outside USERPROFILE/HOME (temp dir) with `allowed_root = None`: falls back to `base_directory`
    // itself so sibling/child links resolve while `../parent.md` is blocked.
    let home = markdown_core::default_link_root().and_then(|h| fs::canonicalize(h).ok());
    if home.as_ref().is_none_or(|h| !canon_sub.starts_with(h)) {
        let sib = markdown_core::resolve_safe_markdown_link("sibling.md", &canon_sub, None)
            .expect("sibling link outside home should resolve via base_directory fallback");
        assert_eq!(sib.path.file_name().and_then(|s| s.to_str()), Some("sibling.md"));
        assert!(
            markdown_core::resolve_safe_markdown_link("../parent.md", &canon_sub, None).is_none(),
            "parent traversal outside fallback base_directory should be blocked"
        );
    }

    // AVIF obeys the 2 MB cap and passes through untouched when small.
    let small_avif = b"\x00\x00\x00\x1cftypavif";
    fs::write(sub.join("tiny.avif"), small_avif).unwrap();
    let avif_asset = resolve_safe_asset("tiny.avif", &canon_sub).expect("small avif");
    let (avif_data, avif_mime) = load_image_data(&avif_asset).expect("load small avif");
    assert_eq!(avif_mime, "image/avif");
    assert_eq!(avif_data, small_avif);

    fs::write(
        sub.join("huge.avif"),
        vec![0u8; (MAX_SVG_BYTES + 1) as usize],
    )
    .unwrap();
    assert!(resolve_safe_asset("huge.avif", &canon_sub).is_none());
}
