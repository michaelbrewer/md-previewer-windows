use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageDecoder, ImageFormat, ImageReader};
use percent_encoding::percent_decode_str;

/// Virtual RFC 2606 origins used inside WebView2 `WebResourceRequested` & `NavigationStarting`.
pub const LOCAL_IMAGE_ORIGIN: &str = "https://mdlocal.invalid";
pub const LOCAL_LINK_ORIGIN: &str = "https://mdlink.invalid";
pub const PREVIEW_DOC_ORIGIN: &str = "https://mdpreview.invalid";

pub const MAX_PIXEL_SIZE: u32 = 1920;
pub const MAX_SVG_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_RASTER_FILE_BYTES: u64 = 25 * 1024 * 1024;
pub const MAX_IMAGES_PER_DOCUMENT: usize = 30;
pub const MAX_LINKS_PER_DOCUMENT: usize = 500;

pub const ALLOWED_MARKDOWN_EXTENSIONS: &[&str] = &["md", "markdown", "mdown", "mkd", "mkdn"];

pub const ALLOWED_IMAGE_MIMES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/svg+xml",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalImageAsset {
    pub path: PathBuf,
    pub mime: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMarkdownLink {
    pub path: PathBuf,
    pub fragment: Option<String>,
}

/// Returns the user's profile/home directory (`USERPROFILE` on Windows, `HOME` on Unix).
pub fn default_link_root() -> Option<PathBuf> {
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        if !profile.is_empty() {
            return Some(PathBuf::from(profile));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    None
}

fn is_disallowed_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.contains('\0')
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains("://")
    {
        return true;
    }
    // Reject Windows drive-prefixed paths such as `C:foo` or `C:\foo`.
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return true;
    }
    Path::new(path).is_absolute()
}

/// Resolves `relative_path` (after percent-decoding and symlink resolution via `canonicalize`)
/// relative to `base_directory`, verifying it is a readable regular file strictly inside `allowed_root`.
///
/// Walks path segments explicitly on a canonicalized `base_directory` so Windows `\\?\` verbatim
/// paths (returned by previous `canonicalize` calls) normalize `/` and `..` reliably.
fn resolve_contained_regular_file(
    relative_path: &str,
    base_directory: &Path,
    allowed_root: &Path,
) -> Option<(PathBuf, u64)> {
    let decoded = percent_decode_str(relative_path)
        .decode_utf8()
        .map(|cow| cow.into_owned())
        .unwrap_or_else(|_| relative_path.to_string());

    if is_disallowed_relative_path(&decoded) {
        return None;
    }

    let root = fs::canonicalize(allowed_root).ok()?;
    let mut cur = fs::canonicalize(base_directory).ok()?;

    for seg in decoded.split(['/', '\\']) {
        match seg {
            "" | "." => continue,
            ".." => {
                cur = fs::canonicalize(&cur).ok()?;
                if !cur.pop() {
                    return None;
                }
            }
            normal => cur.push(normal),
        }
    }

    let candidate = fs::canonicalize(&cur).ok()?;

    // Path::starts_with compares whole path components (so `/tmp/dir2` never matches `/tmp/dir`).
    if candidate == root || !candidate.starts_with(&root) {
        return None;
    }

    let meta = fs::metadata(&candidate).ok()?;
    if !meta.is_file() {
        return None;
    }

    // Verify the file is actually openable/readable by the current process.
    File::open(&candidate).ok()?;

    Some((candidate, meta.len()))
}

fn mime_for_image_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

fn byte_limit_for_mime(mime: &str) -> u64 {
    // shortcut: .avif is capped at 2 MB instead of downscaled to avoid C/nasm dav1d build deps;
    // upgrade when a pure-Rust AVIF decoder ships in the `image` crate.
    if mime == "image/svg+xml" || mime == "image/avif" {
        MAX_SVG_BYTES
    } else {
        MAX_RASTER_FILE_BYTES
    }
}

/// Validates that `relative_path` resolves (after stripping `#fragment`/`?query` and symlinks)
/// to a readable, allowed image file inside `base_directory` within size limits.
pub fn resolve_safe_asset(relative_path: &str, base_directory: &Path) -> Option<LocalImageAsset> {
    let path_only = relative_path.split(['#', '?']).next().unwrap_or("");
    if is_disallowed_relative_path(path_only) {
        return None;
    }

    let (candidate, size) =
        resolve_contained_regular_file(path_only, base_directory, base_directory)?;
    if size == 0 {
        return None;
    }

    let ext = candidate.extension()?.to_str()?;
    let mime = mime_for_image_extension(ext)?;

    if size > byte_limit_for_mime(mime) {
        return None;
    }

    Some(LocalImageAsset {
        path: candidate,
        mime: mime.to_string(),
    })
}

