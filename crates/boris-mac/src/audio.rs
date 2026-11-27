//! Audio playback for articles and notes.
//!
//! Decoding is done in Rust (Symphonia via rodio): Ogg Vorbis, MP3, AAC/M4A,
//! FLAC and WAV — including formats macOS's own frameworks don't play (Ogg).
//! A file is downloaded once into the cache, then played from disk, which
//! also makes seeking reliable.
//!
//! One dedicated thread owns the output device and the player; the UI sends
//! it [`Cmd`]s and polls [`status`]. Playback continues when another item is
//! opened.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Status {
    /// URL of the loaded (or loading) audio.
    pub src: Option<String>,
    pub loading: bool,
    pub playing: bool,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub error: Option<String>,
}

enum Cmd {
    Load { src: String, path: PathBuf },
    Toggle,
    Seek(Duration),
}

static TX: OnceLock<Sender<Cmd>> = OnceLock::new();
static STATUS: Mutex<Option<Status>> = Mutex::new(None);

fn set_status(f: impl FnOnce(&mut Status)) {
    let mut guard = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(Status::default));
}

pub fn status() -> Status {
    STATUS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

fn sender() -> &'static Sender<Cmd> {
    TX.get_or_init(|| {
        let (tx, rx) = channel();
        std::thread::Builder::new().name("boris-audio".into()).spawn(move || run(rx)).expect("audio thread");
        tx
    })
}

/// The audio thread: owns the output device and the current player.
fn run(rx: Receiver<Cmd>) {
    use rodio::Source;
    let sink = match rodio::DeviceSinkBuilder::open_default_sink() {
        Ok(s) => s,
        Err(e) => {
            boris_nostr::log(|| format!("audio: no output device: {e}"));
            set_status(|s| s.error = Some(format!("No audio output: {e}")));
            return;
        }
    };
    let mut player: Option<rodio::Player> = None;
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Cmd::Load { src, path }) => {
                if let Some(p) = player.take() {
                    p.stop();
                }
                let opened = std::fs::File::open(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|f| rodio::Decoder::new(std::io::BufReader::new(f)).map_err(|e| e.to_string()));
                match opened {
                    Ok(decoder) => {
                        let duration = decoder.total_duration().or_else(|| ogg_duration(&path, decoder.sample_rate().get()));
                        let p = rodio::Player::connect_new(sink.mixer());
                        if std::env::var_os("BORIS_DEV_MUTE").is_some() {
                            p.set_volume(0.0);
                        }
                        boris_nostr::log(|| format!("audio: playing {src} (duration {:?})", duration));
                        p.append(decoder);
                        p.play();
                        player = Some(p);
                        set_status(|s| {
                            *s = Status { src: Some(src), playing: true, duration, ..Default::default() };
                        });
                    }
                    Err(e) => {
                        boris_nostr::log(|| format!("audio: can't decode {src}: {e}"));
                        set_status(|s| {
                            s.loading = false;
                            s.playing = false;
                            s.error = Some(format!("Can't play this audio ({e})"));
                        })
                    }
                }
            }
            Ok(Cmd::Toggle) => {
                if let Some(p) = &player {
                    if p.empty() {
                        // Finished: play again from the start.
                        if let Some(src) = status().src {
                            let _ = sender_reload(&src);
                        }
                    } else if p.is_paused() {
                        p.play();
                    } else {
                        p.pause();
                    }
                }
            }
            Ok(Cmd::Seek(to)) => {
                if let Some(p) = &player {
                    let _ = p.try_seek(to);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if let Some(p) = &player {
            let (playing, position) = (!p.is_paused() && !p.empty(), p.get_pos());
            set_status(|s| {
                s.playing = playing;
                if !p.empty() {
                    s.position = position;
                }
            });
        }
    }
}

/// Reloads the last file (used to replay after the end).
fn sender_reload(src: &str) -> Option<()> {
    let path = PLAYED.lock().ok()?.clone()?;
    sender().send(Cmd::Load { src: src.to_string(), path }).ok()
}

static PLAYED: Mutex<Option<PathBuf>> = Mutex::new(None);

