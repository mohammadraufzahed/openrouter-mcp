use std::path::{Path, PathBuf};

use base64::Engine;
use serde_json::{json, Value};

use crate::config::{Config, MIB};
use crate::error::{ErrCode, Res, ToolError};

const MAX_DATA_URL_STRING_LENGTH: usize = 200_000_000;
const MAX_PATH_LENGTH: usize = 4096;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;

static SECRET_NAME_RES: &[&str] = &[
    ".env", ".npmrc", ".netrc", ".pgpass", ".git-credentials", ".vault-token",
];

fn is_secret_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    SECRET_NAME_RES.iter().any(|p| {
        lower == *p
            || lower.starts_with(&format!("{p}."))
            || lower.starts_with("credentials.")
            || lower.starts_with("service-account")
            && lower.ends_with(".json")
            || matches!(
                lower.rsplit('.').next(),
                Some("pem" | "key" | "p12" | "pfx" | "keystore" | "p8")
            )
    }) || lower.starts_with("id_rsa")
        || lower.starts_with("id_dsa")
        || lower.starts_with("id_ecdsa")
        || lower.starts_with("id_ed25519")
}

fn is_secret_segment(seg: &str) -> bool {
    matches!(
        seg.to_lowercase().as_str(),
        ".git" | ".ssh" | ".aws" | ".gnupg" | ".kube" | ".docker"
    ) || is_secret_name(seg)
}

fn unsafe_err(msg: &str) -> ToolError {
    ToolError::new(ErrCode::UnsafePath, msg)
}

fn check_input(input: &str, label: &str) -> Res<()> {
    if input.is_empty() {
        return Err(unsafe_err(&format!("{label} must be a non-empty string.")));
    }
    if input.len() > MAX_PATH_LENGTH {
        return Err(unsafe_err(&format!("{label} is longer than {MAX_PATH_LENGTH} characters.")));
    }
    if input.contains('\0') {
        return Err(unsafe_err(&format!("{label} contains a null byte.")));
    }
    Ok(())
}

/// Resolve a user-supplied path inside `root`, rejecting escapes and secrets.
fn resolve_input_path(input: &str, cfg: &Config) -> Res<PathBuf> {
    check_input(input, "Input path")?;
    if cfg.unsafe_paths {
        return Ok(PathBuf::from(input));
    }
    let root = cfg.input_root.canonicalize().unwrap_or_else(|_| cfg.input_root.clone());
    let candidate = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        root.join(input)
    };
    // Resolve as much of the path as exists.
    let resolved = match candidate.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            // canonicalize the deepest existing ancestor, then re-append remainder
            let mut p = candidate.clone();
            let mut tail: Vec<PathBuf> = Vec::new();
            loop {
                match p.canonicalize() {
                    Ok(base) => {
                        let mut out = base;
                        for t in tail.iter().rev() {
                            out = out.join(t);
                        }
                        break out;
                    }
                    Err(_) => {
                        match p.file_name() {
                            Some(name) => {
                                tail.push(PathBuf::from(name));
                                if !p.pop() {
                                    break candidate.clone();
                                }
                            }
                            None => break candidate.clone(),
                        }
                    }
                }
            }
        }
    };
    if !resolved.starts_with(&root) && resolved != root {
        return Err(unsafe_err(
            "Input path is outside the allowed directory. Set OPENROUTER_INPUT_DIR to a wider root.",
        ));
    }
    let rel = resolved.strip_prefix(&root).unwrap_or(&resolved);
    let mut secret = is_secret_name(
        resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(""),
    );
    if !secret {
        secret = rel
            .components()
            .any(|c| is_secret_segment(&c.as_os_str().to_string_lossy()));
    }
    if secret {
        return Err(unsafe_err(
            "Input path looks like a credentials file and will not be read.",
        ));
    }
    Ok(resolved)
}

