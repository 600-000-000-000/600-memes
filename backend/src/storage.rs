//! Meme metadata (`memes.json`), uploaded files and thumbnails.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use image::codecs::gif::{GifDecoder, GifEncoder, Repeat};
use image::imageops::FilterType;
use image::{
    AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageError, ImageReader, Limits, Rgba,
    RgbaImage,
};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

pub const MAX_FILE_SIZE: usize = 50 * 1024 * 1024;
const THUMB_SIZE: u32 = 600;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);

const ALLOWED_MIME: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/avif",
    "video/mp4",
    "video/webm",
    "video/ogg",
    "video/quicktime",
    "video/x-matroska",
];

pub type Meme = Map<String, Value>;

pub struct Storage {
    uploads_dir: PathBuf,
    memes_file: PathBuf,
    lock: Mutex<()>,
}

/// Filenames must be lowercase alphanumeric with underscores and a single dot
/// extension (`^[a-z0-9][a-z0-9_]*\.[a-z0-9]+$`). Enforced when generating names
/// and re-checked before filesystem operations so path traversal is impossible
/// even with a corrupt DB.
pub fn is_safe_filename(name: &str) -> bool {
    let Some((stem, ext)) = name.split_once('.') else {
        return false;
    };
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    stem.chars().next().is_some_and(alnum)
        && stem.chars().all(|c| alnum(c) || c == '_')
        && !ext.is_empty()
        && ext.chars().all(alnum)
}

pub fn validate_mime(content_type: Option<&str>, filename: &str) -> Result<String, String> {
    let raw = content_type
        .map(str::to_owned)
        .or_else(|| {
            mime_guess::from_path(filename)
                .first_raw()
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mime = raw.split(';').next().unwrap_or("").trim().to_lowercase();
    if ALLOWED_MIME.contains(&mime.as_str()) {
        Ok(mime)
    } else {
        Err(format!(
            "MIME type not allowed: {}",
            if mime.is_empty() { "unknown" } else { &mime }
        ))
    }
}

fn mime_ext(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/avif" => ".avif",
        "video/mp4" => ".mp4",
        "video/webm" => ".webm",
        "video/ogg" => ".ogv",
        "video/quicktime" => ".mov",
        "video/x-matroska" => ".mkv",
        _ => "",
    }
}

fn stem(filename: &str) -> &str {
    Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename)
}

/// UTC timestamp like `2026-12-18T08:25:00Z`.
fn now_iso() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_utc(secs as i64)
}

