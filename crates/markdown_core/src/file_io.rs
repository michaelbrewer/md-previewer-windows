use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Maximum bytes read per Markdown file (10 MB) to bound preview host memory.
pub const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;

const TRUNCATION_NOTICE: &str = "\n\n---\n\n> [!NOTE]\n> Preview truncated at 10 MB.\n";

/// Reads up to `MAX_FILE_BYTES` from `path` (non-exclusively) and decodes UTF-8, UTF-16 BOM,
/// or ISO-Latin-1 text, appending a truncation callout when the file exceeds 10 MB.
pub fn read_markdown_from_path(path: &Path) -> io::Result<String> {
    let file = File::open(path)?;
    read_markdown_from_reader(file)
}

/// Reads up to `MAX_FILE_BYTES` from any `Read` source (file or COM `IStream` buffer).
pub fn read_markdown_from_reader<R: Read>(reader: R) -> io::Result<String> {
    let mut buf = Vec::new();
    let limit = (MAX_FILE_BYTES as u64) + 1;
    reader.take(limit).read_to_end(&mut buf)?;
    let truncated = buf.len() > MAX_FILE_BYTES;
    let slice = if truncated {
        &buf[..MAX_FILE_BYTES]
    } else {
        &buf[..]
    };
    Ok(decode_markdown_bytes(slice, truncated))
}

/// Decodes raw Markdown bytes supporting UTF-8, UTF-16 LE/BE BOM, and ISO-Latin-1 fallback.
pub fn decode_markdown_bytes(bytes: &[u8], truncated: bool) -> String {
    let decoded = decode_text(bytes, truncated);
    if truncated {
        let mut out = decoded;
        out.push_str(TRUNCATION_NOTICE);
        out
    } else {
        decoded
    }
}

fn decode_text(bytes: &[u8], truncated: bool) -> String {
    // Try UTF-8 first (handles UTF-8 BOM and plain UTF-8).
    match std::str::from_utf8(bytes) {
        Ok(s) => return s.to_string(),
        Err(e) if truncated && e.error_len().is_none() => {
            // Cut fell mid-codepoint at the 10 MB boundary; keep the valid UTF-8 prefix.
            if let Ok(prefix) = std::str::from_utf8(&bytes[..e.valid_up_to()]) {
                return prefix.to_string();
            }
        }
        Err(_) => {}
    }

    // Check UTF-16 LE / BE BOM.
    if bytes.len() >= 2 {
        if bytes[0] == 0xFF && bytes[1] == 0xFE {
            let units: Vec<u16> = bytes[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            return String::from_utf16_lossy(&units);
        }
        if bytes[0] == 0xFE && bytes[1] == 0xFF {
            let units: Vec<u16> = bytes[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_be_bytes(c))
                .collect();
            return String::from_utf16_lossy(&units);
        }
    }

    // ISO-Latin-1 (ISO-8859-1) maps bytes 0x00..=0xFF directly to Unicode code points U+0000..=U+00FF.
    bytes.iter().map(|&b| b as char).collect()
}