pub async fn read_input_file(input: &str, cfg: &Config, max_bytes: u64) -> Res<Vec<u8>> {
    let real = resolve_input_path(input, cfg)?;
    let meta = smol::fs::metadata(&real).await.map_err(|_| {
        ToolError::new(ErrCode::InvalidInput, format!("File not found: {input}"))
    })?;
    if meta.len() > max_bytes {
        return Err(ToolError::new(
            ErrCode::ResourceTooLarge,
            format!("File is {} bytes; the limit is {max_bytes}.", meta.len()),
        ));
    }
    if meta.len() == 0 {
        return Err(ToolError::new(
            ErrCode::InvalidInput,
            format!("File is empty: {input}"),
        ));
    }
    smol::fs::read(&real).await.map_err(|e| {
        ToolError::new(
            ErrCode::Internal,
            format!("Could not read {}: {e}", real.display()),
        )
    })
}

/// Resolve a user-supplied output path inside `output_root`.
pub fn resolve_output_path(input: &str, cfg: &Config) -> Res<PathBuf> {
    check_input(input, "save_path")?;
    let state = cfg.state_dir.canonicalize().unwrap_or_else(|_| cfg.state_dir.clone());
    let root = cfg.output_root.canonicalize().unwrap_or_else(|_| cfg.output_root.clone());

    let candidate = if cfg.unsafe_paths {
        let p = PathBuf::from(input);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(p)
        }
    } else {
        let c = PathBuf::from(input);
        if c.is_absolute() {
            c
        } else {
            root.join(c)
        }
    };

    let inside = |p: &Path, base: &Path| -> bool {
        p == base || p.starts_with(base)
    };
    let msg_outside = "save_path is outside the allowed directory. Set OPENROUTER_OUTPUT_DIR to a wider root.";

    if !cfg.unsafe_paths && !inside(&candidate, &root) {
        return Err(unsafe_err(msg_outside));
    }
    if inside(&candidate, &state) {
        return Err(unsafe_err("save_path cannot target the job state directory."));
    }
    if path_has_secret(&candidate) {
        return Err(unsafe_err(
            "save_path looks like a credentials file and will not be written.",
        ));
    }

    // Create parent dirs.
    let dir = candidate.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir).map_err(|e| {
        ToolError::new(ErrCode::Internal, format!("Could not create {}: {e}", dir.display()))
    })?;
    let dir_real = dir.canonicalize().unwrap_or(dir);
    if !cfg.unsafe_paths && !inside(&dir_real, &root) {
        return Err(unsafe_err(msg_outside));
    }
    if inside(&dir_real, &state) {
        return Err(unsafe_err("save_path cannot target the job state directory."));
    }
    let final_path = dir_real.join(candidate.file_name().unwrap_or_default());
    if inside(&final_path, &state) {
        return Err(unsafe_err("save_path cannot target the job state directory."));
    }
    if path_has_secret(&final_path) {
        return Err(unsafe_err(
            "save_path looks like a credentials file and will not be written.",
        ));
    }
    Ok(final_path)
}

fn path_has_secret(p: &Path) -> bool {
    p.components().any(|c| is_secret_segment(&c.as_os_str().to_string_lossy()))
}

/// Atomic write via temp file + rename.
pub async fn write_atomic(target: &Path, data: &[u8]) -> Res<()> {
        let tmp = target.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        uuid_suffix()
    ));
    let r = async {
        smol::fs::write(&tmp, data).await?;
        smol::fs::rename(&tmp, target).await?;
        Ok::<(), std::io::Error>(())
    }
    .await;
    if let Err(e) = r {
        let _ = smol::fs::remove_file(&tmp).await;
        return Err(ToolError::new(
            ErrCode::Internal,
            format!("Could not write {}: {}", target.display(), e),
        ));
    }
    Ok(())
}

pub fn uuid_suffix() -> String {
    // cheap unique suffix without a uuid dep
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{n:x}")
}

// ---------- media ----------

#[derive(Clone)]
pub struct Media {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub base64: Option<String>,
}

impl Media {
    pub fn data_url(&self) -> String {
        let b64 = self
            .base64
            .clone()
            .unwrap_or_else(|| base64::engine::general_purpose::STANDARD.encode(&self.bytes));
        format!("data:{};base64,{b64}", self.mime)
    }
}

