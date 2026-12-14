//! Emoji images for the preview: fetched, decoded and resized off the UI
//! thread, cached on disk. Until an image is ready the preview shows none.
//! GIFs play once every frame is resized; the first one shows meanwhile.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, DynamicImage, ImageFormat};
use ratatui::buffer::Buffer;
use ratatui::layout::{Rect, Size};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{Resize, ResizeEncodeRender};
use tracing::{debug, info, warn};

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Past this, a GIF is cut: an emoji rarely has as many.
const MAX_FRAMES: usize = 200;
/// Browsers play GIF delays this short as 100 ms.
const MIN_DELAY: Duration = Duration::from_millis(20);
const DEFAULT_DELAY: Duration = Duration::from_millis(100);

/// Scaled up: emojis are small, the preview is big.
fn resize() -> Resize {
    Resize::Scale(None)
}

/// A decoded image: one frame, or a GIF's frames with their delays.
type Frames = Arc<Vec<(DynamicImage, Duration)>>;
type Loaded = (String, Result<Frames, String>);

/// A frame to resize for the image shown as `generation`.
struct Job {
    generation: u64,
    index: usize,
    protocol: StatefulProtocol,
    size: Size,
}

/// A slot is empty while its frame is in the resize thread.
struct Shown {
    url: String,
    generation: u64,
    slots: Vec<Option<StatefulProtocol>>,
    delays: Vec<Duration>,
    started: Instant,
}

pub struct Pictures {
    picker: Picker,
    fetch_tx: Sender<String>,
    loaded_rx: Receiver<Loaded>,
    resize_tx: Sender<Job>,
    resized_rx: Receiver<Job>,
    /// By URL. `None`: requested, or failed.
    images: HashMap<String, Option<Frames>>,
    shown: Option<Shown>,
    generation: u64,
}

impl Pictures {
    /// Asks the terminal which image protocol it speaks: call it before
    /// reading any key.
    pub fn new(cache_dir: PathBuf) -> Self {
        let picker = Picker::from_query_stdio().unwrap_or_else(|e| {
            warn!("can't query the terminal's image support ({e}), using halfblocks");
            Picker::halfblocks()
        });
        info!(protocol = ?picker.protocol_type(), "image protocol");
        Self::with_picker(picker, cache_dir)
    }

    /// Halfblocks, no terminal query: for tests.
    #[cfg(test)]
    pub fn halfblocks(cache_dir: PathBuf) -> Self {
        Self::with_picker(Picker::halfblocks(), cache_dir)
    }