fn cache_path(dir: &Path, url: &str) -> PathBuf {
    let h = url.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    let ext = url.split(['?', '#']).next().and_then(|p| p.rsplit('.').next()).filter(|e| e.len() <= 5).unwrap_or("audio");
    dir.join(format!("{h:016x}.{ext}"))
}

/// Plays `src`, or toggles play/pause if it's already the loaded audio.
/// The file is downloaded into `cache_dir` first (once).
pub fn toggle(src: &str, http: reqwest::Client, cache_dir: PathBuf, rt: &tokio::runtime::Runtime) {
    let current = status();
    if current.src.as_deref() == Some(src) && !current.loading && current.error.is_none() {
        let _ = sender().send(Cmd::Toggle);
        return;
    }
    set_status(|s| *s = Status { src: Some(src.to_string()), loading: true, ..Default::default() });
    let src = src.to_string();
    rt.spawn(async move {
        match download(&http, &src, &cache_dir).await {
            Ok(path) => {
                if let Ok(mut p) = PLAYED.lock() {
                    *p = Some(path.clone());
                }
                let _ = sender().send(Cmd::Load { src, path });
            }
            Err(e) => set_status(|s| {
                s.loading = false;
                s.error = Some(e);
            }),
        }
    });
}

/// Seeks the loaded audio to a fraction (0–1) of its duration.
pub fn seek_fraction(fraction: f64) {
    if let Some(d) = status().duration {
        let _ = sender().send(Cmd::Seek(d.mul_f64(fraction.clamp(0.0, 1.0))));
    }
}

/// Plays/pauses whatever audio is loaded.
pub fn toggle_current() -> bool {
    if status().src.is_some() {
        let _ = sender().send(Cmd::Toggle);
        true
    } else {
        false
    }
}

async fn download(http: &reqwest::Client, url: &str, dir: &Path) -> Result<PathBuf, String> {
    let path = cache_path(dir, url);
    if path.exists() {
        return Ok(path);
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let res = http.get(url).send().await.and_then(|r| r.error_for_status()).map_err(|e| format!("Couldn't download the audio ({e})"))?;
    if res.content_length().is_some_and(|l| l > 500_000_000) {
        return Err("This audio file is too large.".into());
    }
    let bytes = res.bytes().await.map_err(|e| format!("Couldn't download the audio ({e})"))?;
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Duration of an Ogg file (Vorbis/Opus), which decoders don't report up
/// front: the last page's granule position is the total number of samples.
pub fn ogg_duration(path: &Path, sample_rate: u32) -> Option<Duration> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let tail = len.min(256 * 1024);
    f.seek(SeekFrom::Start(len - tail)).ok()?;
    let mut buf = Vec::with_capacity(tail as usize);
    f.read_to_end(&mut buf).ok()?;
    if &buf.get(..4)? != b"OggS" && !buf.windows(4).any(|w| w == b"OggS") {
        return None;
    }
    // Last page header: "OggS", version, flags, then the 64-bit granule position.
    let at = buf.windows(4).rposition(|w| w == b"OggS")?;
    let granule = u64::from_le_bytes(buf.get(at + 6..at + 14)?.try_into().ok()?);
    if granule == u64::MAX || sample_rate == 0 {
        return None;
    }
    // Opus always counts at 48 kHz.
    let is_opus = buf.windows(8).any(|w| w == b"OpusHead") || path.extension().is_some_and(|e| e == "opus");
    let rate = if is_opus { 48_000 } else { sample_rate as u64 };
    Some(Duration::from_secs_f64(granule as f64 / rate as f64))
}

/// "4:05" / "1:02:03".
pub fn format_time(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_format() {
        assert_eq!(format_time(Duration::from_secs(245)), "4:05");
        assert_eq!(format_time(Duration::from_secs(3723)), "1:02:03");
    }

    #[test]
    fn cache_path_keeps_extension() {
        let p = cache_path(Path::new("/c"), "https://a.com/x/talk.ogg?v=1");
        assert_eq!(p.extension().and_then(|e| e.to_str()), Some("ogg"));
    }
}