pub fn parse_base64_data_url(source: &str) -> Option<(String, String)> {
    if !source.starts_with("data:") || source.len() > MAX_DATA_URL_STRING_LENGTH {
        return None;
    }
    let comma = source.find(',')?;
    let prefix = &source[5..comma];
    let payload = &source[comma + 1..];
    let parts: Vec<&str> = prefix.split(';').map(|p| p.trim()).collect();
    if !parts.last()?.eq_ignore_ascii_case("base64") {
        return None;
    }
    let media_type = if parts[0].contains('/') {
        parts[0].to_lowercase()
    } else {
        "application/octet-stream".to_string()
    };
    let cleaned: String = payload.chars().filter(|c| !c.is_whitespace()).collect();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '=') {
        return None;
    }
    Some((media_type, cleaned))
}

pub fn sniff(b: &[u8]) -> Option<&'static str> {
        if b.len() < 12 {
        return None;
    }
    let ascii = |start: usize, end: usize| -> String {
        b[start..end].iter().map(|&c| c as char).collect()
    };
    if b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        return Some("image/jpeg");
    }
    if b[0] == 0x89 && ascii(1, 4) == "PNG" {
        return Some("image/png");
    }
    if ascii(0, 4) == "GIF8" {
        return Some("image/gif");
    }
    if ascii(0, 2) == "BM" {
        return Some("image/bmp");
    }
    if ascii(0, 4) == "II*\u{0}" || ascii(0, 4) == "MM\u{0}*" {
        return Some("image/tiff");
    }
    if ascii(0, 4) == "RIFF" {
        return match ascii(8, 12).as_str() {
            "WEBP" => Some("image/webp"),
            "WAVE" => Some("audio/wav"),
            "AVI " => Some("video/x-msvideo"),
            _ => None,
        };
    }
    if ascii(4, 8) == "ftyp" {
        let brand = ascii(8, 12);
        if brand.starts_with("avif") || brand.starts_with("avis") {
            return Some("image/avif");
        }
        if ["heic", "heix", "hevc", "mif1", "msf1"].contains(&brand.as_str()) {
            return Some("image/heic");
        }
        if brand.starts_with("M4A ") || brand.starts_with("M4B ") {
            return Some("audio/mp4");
        }
        if brand.starts_with("qt") {
            return Some("video/quicktime");
        }
        return Some("video/mp4");
    }
    if b[0] == 0x1A && b[1] == 0x45 && b[2] == 0xDF && b[3] == 0xA3 {
        return Some("video/webm");
    }
    if ascii(0, 4) == "fLaC" {
        return Some("audio/flac");
    }
    if ascii(0, 4) == "OggS" {
        return Some("audio/ogg");
    }
    if ascii(0, 3) == "ID3" {
        return Some("audio/mpeg");
    }
    if b[0] == 0xFF && (b[1] & 0xE0) == 0xE0 {
        if ((b[1] >> 1) & 3) == 0 {
            return if (b[1] & 0xF6) == 0xF0 {
                Some("audio/aac")
            } else {
                None
            };
        }
        let bitrate = b[2] >> 4;
        if bitrate != 0 && bitrate != 15 && (b[2] & 12) != 12 {
            return Some("audio/mpeg");
        }
        return None;
    }
    if b[0] == 0 && b[1] == 0 && b[2] == 1 && (b[3] == 0xBA || b[3] == 0xB3) {
        return Some("video/mpeg");
    }
    None
}

pub fn extension_for(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or("").trim() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/avif" => "avif",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/flac" => "flac",
        "audio/ogg" => "ogg",
        "audio/aac" => "aac",
        "audio/mp4" => "m4a",
        "audio/pcm" => "pcm",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        _ => "bin",
    }
}

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tiff", "avif",
];

fn assert_kind(mime: Option<&str>, kind: &str) -> Res<String> {
    let ambiguous = ["video/mp4", "video/webm", "audio/mp4", "audio/ogg"];
    if let Some(m) = mime {
        if m.starts_with(&format!("{kind}/")) || (kind != "image" && ambiguous.contains(&m)) {
            return Ok(m.to_string());
        }
    }
    Err(ToolError::new(
        ErrCode::UnsupportedFormat,
        format!(
            "Input is not a recognised {kind} file{}.",
            mime.map(|m| format!(" (detected {m})")).unwrap_or_default()
        ),
    ))
}