    fn with_picker(picker: Picker, cache_dir: PathBuf) -> Self {
        let (fetch_tx, fetch_rx) = mpsc::channel::<String>();
        let (loaded_tx, loaded_rx) = mpsc::channel();
        let span = tracing::Span::current();
        std::thread::spawn(move || {
            for url in fetch_rx {
                let result = span
                    .in_scope(|| load(&cache_dir, &url))
                    .map(Arc::new)
                    .map_err(|e| format!("{e:#}"));
                if loaded_tx.send((url, result)).is_err() {
                    return;
                }
            }
        });
        let (resize_tx, resize_rx) = mpsc::channel::<Job>();
        let (resized_tx, resized_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for mut job in resize_rx {
                job.protocol.resize_encode(&resize(), job.size);
                if let Some(Err(e)) = job.protocol.last_encoding_result() {
                    warn!("can't resize the emoji image: {e}");
                }
                if resized_tx.send(job).is_err() {
                    return;
                }
            }
        });
        Self {
            picker,
            fetch_tx,
            loaded_rx,
            resize_tx,
            resized_rx,
            images: HashMap::new(),
            shown: None,
            generation: 0,
        }
    }

    /// Takes in what the threads finished.
    pub fn poll(&mut self) {
        while let Ok((url, result)) = self.loaded_rx.try_recv() {
            let frames = result
                .inspect_err(|e| warn!(url, "can't load the emoji image: {e}"))
                .ok();
            self.images.insert(url, frames);
        }
        while let Ok(job) = self.resized_rx.try_recv() {
            if let Some(shown) = &mut self.shown
                && shown.generation == job.generation
            {
                shown.slots[job.index] = Some(job.protocol);
            }
        }
    }

    /// Draws `url`'s image in `area` if it's ready, asks for it otherwise.
    pub fn render(&mut self, url: &str, area: Rect, buf: &mut Buffer) {
        let frames = match self.images.get(url) {
            Some(Some(frames)) => Arc::clone(frames),
            Some(None) => return,
            None => {
                self.images.insert(url.to_string(), None);
                let _ = self.fetch_tx.send(url.to_string());
                return;
            }
        };
        if self.shown.as_ref().is_none_or(|s| s.url != url) {
            self.generation += 1;
            self.shown = Some(Shown {
                url: url.to_string(),
                generation: self.generation,
                slots: frames
                    .iter()
                    .map(|(image, _)| Some(self.picker.new_resize_protocol(image.clone())))
                    .collect(),
                delays: frames.iter().map(|(_, delay)| *delay).collect(),
                started: Instant::now(),
            });
        }
        let Some(shown) = &mut self.shown else {
            return;
        };

        // Frames not sized for `area` go to the resize thread.
        let size = Size::from(area);
        for (index, slot) in shown.slots.iter_mut().enumerate() {
            if let Some(protocol) = slot
                && let Some(size) = protocol.needs_resize(&resize(), size)
                && let Some(protocol) = slot.take()
            {
                let _ = self.resize_tx.send(Job {
                    generation: shown.generation,
                    index,
                    protocol,
                    size,
                });
            }
        }

        let ready = |slot: &Option<StatefulProtocol>| {
            slot.as_ref()
                .is_some_and(|p| p.needs_resize(&resize(), size).is_none())
        };
        let index = if shown.slots.iter().all(ready) {
            frame_at(&shown.delays, shown.started.elapsed())
        } else {
            0
        };
        if ready(&shown.slots[index])
            && let Some(protocol) = &mut shown.slots[index]
        {
            protocol.render(area, buf);
        }
    }
}

/// The frame to show `elapsed` into the loop.
fn frame_at(delays: &[Duration], elapsed: Duration) -> usize {
    let total: Duration = delays.iter().sum();
    if total.is_zero() {
        return 0;
    }
    let mut t = Duration::from_nanos((elapsed.as_nanos() % total.as_nanos()) as u64);
    for (i, delay) in delays.iter().enumerate() {
        if t < *delay {
            return i;
        }
        t -= *delay;
    }
    delays.len() - 1
}

/// From the disk cache, or downloaded into it. A URL never changes content:
/// Slack gives an edited emoji a new one.
#[tracing::instrument(name = "picture.load", skip(cache_dir))]
fn load(cache_dir: &Path, url: &str) -> Result<Vec<(DynamicImage, Duration)>> {
    let path = cache_dir.join(file_name(url));
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => {
            let bytes = fetch(url)?;
            if let Err(e) =
                std::fs::create_dir_all(cache_dir).and_then(|()| std::fs::write(&path, &bytes))
            {
                warn!("can't cache the emoji image: {e}");
            }
            debug!(bytes = bytes.len(), "fetched");
            bytes
        }
    };
    decode(&bytes)
}

/// A GIF's frames, or the one image.
fn decode(bytes: &[u8]) -> Result<Vec<(DynamicImage, Duration)>> {
    if image::guess_format(bytes).ok() == Some(ImageFormat::Gif) {
        let frames: Vec<_> = GifDecoder::new(Cursor::new(bytes))
            .context("can't decode the GIF")?
            .into_frames()
            .take(MAX_FRAMES)
            .map(|frame| {
                let frame = frame?;
                let delay = Duration::from(frame.delay());
                let delay = if delay < MIN_DELAY {
                    DEFAULT_DELAY
                } else {
                    delay
                };
                Ok((DynamicImage::from(frame.into_buffer()), delay))
            })
            .collect::<Result<_, image::ImageError>>()
            .context("can't decode the GIF")?;
        if !frames.is_empty() {
            debug!(frames = frames.len(), "animated");
            return Ok(frames);
        }
    }
    let image = image::load_from_memory(bytes).context("can't decode")?;
    Ok(vec![(image, Duration::ZERO)])
}

