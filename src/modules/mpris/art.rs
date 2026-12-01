//! Album art: `mpris:artUrl`, turned into a small texture for the popup.
//!
//! Nothing here runs unless the popup is open on a track whose art the bar has
//! not decoded yet (see `State::subscription`), and the result is kept, so a
//! frame never decodes anything.
//!
//! * A `file://` URL (Firefox, Chromium, most local players write the cover to
//!   a file) is read and downscaled directly. The player owns that file, so
//!   the bar does not copy it.
//! * An `http(s)://` URL (Spotify) is fetched once. The downscaled cover is
//!   written under `$XDG_CACHE_HOME/cosmicbar/art`, named by a hash of the URL,
//!   so the next play of the same album reads a few kilobytes off disk instead
//!   of going back to the network. The directory keeps the [`CACHE_ENTRIES`]
//!   most recently used covers.
//!
//! The fetch is `curl`, run once per new cover. A Rust HTTP client would mean
//! compiling a TLS stack into a status bar for one image per album; `curl` is
//! on every system that has a package manager, uses the system's CA store and
//! proxy settings, and its process is killed if the popup closes mid-fetch.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cosmic::widget::image::Handle;

/// Side of the decoded, square cover, in pixels. The popup draws it at
/// [`super::ART_SIZE`] logical pixels; this covers that at up to 2x.
pub const SIZE: u32 = 128;
/// Covers bigger than this are not album art.
const MAX_DOWNLOAD: u64 = 16 * 1024 * 1024;
const MAX_DIMENSION: u32 = 16_384;
const MAX_ALLOC: u64 = 192 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
/// About 4 MB of cached covers at most.
const CACHE_ENTRIES: usize = 200;

/// Where a cover comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    File(PathBuf),
    Web(url::Url),
}

/// What an `artUrl` points at, if it is something the bar can read.
fn source(art_url: &str) -> Option<Source> {
    let url = url::Url::parse(art_url.trim()).ok()?;
    match url.scheme() {
        "file" => url.to_file_path().ok().map(Source::File),
        "http" | "https" => Some(Source::Web(url)),
        _ => None,
    }
}

/// The cover at `art_url`, decoded and cut to a square at most [`SIZE`] a side.
/// `None` when there is none to be had; the caller remembers that too, so a
/// broken URL is not retried every time the popup opens.
pub async fn load(art_url: String) -> Option<Handle> {
    match source(&art_url)? {
        Source::File(path) => tokio::task::spawn_blocking(move || decode_file(&path))
            .await
            .ok()
            .flatten()
            .map(handle),
        Source::Web(url) => {
            let cached = cache_dir().join(cache_name(url.as_str()));
            let hit = cached.clone();
            if let Ok(Some(image)) = tokio::task::spawn_blocking(move || {
                let image = decode_file(&hit)?;
                // Used again: keep it out of the next prune.
                let _ = std::fs::File::options()
                    .append(true)
                    .open(&hit)
                    .and_then(|file| file.set_modified(std::time::SystemTime::now()));
                Some(image)
            })
            .await
            {
                return Some(handle(image));
            }
            let bytes = fetch(&url).await?;
            tokio::task::spawn_blocking(move || {
                let image = decode(image::ImageReader::new(std::io::Cursor::new(bytes)))?;
                if let Err(error) = store(&cached, &image) {
                    log::debug!("album art cache {}: {error}", cached.display());
                }
                Some(handle(image))
            })
            .await
            .ok()
            .flatten()
        }
    }
}

fn cache_dir() -> PathBuf {
    crate::persist::cache_dir().join("art")
}

/// A stable file name for `url`: FNV-1a, because the name has to survive a
/// toolchain upgrade and `DefaultHasher` promises no such thing.
fn cache_name(url: &str) -> String {
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}.png")
}

async fn fetch(url: &url::Url) -> Option<Vec<u8>> {
    let mut command = tokio::process::Command::new("curl");
    // Awaited from the runtime's worker thread, as `die_with_bar` needs.
    let output = crate::session::die_with_bar(&mut command)
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-time",
            &FETCH_TIMEOUT.as_secs().to_string(),
            "--max-filesize",
            &MAX_DOWNLOAD.to_string(),
            "--url",
            url.as_str(),
        ])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .inspect_err(|error| log::debug!("album art: cannot run curl: {error}"))
        .ok()?;
    if !output.status.success() {
        log::debug!(
            "album art {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return None;
    }
    (output.stdout.len() as u64 <= MAX_DOWNLOAD && !output.stdout.is_empty())
        .then_some(output.stdout)
}