pub async fn fetch_remote(url: &str, timeout_ms: u64, max_bytes: u64) -> Res<Vec<u8>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(timeout_ms))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| ToolError::new(ErrCode::Internal, e.to_string()))?;
    let res = client
        .get(url)
        .send()
        .await
        .map_err(|e| {
            let code = if e.is_timeout() {
                ErrCode::UpstreamTimeout
            } else {
                ErrCode::InvalidInput
            };
            ToolError::new(code, format!("fetch failed: {e}"))
        })?;
    if !res.status().is_success() {
        return Err(ToolError::new(
            ErrCode::InvalidInput,
            format!("HTTP {}", res.status().as_u16()),
        ));
    }
    let bytes = read_capped_bytes(res, max_bytes).await?;
    Ok(bytes)
}

pub async fn read_capped_bytes(res: reqwest::Response, max_bytes: u64) -> Res<Vec<u8>> {
    if let Some(len) = res.content_length() {
        if len > max_bytes {
            return Err(ToolError::new(
                ErrCode::ResourceTooLarge,
                format!("Response is {len} bytes; the limit is {max_bytes}."),
            ));
        }
    }
    let mut buf = Vec::new();
    let mut stream = res.bytes_stream();
    use futures_util::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            ToolError::new(ErrCode::UpstreamHttp, format!("read failed: {e}"))
        })?;
        buf.extend_from_slice(&chunk);
        if buf.len() as u64 > max_bytes {
            return Err(ToolError::new(
                ErrCode::ResourceTooLarge,
                format!("Response exceeds {max_bytes} bytes."),
            ));
        }
    }
    Ok(buf)
}

