pub mod assets;
pub mod file_io;
pub mod html_sanitizer;
pub mod local_assets;
pub mod renderer;

pub use assets::{
    copy_code_script, highlight_init_script, mermaid_init_script, nav_back_script, STYLESHEET,
};
pub use file_io::{
    decode_markdown_bytes, read_markdown_from_path, read_markdown_from_reader, MAX_FILE_BYTES,
};
pub use html_sanitizer::{is_safe_html_id, TagState};
pub use local_assets::{
    default_link_root, load_image_data, resolve_safe_asset, resolve_safe_markdown_link,
    LocalImageAsset, ResolvedMarkdownLink, ALLOWED_IMAGE_MIMES, ALLOWED_MARKDOWN_EXTENSIONS,
    ALLOWED_RASTER_MIMES, LOCAL_IMAGE_HOST, LOCAL_IMAGE_ORIGIN, LOCAL_LINK_HOST, LOCAL_LINK_ORIGIN,
    MAX_IMAGES_PER_DOCUMENT, MAX_LINKS_PER_DOCUMENT, MAX_PIXEL_SIZE, MAX_RASTER_FILE_BYTES,
    MAX_SVG_BYTES, PREVIEW_DOC_HOST, PREVIEW_DOC_ORIGIN,
};
pub use renderer::{escape_html, render, slugify, RenderOptions, RenderedMarkdown};