fn decode_file(path: &Path) -> Option<image::RgbaImage> {
    decode(image::ImageReader::open(path).ok()?)
}

/// Decode within bounds, cut to a square and shrink to [`SIZE`].
fn decode<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
) -> Option<image::RgbaImage> {
    let mut reader = reader.with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits);
    let image = reader
        .decode()
        .inspect_err(|error| log::debug!("album art could not be decoded: {error}"))
        .ok()?;
    Some(square(image))
}

/// The middle square of `image`, at most [`SIZE`] a side.
///
/// The popup shows a cover as a square. A video's thumbnail is wide, and
/// leaving the cut to `ContentFit::Cover` paints the overflow over the title
/// beside it: the software renderer clips an image only to its layer, not to
/// its own bounds. Cutting it here also keeps the rounded corners on the
/// square that shows, and decodes fewer pixels into the texture.
fn square(image: image::DynamicImage) -> image::RgbaImage {
    let (width, height) = (image.width(), image.height());
    let side = width.min(height);
    let image = match width == height {
        true => image,
        false => image.crop_imm((width - side) / 2, (height - side) / 2, side, side),
    };
    match side > SIZE {
        true => image.thumbnail(SIZE, SIZE).to_rgba8(),
        false => image.to_rgba8(),
    }
}

fn handle(image: image::RgbaImage) -> Handle {
    let (width, height) = image.dimensions();
    Handle::from_rgba(width, height, image.into_raw())
}

/// Write the downscaled cover, then trim the directory to the most recently
/// used [`CACHE_ENTRIES`].
fn store(path: &Path, image: &image::RgbaImage) -> anyhow::Result<()> {
    let directory = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(directory)?;
    let staging = path.with_extension("png.new");
    image.save_with_format(&staging, image::ImageFormat::Png)?;
    std::fs::rename(&staging, path)?;
    prune(directory, CACHE_ENTRIES)
}

fn prune(directory: &Path, keep: usize) -> anyhow::Result<()> {
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "png"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    if entries.len() <= keep {
        return Ok(());
    }
    entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.0));
    for (_, path) in entries.drain(keep..) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_and_the_web_are_sources() {
        assert_eq!(
            source("file:///tmp/cover%201.jpg"),
            Some(Source::File(PathBuf::from("/tmp/cover 1.jpg")))
        );
        assert!(matches!(
            source("https://i.scdn.co/image/ab67"),
            Some(Source::Web(_))
        ));
        assert_eq!(source("data:image/png;base64,AAAA"), None);
        assert_eq!(source("/tmp/cover.jpg"), None, "not a URL");
        assert_eq!(source(""), None);
    }

    #[test]
    fn cache_names_are_stable_and_distinct() {
        // Pinned: a changed name orphans every cover already cached.
        assert_eq!(cache_name(""), "cbf29ce484222325.png");
        assert_ne!(cache_name("https://a/1"), cache_name("https://a/2"));
    }

    #[tokio::test]
    async fn a_local_cover_is_shrunk_to_size() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cover.png");
        let url = url::Url::from_file_path(&path).unwrap().to_string();
        let Some(Handle::Rgba { width, height, .. }) = load(url).await else {
            panic!("a png on disk decodes");
        };
        assert!(width == height && width <= SIZE);
        assert!(load("file:///nonexistent/cover.png".into()).await.is_none());
    }

    #[test]
    fn a_cover_is_cut_to_its_middle_square() {
        // A wide thumbnail, red on the left and right thirds, blue between.
        let wide = image::RgbaImage::from_fn(600, 200, |x, _| match x {
            200..400 => image::Rgba([0, 0, 255, 255]),
            _ => image::Rgba([255, 0, 0, 255]),
        });
        let cover = square(wide.into());
        assert_eq!(cover.dimensions(), (SIZE, SIZE));
        assert!(cover.pixels().all(|pixel| pixel.0 == [0, 0, 255, 255]));

        let small = image::RgbaImage::new(40, 90);
        assert_eq!(square(small.into()).dimensions(), (40, 40));
    }

    #[test]
    fn prune_keeps_the_most_recent() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path();
        let now = std::time::SystemTime::now();
        for (index, name) in ["old", "mid", "new"].iter().enumerate() {
            let path = directory.join(format!("{name}.png"));
            std::fs::write(&path, b"x").unwrap();
            std::fs::File::options()
                .append(true)
                .open(&path)
                .unwrap()
                .set_modified(now - Duration::from_secs(100 - index as u64 * 10))
                .unwrap();
        }
        prune(directory, 2).unwrap();
        assert!(!directory.join("old.png").exists());
        assert!(directory.join("mid.png").exists() && directory.join("new.png").exists());
    }
}