pub async fn load_media(source: &str, kind: &str, cfg: &Config) -> Res<Media> {
    if source.is_empty() {
        return Err(ToolError::new(
            ErrCode::InvalidInput,
            format!("{kind} source must be a non-empty string."),
        ));
    }
    let max_bytes = match kind {
        "image" => cfg.max_input_image,
        "audio" => cfg.max_input_audio,
        "video" => cfg.max_input_video,
        _ => cfg.max_input_image,
    };
    if source.starts_with("data:") {
        let (_media_type, b64) = parse_base64_data_url(source).ok_or_else(|| {
            ToolError::new(ErrCode::InvalidInput, format!("Invalid {kind} data URL."))
        })?;
        let approx = (b64.len() as u64) * 3 / 4;
        if approx > max_bytes {
            return Err(ToolError::new(
                ErrCode::ResourceTooLarge,
                format!("Data URL exceeds {max_bytes} bytes."),
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .map_err(|_| ToolError::new(ErrCode::InvalidInput, format!("Invalid {kind} data URL.")))?;
        if bytes.is_empty() {
            return Err(ToolError::new(
                ErrCode::InvalidInput,
                format!("{kind} input is empty."),
            ));
        }
        let mime = assert_kind(sniff(&bytes[..bytes.len().min(12)]), kind)?;
        return Ok(Media {
            bytes,
            mime,
            base64: Some(b64),
        });
    }
    let bytes = if source.starts_with("http://") || source.starts_with("https://") {
        fetch_remote(source, 15_000, max_bytes)
            .await
            .map_err(|e| {
                ToolError::new(
                    e.code,
                    format!("Could not fetch {kind} URL: {}", e.message),
                )
            })?
    } else {
        read_input_file(source, cfg, max_bytes).await?
    };
    if bytes.is_empty() {
        return Err(ToolError::new(
            ErrCode::InvalidInput,
            format!("{kind} input is empty."),
        ));
    }
    let mime = assert_kind(sniff(&bytes[..bytes.len().min(12)]), kind)?;
    Ok(Media {
        bytes,
        mime,
        base64: None,
    })
}

pub fn image_part(m: &Media) -> Value {
    json!({ "type": "image_url", "image_url": { "url": m.data_url() } })
}

pub fn video_part(m: &Media) -> Value {
    json!({ "type": "video_url", "video_url": { "url": m.data_url() } })
}

pub fn audio_part(m: &Media) -> Value {
    let b64 = m
        .base64
        .clone()
        .unwrap_or_else(|| base64::engine::general_purpose::STANDARD.encode(&m.bytes));
    let format = if m.mime == "video/mp4" {
        "m4a".to_string()
    } else {
        extension_for(&m.mime).to_string()
    };
    json!({
        "type": "input_audio",
        "input_audio": { "data": b64, "format": format }
    })
}

/// Decode an image, enforce pixel limit, return PNG bytes + media for validation.
pub async fn validate_image(media: &Media) -> Res<Media> {
    let img = decode_image(&media.bytes).map_err(|_| {
        ToolError::new(
            ErrCode::UnsupportedFormat,
            format!("Could not decode {} image.", media.mime),
        )
    })?;
    let (w, h) = (img.width() as u64, img.height() as u64);
    if w == 0 || h == 0 || w * h > MAX_IMAGE_PIXELS {
        return Err(ToolError::new(
            ErrCode::ResourceTooLarge,
            format!("Image is {w}x{h}; the pixel limit is {MAX_IMAGE_PIXELS}."),
        ));
    }
    // Return PNG bytes like Bun's .resize(1,1).png() probe — actually it re-encodes
    // a 1x1 PNG purely to validate decodability. We keep original bytes.
    let _ = img;
    Ok(media.clone())
}

fn decode_image(bytes: &[u8]) -> image::ImageResult<image::DynamicImage> {
    image::load_from_memory(bytes)
}

const PASSTHROUGH: &[&str] = &["image/jpeg", "image/png", "image/webp", "image/gif"];

/// Optimize an image for upload: passthrough small safe formats, else JPEG q80.
/// Decode/resize/encode is CPU-bound — run it on the blocking pool.
pub async fn optimize_image(media: &Media, cfg: &Config) -> Res<Media> {
    let media = media.clone();
    let cfg2 = cfg.clone();
    tokio::task::spawn_blocking(move || optimize_image_sync(&media, &cfg2))
        .await
        .map_err(|e| ToolError::new(ErrCode::Internal, format!("image task: {e}")))?
}

fn optimize_image_sync(media: &Media, cfg: &Config) -> Res<Media> {
    let img = decode_image(&media.bytes).map_err(|_| {
        ToolError::new(
            ErrCode::UnsupportedFormat,
            format!("Could not decode {} image.", media.mime),
        )
    })?;
    let (w, h) = (img.width() as u64, img.height() as u64);
    if w == 0 || h == 0 || w * h > MAX_IMAGE_PIXELS {
        return Err(ToolError::new(
            ErrCode::ResourceTooLarge,
            format!("Image is {w}x{h}; the pixel limit is {MAX_IMAGE_PIXELS}."),
        ));
    }
    let max = cfg.max_image_dimension as u64;
    let dim = w.max(h);
    if PASSTHROUGH.contains(&media.mime.as_str())
        && dim <= max
        && media.bytes.len() < MIB as usize
    {
        return Ok(media.clone());
    }
    let resized = if dim > max {
        img.resize(max as u32, max as u32, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    let rgb = resized.to_rgb8();
    let jpeg = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, cfg.jpeg_quality);
    use image::ImageEncoder;
    jpeg.write_image(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
        .map_err(|e| ToolError::new(ErrCode::Internal, format!("jpeg encode: {e}")))?;
    Ok(Media {
        bytes: out,
        mime: "image/jpeg".to_string(),
        base64: None,
    })
}

/// Deliver generated bytes: save to path or return inline base64 block.
pub struct Delivered {
    pub path: Option<String>,
    pub bytes: usize,
    pub mime: String,
    /// MCP content block with base64 payload when the result is small enough
    /// to be returned inline instead of (or in addition to) a file.
    pub block: Option<serde_json::Value>,
}

pub async fn deliver(
    bytes: Vec<u8>,
    mime: &str,
    kind: &str,
    cfg: &Config,
    save_path: Option<&str>,
) -> Res<Delivered> {
    let max_inline = match kind {
        "image" => cfg.max_inline_image,
        "audio" => cfg.max_inline_audio,
        "video" => cfg.max_inline_video,
        _ => 0,
    };
    let inline = save_path.is_none() && kind != "video" && (bytes.len() as u64) <= max_inline;
    let mut out_path: Option<PathBuf> = None;
    if let Some(sp) = save_path {
        let mut p = resolve_output_path(sp, cfg)?;
        if p.extension().is_none() {
            p.set_extension(extension_for(mime));
        }
        out_path = Some(p);
    } else if !inline {
        let name = format!(
            "{kind}-{}.{}",
            uuid_suffix(),
            extension_for(mime)
        );
        let rel = Path::new("openrouter-output").join(name);
        out_path = Some(resolve_output_path(rel.to_str().unwrap(), cfg)?);
    }
    if let Some(p) = &out_path {
        write_atomic(p, &bytes).await?;
    }
    let block = inline.then(|| {
        serde_json::json!({
            "type": kind,
            "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "mimeType": mime,
        })
    });
    Ok(Delivered {
        path: out_path.map(|p| p.to_string_lossy().to_string()),
        bytes: bytes.len(),
        mime: mime.to_string(),
        block,
    })
}

pub fn match_extension(target: &str, mime: &str, kind: &str) -> String {
    if target.is_empty() || kind != "image" {
        return target.to_string();
    }
    let ext = Path::new(target)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let real = extension_for(mime);
    let is_image_ext = IMAGE_EXTENSIONS.contains(&ext.as_str()) || ext == "jpeg";
    if !is_image_ext || ext == real || (real == "jpg" && ext == "jpeg") {
        return target.to_string();
    }
    let dot = target.rfind('.').unwrap_or(target.len());
    format!("{}{}", &target[..dot], real)
}

pub fn target_for(save: Option<&str>, index: usize, total: usize) -> Option<String> {
    match save {
        None => None,
        Some(s) if total == 1 => Some(s.to_string()),
        Some(s) => {
            let p = Path::new(s);
            let stem = p
                .file_stem()
                .and_then(|x| x.to_str())
                .unwrap_or("");
            let ext = p
                .extension()
                .and_then(|x| x.to_str())
                .unwrap_or("");
            let dir = p.parent().unwrap_or(Path::new(""));
            let name = if ext.is_empty() {
                format!("{stem}-{}", index + 1)
            } else {
                format!("{stem}-{}.{}", index + 1, ext)
            };
            Some(dir.join(name).to_string_lossy().to_string())
        }
    }
}

/// Cap result text like the reference server.
pub fn cap_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max).collect();
    let suffix = format!("\n\n[truncated: {} more characters]", text.chars().count() - max);
    format!("{truncated}{suffix}")
}

pub fn usage_meta(usage: &Value) -> Option<Value> {
    let obj = usage.as_object()?;
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if v.is_number() {
            out.insert(k.clone(), v.clone());
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

/// Parse `data:<mime>;base64,<payload>` URLs returned by models.
pub fn parse_data_url(url: &str) -> Option<(String, String)> {
    if !url.starts_with("data:") {
        return None;
    }
    let (meta, payload) = url.split_once(',')?;
    let mime = meta[5..].split(';').next()?.to_string();
    Some((mime, payload.to_string()))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_magic() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nxxxx"), Some("image/png"));
        assert_eq!(sniff(b"\xff\xd8\xff\xe0xxxxxxxx"), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF89a12345678"), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\x00\x00\x00\x00WEBP"), Some("image/webp"));
        assert_eq!(sniff(b"RIFF\x00\x00\x00\x00WAVE"), Some("audio/wav"));
        assert_eq!(sniff(b"\x00\x00\x00\x18ftypisomxxxxxxxx"), Some("video/mp4"));
        assert_eq!(sniff(b"\x1a\x45\xdf\xa3xxxxxxxx"), Some("video/webm"));
        assert_eq!(sniff(b"fLaCxxxxxxxx"), Some("audio/flac"));
        assert_eq!(sniff(b"OggSxxxxxxxx"), Some("audio/ogg"));
        assert_eq!(sniff(b"ID3xxxxxxxxx"), Some("audio/mpeg"));
        assert_eq!(sniff(b"too short"), None);
    }

    #[test]
    fn data_url_parse() {
        let (mime, b64) = parse_data_url("data:image/png;base64,AAAA").unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(b64, "AAAA");
        assert!(parse_data_url("https://x/y.png").is_none());
    }

    #[test]
    fn extension_map() {
        assert_eq!(extension_for("image/png"), "png");
        assert_eq!(extension_for("audio/mpeg"), "mp3");
        assert_eq!(extension_for("video/mp4"), "mp4");
    }

    #[test]
    fn cap_text_limits() {
        let s = "a".repeat(10_000);
        let out = cap_text(&s, 100);
        assert!(out.len() <= 200);
    }
}
