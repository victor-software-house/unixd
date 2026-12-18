use serde::{Deserialize, Serialize};

/// Payloads smaller than one kilobyte already fit inside a single filesystem
/// block and skip compression under [`Compression::Auto`].
#[cfg(feature = "lz4")]
pub(crate) const AUTO_MIN_BYTES: usize = 1024;

/// Compressed payload must be at most 85% of the probe size (at least 15% space
/// saved) for [`Compression::Auto`] to choose [`Encoding::Lz4`].
#[cfg(feature = "lz4")]
pub(crate) const AUTO_MAX_RATIO_PERCENT: usize = 85;

/// Sample window buffered before choosing the on-disk encoding for a stream.
pub(crate) const PROBE_BYTES: usize = 64 * 1024;

#[cfg(feature = "lz4")]
mod precompressed {
    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG_MAGIC: &[u8] = &[0xff, 0xd8, 0xff];
    const GIF87_MAGIC: &[u8] = b"GIF87a";
    const GIF89_MAGIC: &[u8] = b"GIF89a";
    const JXL_CODESTREAM_MAGIC: &[u8] = &[0xff, 0x0a];
    const JXL_CONTAINER_MAGIC: &[u8] = b"\x00\x00\x00\x0cJXL ";
    const ZIP_LOCAL_MAGIC: &[u8] = b"PK\x03\x04";
    const ZIP_EMPTY_MAGIC: &[u8] = b"PK\x05\x06";
    const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
    const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];
    const XZ_MAGIC: &[u8] = b"\xfd7zXZ\x00";
    const BZIP2_MAGIC: &[u8] = b"BZh";
    const SEVEN_Z_MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";
    const RAR_MAGIC: &[u8] = b"Rar!\x1a\x07";
    const LZ4_FRAME_MAGIC: &[u8] = &[0x04, 0x22, 0x4d, 0x18];
    const WOFF_MAGIC: &[u8] = b"wOFF";
    const WOFF2_MAGIC: &[u8] = b"wOF2";

    pub(crate) fn is_precompressed(content_type: Option<&str>, probe: &[u8]) -> bool {
        mime_is_precompressed(content_type) || magic_is_precompressed(probe)
    }

    fn mime_is_precompressed(content_type: Option<&str>) -> bool {
        let Some(raw) = content_type else {
            return false;
        };
        let mime = raw
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mime.starts_with("video/") || mime.starts_with("audio/") {
            return true;
        }
        matches!(
            mime.as_str(),
            "image/png"
                | "image/jpeg"
                | "image/jpg"
                | "image/webp"
                | "image/gif"
                | "image/avif"
                | "image/heic"
                | "image/heif"
                | "image/jxl"
                | "application/zip"
                | "application/x-zip-compressed"
                | "application/gzip"
                | "application/x-gzip"
                | "application/zstd"
                | "application/x-zstd"
                | "application/x-xz"
                | "application/x-bzip2"
                | "application/x-7z-compressed"
                | "application/x-rar-compressed"
                | "application/vnd.rar"
                | "application/x-lz4"
                | "font/woff"
                | "font/woff2"
        )
    }

    fn magic_is_precompressed(probe: &[u8]) -> bool {
        let signatures = [
            PNG_MAGIC,
            JPEG_MAGIC,
            GIF87_MAGIC,
            GIF89_MAGIC,
            JXL_CODESTREAM_MAGIC,
            JXL_CONTAINER_MAGIC,
            ZIP_LOCAL_MAGIC,
            ZIP_EMPTY_MAGIC,
            GZIP_MAGIC,
            ZSTD_MAGIC,
            XZ_MAGIC,
            BZIP2_MAGIC,
            SEVEN_Z_MAGIC,
            RAR_MAGIC,
            LZ4_FRAME_MAGIC,
            WOFF_MAGIC,
            WOFF2_MAGIC,
        ];
        if signatures.iter().any(|magic| probe.starts_with(magic)) {
            return true;
        }
        let is_webp = probe.len() >= 12 && &probe[0..4] == b"RIFF" && &probe[8..12] == b"WEBP";
        let is_isobmff = probe.len() >= 8 && &probe[4..8] == b"ftyp";
        is_webp || is_isobmff
    }
}

/// On-disk storage encoding recorded per blob entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Encoding {
    /// Raw bytes stored verbatim, supporting direct path reads with zero copy.
    #[default]
    Identity,
    /// Compressed as an LZ4 frame when compiled with the `lz4` feature.
    Lz4,
}

impl Encoding {
    /// Canonical file suffix inside `blobs/`.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Identity => "bin",
            Self::Lz4 => "lz4",
        }
    }
}

/// Caller preference controlling adaptive blob compression on write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Compression {
    /// Skip tiny payloads and already-compressed formats; otherwise use LZ4
    /// only when it achieves at least 15% savings on the probe window.
    #[default]
    Auto,
    /// Always store raw bytes verbatim (`Encoding::Identity`).
    None,
    /// Compress with LZ4 when the `lz4` feature is enabled
    /// (`Encoding::Identity` otherwise).
    Force,
}

/// Chooses the on-disk [`Encoding`] from content-type hints and probe bytes.
#[must_use]
pub(crate) fn decide_encoding(
    compression: Compression,
    content_type: Option<&str>,
    probe: &[u8],
    total_known_len: Option<usize>,
) -> Encoding {
    #[cfg(not(feature = "lz4"))]
    {
        let _ = (compression, content_type, probe, total_known_len);
        Encoding::Identity
    }
    #[cfg(feature = "lz4")]
    {
        match compression {
            Compression::None => Encoding::Identity,
            Compression::Force => Encoding::Lz4,
            Compression::Auto => {
                if total_known_len.is_some_and(|len| len < AUTO_MIN_BYTES) {
                    return Encoding::Identity;
                }
                if precompressed::is_precompressed(content_type, probe) {
                    return Encoding::Identity;
                }
                if probe.len() < AUTO_MIN_BYTES && total_known_len.is_none() {
                    return Encoding::Identity;
                }
                if lz4_probe_saves_enough(probe) { Encoding::Lz4 } else { Encoding::Identity }
            }
        }
    }
}

#[cfg(feature = "lz4")]
fn lz4_probe_saves_enough(probe: &[u8]) -> bool {
    use std::io::Write as _;

    use lz4_flex::frame::FrameEncoder;

    let mut encoder = FrameEncoder::new(Vec::new());
    if encoder.write_all(probe).is_err() {
        return false;
    }
    let Ok(compressed) = encoder.finish() else {
        return false;
    };
    compressed.len().saturating_mul(100) <= probe.len().saturating_mul(AUTO_MAX_RATIO_PERCENT)
}