fn fetch(url: &str) -> Result<Vec<u8>> {
    let res = reqwest::blocking::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()?
        .get(url)
        .send()
        .context("can't reach")?
        .error_for_status()?;
    Ok(res.bytes()?.to_vec())
}

/// The URL with anything but letters, digits, `.` and `-` turned into `_`.
fn file_name(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use image::codecs::gif::GifEncoder;
    use image::{Delay, Frame, Rgba, RgbaImage};
    use ratatui::style::Color;

    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn png() -> Vec<u8> {
        let mut png = Vec::new();
        DynamicImage::new_rgba8(4, 4)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        png
    }

    /// A red then a blue frame.
    fn gif(delays_ms: [u32; 2]) -> Vec<u8> {
        let mut gif = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut gif);
            for (color, delay) in [[255, 0, 0, 255], [0, 0, 255, 255]]
                .into_iter()
                .zip(delays_ms)
            {
                let image = RgbaImage::from_pixel(4, 4, Rgba(color));
                let frame = Frame::from_parts(image, 0, 0, Delay::from_numer_denom_ms(delay, 1));
                encoder.encode_frame(frame).unwrap();
            }
        }
        gif
    }

    #[test]
    fn names_cache_files_after_the_url() {
        assert_eq!(
            file_name("https://emoji.slack-edge.com/T1/party/ab12.gif"),
            "emoji.slack-edge.com_T1_party_ab12.gif"
        );
    }

    #[test]
    fn decodes_every_gif_frame_with_its_delay() {
        let frames = decode(&gif([50, 0])).unwrap();
        let delays: Vec<_> = frames.iter().map(|(_, d)| *d).collect();
        assert_eq!(
            delays,
            [ms(50), DEFAULT_DELAY],
            "a zero delay plays as 100 ms"
        );
        assert_eq!(
            frames[1].0.to_rgba8().get_pixel(0, 0),
            &Rgba([0, 0, 255, 255])
        );
    }

    #[test]
    fn decodes_a_still_image_as_one_frame() {
        let frames = decode(&png()).unwrap();
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn loops_through_frames_by_their_delays() {
        let delays = [ms(50), ms(100)];
        assert_eq!(frame_at(&delays, ms(0)), 0);
        assert_eq!(frame_at(&delays, ms(49)), 0);
        assert_eq!(frame_at(&delays, ms(50)), 1);
        assert_eq!(frame_at(&delays, ms(149)), 1);
        assert_eq!(frame_at(&delays, ms(150)), 0, "loops");
        assert_eq!(frame_at(&[Duration::ZERO], ms(1000)), 0);
    }

    #[test]
    fn renders_once_loaded_and_resized() {
        let dir = std::env::temp_dir().join(format!("mood-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = "https://example.invalid/e.gif";
        std::fs::write(dir.join(file_name(url)), gif([50, 50])).unwrap();

        let mut pictures = Pictures::halfblocks(dir.clone());
        let area = Rect::new(0, 0, 4, 2);
        let mut buf = Buffer::empty(area);
        let deadline = Instant::now() + Duration::from_secs(5);
        // Asks, loads, resizes both frames, then draws.
        // Halfblocks draw a plain image as colored spaces.
        while buf.content.iter().all(|c| c.bg == Color::Reset) {
            assert!(Instant::now() < deadline, "never drawn");
            pictures.render(url, area, &mut buf);
            std::thread::sleep(ms(10));
            pictures.poll();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