fn format_utc(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Largest size fitting in THUMB_SIZE x THUMB_SIZE, preserving aspect, never upscaling.
fn fit(w: u32, h: u32) -> (u32, u32) {
    if w <= THUMB_SIZE && h <= THUMB_SIZE {
        return (w, h);
    }
    let scale = (THUMB_SIZE as f64 / w as f64).min(THUMB_SIZE as f64 / h as f64);
    (
        ((w as f64 * scale).round() as u32).max(1),
        ((h as f64 * scale).round() as u32).max(1),
    )
}

/// Name of the thumbnail of `filename`: GIFs keep their format, the rest become JPEG.
pub fn thumb_filename(filename: &str, mime: &str) -> String {
    let ext = if mime == "image/gif" { "gif" } else { "jpg" };
    format!("{}_thumb.{ext}", stem(filename))
}

/// Bounds on what thumbnailing a GIF may cost. A tiny, highly compressible file
/// can describe gigabytes of pixels.
#[derive(Clone, Copy)]
struct GifCaps {
    /// Largest canvas that is decoded at all; bounds memory.
    canvas_pixels: u64,
    /// Canvas size times frame count up to which the thumbnail is animated;
    /// bounds the time spent.
    total_pixels: u64,
}

const GIF_CAPS: GifCaps = GifCaps {
    canvas_pixels: 4096 * 4096,
    total_pixels: 500_000_000,
};

enum GifOutcome {
    Written,
    NoFrames,
    OverCap,
}

type ThumbError = Box<dyn std::error::Error + Send + Sync>;

/// Writes an animated thumbnail, or a still one if the GIF exceeds `caps`.
fn thumb_gif(src: &Path, dst: &Path, caps: GifCaps) -> Result<bool, ThumbError> {
    // Frames are written as they are decoded, so go through a temporary file to
    // never leave a partial thumbnail behind.
    let tmp = dst.with_extension("gif.tmp");
    let res = (|| -> Result<bool, ThumbError> {
        let mut outcome = encode_gif_thumb(src, &tmp, caps, false)?;
        if matches!(outcome, GifOutcome::OverCap) {
            outcome = encode_gif_thumb(src, &tmp, caps, true)?;
        }
        match outcome {
            GifOutcome::Written => {}
            GifOutcome::NoFrames => return Ok(false),
            // Not even the first frame fits the caps.
            GifOutcome::OverCap => write_gif_placeholder(src, &tmp)?,
        }
        std::fs::rename(&tmp, dst)?;
        Ok(true)
    })();
    if !matches!(res, Ok(true)) {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Streams `src` into a thumbnail at `dst`, holding one frame at a time.
fn encode_gif_thumb(
    src: &Path,
    dst: &Path,
    caps: GifCaps,
    first_frame_only: bool,
) -> Result<GifOutcome, ThumbError> {
    let mut decoder = GifDecoder::new(std::io::BufReader::new(std::fs::File::open(src)?))?;
    let (width, height) = decoder.dimensions();
    let canvas = u64::from(width) * u64::from(height);
    if canvas > caps.canvas_pixels {
        return Ok(GifOutcome::OverCap);
    }
    // The decoder needs up to three RGBA buffers: previous, raw and composited
    // frame. This also rejects frames far larger than the canvas.
    let mut limits = Limits::no_limits();
    limits.max_alloc = Some(caps.canvas_pixels.saturating_mul(3 * 4));
    decoder.set_limits(limits)?;

    let mut out = std::io::BufWriter::new(std::fs::File::create(dst)?);
    let mut total = 0u64;
    {
        let mut enc = GifEncoder::new_with_speed(&mut out, 10);
        enc.set_repeat(Repeat::Infinite)?;
        for frame in decoder.into_frames() {
            let frame = match frame {
                Ok(f) => f,
                Err(ImageError::Limits(_)) => return Ok(GifOutcome::OverCap),
                Err(e) => return Err(e.into()),
            };
            total = total.saturating_add(canvas);
            if !first_frame_only && total > caps.total_pixels {
                return Ok(GifOutcome::OverCap);
            }
            enc.encode_frame(resize_frame(frame))?;
            if first_frame_only {
                break;
            }
        }
    }
    // Dropping the encoder wrote the GIF trailer.
    out.flush()?;
    Ok(if total == 0 {
        GifOutcome::NoFrames
    } else {
        GifOutcome::Written
    })
}

fn resize_frame(frame: Frame) -> Frame {
    let delay = frame.delay();
    let buf = frame.into_buffer();
    let (w, h) = fit(buf.width(), buf.height());
    let buf = if (w, h) == buf.dimensions() {
        buf
    } else {
        image::imageops::resize(&buf, w, h, FilterType::Lanczos3)
    };
    Frame::from_parts(buf, 0, 0, delay)
}

/// A plain grey thumbnail with the aspect ratio of `src`, read from its header.
fn write_gif_placeholder(src: &Path, dst: &Path) -> Result<(), ThumbError> {
    let decoder = GifDecoder::new(std::io::BufReader::new(std::fs::File::open(src)?))?;
    let (width, height) = decoder.dimensions();
    let (w, h) = fit(width.max(1), height.max(1));
    let grey = RgbaImage::from_pixel(w, h, Rgba([128, 128, 128, 255]));
    let mut out = std::io::BufWriter::new(std::fs::File::create(dst)?);
    GifEncoder::new_with_speed(&mut out, 10).encode_frame(Frame::new(grey))?;
    out.flush()?;
    Ok(())
}

fn thumb_still(src: &Path, dst: &Path) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let img = ImageReader::open(src)?.with_guessed_format()?.decode()?;
    let (w, h) = fit(img.width(), img.height());
    let img = DynamicImage::ImageRgb8(img.to_rgb8());
    let img = if (w, h) == (img.width(), img.height()) {
        img
    } else {
        img.resize_exact(w, h, FilterType::Lanczos3)
    };
    let mut out = std::io::BufWriter::new(std::fs::File::create(dst)?);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&img)?;
    Ok(())
}

async fn ffmpeg_thumb(src: &Path, dst: &Path, scale: &str) -> bool {
    let child = tokio::process::Command::new("ffmpeg")
        .args(["-y", "-i"])
        .arg(src)
        .args(["-ss", "0", "-vframes", "1", "-vf", scale])
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(FFMPEG_TIMEOUT, child).await {
        Ok(Ok(out)) if out.status.success() && dst.exists() => true,
        Ok(Ok(out)) => {
            let err = String::from_utf8_lossy(&out.stderr);
            let tail: String = err
                .chars()
                .rev()
                .take(200)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            tracing::warn!("ffmpeg thumbnail failed for {}: {tail}", src.display());
            false
        }
        Ok(Err(e)) => {
            tracing::warn!("ffmpeg could not run for {}: {e}", src.display());
            false
        }
        Err(_) => {
            tracing::warn!("ffmpeg timed out for {}", src.display());
            false
        }
    }
}

impl Storage {
    pub fn new(uploads_dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&uploads_dir)?;
        Ok(Self {
            memes_file: uploads_dir.join("memes.json"),
            uploads_dir,
            lock: Mutex::new(()),
        })
    }

    pub fn uploads_dir(&self) -> &Path {
        &self.uploads_dir
    }

    fn thumb_path(&self, filename: &str, mime: &str) -> PathBuf {
        self.uploads_dir.join(thumb_filename(filename, mime))
    }

    fn safe_path(&self, filename: &str) -> Result<PathBuf, String> {
        if !is_safe_filename(filename) {
            return Err(format!("Unsafe filename: {filename:?}"));
        }
        Ok(self.uploads_dir.join(filename))
    }

    async fn load(&self) -> std::io::Result<Vec<Meme>> {
        match tokio::fs::read(&self.memes_file).await {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    async fn write(&self, memes: &[Meme]) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(memes).map_err(std::io::Error::other)?;
        // Write atomically so a crash never leaves a truncated memes.json.
        let tmp = self.memes_file.with_extension("json.tmp");
        tokio::fs::write(&tmp, json).await?;
        tokio::fs::rename(&tmp, &self.memes_file).await
    }

    /// All memes, newest first.
    pub async fn get_memes(&self) -> std::io::Result<Vec<Meme>> {
        let mut memes = self.load().await?;
        let key = |m: &Meme| {
            m.get("uploaded_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        memes.sort_by_key(|m| std::cmp::Reverse(key(m)));
        Ok(memes)
    }

    pub async fn find(&self, filename: &str) -> std::io::Result<Option<Meme>> {
        Ok(self
            .load()
            .await?
            .into_iter()
            .find(|m| m.get("filename").and_then(Value::as_str) == Some(filename)))
    }

    /// Writes the file under a generated safe name; returns `(filename, url)`.
    pub async fn save_upload(
        &self,
        bytes: &[u8],
        original_name: &str,
        mime: &str,
    ) -> std::io::Result<(String, String)> {
        let raw_ext = Path::new(original_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let clean: String = raw_ext
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            .collect();
        let ext = if clean.is_empty() {
            mime_ext(mime).to_owned()
        } else {
            format!(".{clean}")
        };
        let sha = hex::encode(Sha256::digest(bytes));
        let id = uuid::Uuid::new_v4().simple().to_string();
        let filename = format!("{}_{}{ext}", &sha[..12], &id[..8]);
        tokio::fs::write(self.uploads_dir.join(&filename), bytes).await?;
        let url = format!("/uploads/{filename}");
        Ok((filename, url))
    }

    pub async fn generate_thumbnail(&self, filename: &str, mime: &str) -> bool {
        let src = match self.safe_path(filename) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("Thumbnail generation failed for {filename}: {e}");
                return false;
            }
        };
        let dst = self.thumb_path(filename, mime);

        if mime.starts_with("video/") {
            return ffmpeg_thumb(&src, &dst, &format!("scale={THUMB_SIZE}:-2")).await;
        }
        if !mime.starts_with("image/") {
            return false;
        }

        let is_gif = mime == "image/gif";
        let (s, d) = (src.clone(), dst.clone());
        let res = tokio::task::spawn_blocking(move || {
            if is_gif {
                thumb_gif(&s, &d, GIF_CAPS)
            } else {
                thumb_still(&s, &d).map(|_| true)
            }
        })
        .await;
        match res {
            Ok(Ok(ok)) => ok,
            Ok(Err(e)) if !is_gif => {
                // Formats the image crate can't decode (e.g. AVIF) fall back to ffmpeg.
                tracing::debug!("image decode failed for {filename} ({e}), trying ffmpeg");
                let scale = format!(
                    "scale='min({THUMB_SIZE},iw)':'min({THUMB_SIZE},ih)':force_original_aspect_ratio=decrease"
                );
                ffmpeg_thumb(&src, &dst, &scale).await
            }
            Ok(Err(e)) => {
                tracing::warn!("Thumbnail generation failed for {filename}: {e}");
                false
            }
            Err(e) => {
                tracing::warn!("Thumbnail task panicked for {filename}: {e}");
                false
            }
        }
    }

    pub async fn append_meme(
        &self,
        filename: &str,
        url: &str,
        pubkey: &str,
        mime: &str,
        name: Option<&str>,
        avatar: Option<&str>,
    ) -> std::io::Result<()> {
        let _guard = self.lock.lock().await;
        let mut memes = self.load().await?;
        let mut entry = Meme::new();
        entry.insert("filename".into(), filename.into());
        entry.insert("url".into(), url.into());
        entry.insert("uploaded_at".into(), now_iso().into());
        entry.insert("uploader_pubkey".into(), pubkey.into());
        entry.insert("mime_type".into(), mime.into());
        if let Some(n) = name.filter(|n| !n.is_empty()) {
            entry.insert("uploader_name".into(), n.into());
        }
        if let Some(a) = avatar.filter(|a| !a.is_empty()) {
            entry.insert("uploader_avatar".into(), a.into());
        }
        memes.push(entry);
        self.write(&memes).await
    }

    /// Removes the meme entry, its file and thumbnails. Returns false if not found.
    pub async fn delete_meme(&self, filename: &str) -> Result<bool, String> {
        let path = self.safe_path(filename)?;
        let _guard = self.lock.lock().await;
        let memes = self.load().await.map_err(|e| e.to_string())?;
        let before = memes.len();
        let memes: Vec<Meme> = memes
            .into_iter()
            .filter(|m| m.get("filename").and_then(Value::as_str) != Some(filename))
            .collect();
        if memes.len() == before {
            return Ok(false);
        }
        self.write(&memes).await.map_err(|e| e.to_string())?;
        let s = stem(filename);
        for p in [
            path,
            self.uploads_dir.join(format!("{s}_thumb.jpg")),
            self.uploads_dir.join(format!("{s}_thumb.gif")),
        ] {
            match tokio::fs::remove_file(&p).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!("could not remove {}: {e}", p.display()),
            }
        }
        Ok(true)
    }

    /// Generates any missing thumbnails (run once at startup).
    pub async fn backfill_thumbnails(&self) {
        let memes = match self.load().await {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("Thumbnail check: could not read memes.json: {e}");
                return;
            }
        };
        let field = |m: &Meme, k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let to_fill: Vec<_> = memes
            .iter()
            .map(|m| (field(m, "filename"), field(m, "mime_type")))
            .filter(|(f, mime)| !self.thumb_path(f, mime).exists())
            .collect();
        if to_fill.is_empty() {
            tracing::info!("Thumbnail check: all {} memes have thumbnails", memes.len());
            return;
        }
        tracing::info!(
            "Thumbnail check: generating thumbnails for {}/{} memes…",
            to_fill.len(),
            memes.len()
        );
        let mut ok = 0;
        for (f, mime) in &to_fill {
            if self.generate_thumbnail(f, mime).await {
                ok += 1;
            }
        }
        tracing::info!(
            "Thumbnail check: done — {ok} generated, {} failed",
            to_fill.len() - ok
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_filenames() {
        assert!(is_safe_filename("abc123_def.png"));
        assert!(!is_safe_filename("../etc.png"));
        assert!(!is_safe_filename("_a.png"));
        assert!(!is_safe_filename("a.b.png"));
        assert!(!is_safe_filename("A.png"));
        assert!(!is_safe_filename("a."));
        assert!(!is_safe_filename("noext"));
    }

    #[test]
    fn mime_validation() {
        assert_eq!(
            validate_mime(Some("image/PNG; charset=x"), "a").unwrap(),
            "image/png"
        );
        assert_eq!(validate_mime(None, "a.mp4").unwrap(), "video/mp4");
        assert_eq!(
            validate_mime(Some("text/html"), "a.png").unwrap_err(),
            "MIME type not allowed: text/html"
        );
        assert_eq!(
            validate_mime(None, "a").unwrap_err(),
            "MIME type not allowed: unknown"
        );
    }

    #[test]
    fn utc_format() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc(1_797_582_245), "2026-12-18T08:24:05Z");
    }

    #[test]
    fn fit_never_upscales() {
        assert_eq!(fit(100, 50), (100, 50));
        assert_eq!(fit(1200, 600), (600, 300));
        assert_eq!(fit(300, 1800), (100, 600));
    }

    /// Writes a GIF of `frames` distinct frames to `path`.
    fn write_gif(path: &Path, w: u32, h: u32, frames: u8) {
        let mut enc = GifEncoder::new(std::fs::File::create(path).unwrap());
        for i in 0..frames {
            let buf = RgbaImage::from_pixel(w, h, Rgba([i * 40, 0, 0, 255]));
            enc.encode_frame(Frame::new(buf)).unwrap();
        }
    }

    fn read_gif(path: &Path) -> Vec<Frame> {
        let file = std::io::BufReader::new(std::fs::File::open(path).unwrap());
        let decoder = GifDecoder::new(file).unwrap();
        decoder.into_frames().collect_frames().unwrap()
    }

    /// Thumbnails a fresh GIF and returns the thumbnail's frames.
    fn gif_thumb(w: u32, h: u32, frames: u8, caps: GifCaps) -> Vec<Frame> {
        let dir = std::env::temp_dir().join(format!("memes-gif-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, dst) = (dir.join("a.gif"), dir.join("a_thumb.gif"));
        write_gif(&src, w, h, frames);
        assert!(thumb_gif(&src, &dst, caps).unwrap());
        let thumb = read_gif(&dst);
        // Only the source and the thumbnail: no temporary file left over.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
        thumb
    }

    #[test]
    fn gif_thumbnail_stays_animated() {
        let thumb = gif_thumb(1200, 600, 5, GIF_CAPS);
        assert_eq!(thumb.len(), 5);
        assert_eq!(thumb[0].buffer().dimensions(), (600, 300));
    }

    #[test]
    fn gif_over_total_cap_gets_first_frame() {
        let caps = GifCaps {
            canvas_pixels: 64,
            total_pixels: 3 * 64,
        };
        assert_eq!(gif_thumb(8, 8, 3, caps).len(), 3);
        let thumb = gif_thumb(8, 8, 4, caps);
        assert_eq!(thumb.len(), 1);
        assert_eq!(thumb[0].buffer().get_pixel(0, 0).0, [0, 0, 0, 255]);
    }

    #[test]
    fn gif_over_canvas_cap_gets_placeholder() {
        let caps = GifCaps {
            canvas_pixels: 63,
            total_pixels: 1000,
        };
        let thumb = gif_thumb(8, 8, 3, caps);
        assert_eq!(thumb.len(), 1);
        assert_eq!(thumb[0].buffer().get_pixel(0, 0).0, [128, 128, 128, 255]);
    }
}