/// Validates that a relative Markdown link (e.g. `foo.md`, `./sub/doc.md`, `../other.md#sec`)
/// resolves (after symlink resolution) to a readable Markdown file inside `allowed_root`.
///
/// When `allowed_root` is `None`, defaults to `USERPROFILE`/`HOME` if `base_directory` lives
/// inside it; otherwise falls back to `base_directory` itself (so repos on e.g. `D:\projects\` work).
pub fn resolve_safe_markdown_link(
    relative_href: &str,
    base_directory: &Path,
    allowed_root: Option<&Path>,
) -> Option<ResolvedMarkdownLink> {
    let trimmed = relative_href.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
    {
        return None;
    }

    let (before_hash, raw_fragment) = match trimmed.split_once('#') {
        Some((before, frag)) => (
            before,
            if frag.is_empty() {
                None
            } else {
                Some(frag.to_string())
            },
        ),
        None => (trimmed, None),
    };

    let path_only = before_hash.split('?').next().unwrap_or("");
    if path_only.is_empty() || path_only.contains(':') || is_disallowed_relative_path(path_only) {
        return None;
    }

    let owned_root: PathBuf;
    let root: &Path = match allowed_root {
        Some(r) => r,
        None => {
            let canon_base = fs::canonicalize(base_directory).ok()?;
            owned_root = default_link_root()
                .and_then(|home| fs::canonicalize(home).ok())
                .filter(|canon_home| canon_base.starts_with(canon_home))
                .unwrap_or(canon_base);
            owned_root.as_path()
        }
    };

    let (candidate, _) = resolve_contained_regular_file(path_only, base_directory, root)?;
    let ext = candidate.extension()?.to_str()?.to_ascii_lowercase();
    if !ALLOWED_MARKDOWN_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }

    Some(ResolvedMarkdownLink {
        path: candidate,
        fragment: raw_fragment,
    })
}

fn read_capped_bytes(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf).ok()?;
    if buf.is_empty() || (buf.len() as u64) > limit {
        return None;
    }
    Some(buf)
}

/// Loads image bytes for serving via `WebResourceRequested`.
/// Keeps SVGs, animated GIFs, and capped AVIFs untouched; downscales oversized PNG/JPEG/WebP
/// images (`> 1920px`) to keep preview host memory bounded.
pub fn load_image_data(asset: &LocalImageAsset) -> Option<(Vec<u8>, String)> {
    let bytes = read_capped_bytes(&asset.path, byte_limit_for_mime(&asset.mime))?;

    if matches!(
        asset.mime.as_str(),
        "image/svg+xml" | "image/gif" | "image/avif"
    ) {
        return Some((bytes, asset.mime.clone()));
    }

    let reader = match ImageReader::new(Cursor::new(&bytes)).with_guessed_format() {
        Ok(r) => r,
        Err(_) => return Some((bytes, asset.mime.clone())),
    };

    let Ok(mut decoder) = reader.into_decoder() else {
        return Some((bytes, asset.mime.clone()));
    };
    let (width, height) = decoder.dimensions();
    if width.max(height) <= MAX_PIXEL_SIZE {
        drop(decoder);
        return Some((bytes, asset.mime.clone()));
    }

    let orientation = decoder.orientation().ok();
    let Ok(mut img) = image::DynamicImage::from_decoder(decoder) else {
        return Some((bytes, asset.mime.clone()));
    };
    if let Some(orient) = orientation {
        img.apply_orientation(orient);
    }

    let resized = img.resize(MAX_PIXEL_SIZE, MAX_PIXEL_SIZE, FilterType::Triangle);

    let mut out = Vec::new();
    if resized.color().has_alpha() {
        resized
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .ok()?;
        Some((out, "image/png".to_string()))
    } else {
        let rgb = resized.to_rgb8();
        let mut encoder = JpegEncoder::new_with_quality(&mut out, 85);
        encoder.encode_image(&rgb).ok()?;
        Some((out, "image/jpeg".to_string()))
    }
}
