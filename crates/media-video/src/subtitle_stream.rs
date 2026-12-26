#![forbid(unsafe_code)]
//! Live streaming subtitle session for instant playback on large MKV/Blu-ray files.
//!
//! Instead of waiting for `ffmpeg` to scan an entire 50 GB MKV from start to end,
//! embedded PGS and text tracks are demuxed from `start_pts_ns` via fast `-ss`
//! input seeking and parsed incrementally as packets arrive (< 0.3s to first cue).

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use viewer_core::error::Result;

use crate::ffi::{EmbeddedTextEvent, FfmpegFfiApi, FfmpegFfiSubtitleReader};
use crate::ffmpeg::{configure_hidden_command, FfmpegToolchain};
use crate::pgs::{
    load_external_pgs_subtitle, BitmapSubtitleTrack, DecodedBitmapSubtitle, PgsStreamParser,
};
use crate::subtitle::{load_external_subtitle, parse_srt, SubtitleCue, SubtitleTrackData};

const NS_PER_SECOND: u64 = 1_000_000_000;
/// Look-back window before current playback PTS when starting an embedded stream,
/// so a subtitle cue that began a few seconds earlier is still caught.
const EMBEDDED_SEEK_LOOKBACK_NS: u64 = 8 * NS_PER_SECOND;

enum SubtitleStore {
    Text(Arc<Mutex<SubtitleTrackData>>),
    Bitmap(Arc<Mutex<BitmapSubtitleTrack>>),
}

struct StreamWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StreamWorker {
    fn stop_now(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StreamWorker {
    fn drop(&mut self) {
        self.stop_now();
    }
}

/// Active subtitle session (static external file OR live-streaming embedded track).
pub struct LiveSubtitleSession {
    store: SubtitleStore,
    worker: Option<StreamWorker>,
    is_embedded: bool,
    stream_start_ns: u64,
}

impl LiveSubtitleSession {
    /// Loads a static external subtitle file (`.srt`, `.ass`, `.ssa`, `.vtt`, `.sup`).
    pub fn open_external(path: &Path, is_pgs: bool) -> Result<Self> {
        let store = if is_pgs {
            let track = load_external_pgs_subtitle(path)?;
            SubtitleStore::Bitmap(Arc::new(Mutex::new(track)))
        } else {
            let track = load_external_subtitle(path)?;
            SubtitleStore::Text(Arc::new(Mutex::new(track)))
        };
        Ok(Self {
            store,
            worker: None,
            is_embedded: false,
            stream_start_ns: 0,
        })
    }

    /// Starts streaming an embedded subtitle stream (`0:<stream_index>`) from
    /// `current_pts_ns` (minus a short look-back) so cues appear immediately even
    /// on multi-gigabyte Blu-ray MKVs.
    ///
    /// Prefers in-process [`FfmpegFfiSubtitleReader`] (zero `ffmpeg.exe` child
    /// processes) when `ffi_api` is available, and automatically falls back to
    /// the `ffmpeg` subprocess pipe when FFI is unavailable or the codec is
    /// handled only by FFmpeg's subtitle converter.
    pub fn open_embedded(
        ffi_api: Option<Arc<FfmpegFfiApi>>,
        toolchain: Option<&FfmpegToolchain>,
        video_path: &Path,
        stream_index: usize,
        is_pgs: bool,
        current_pts_ns: u64,
    ) -> Self {
        let seek_ns = current_pts_ns.saturating_sub(EMBEDDED_SEEK_LOOKBACK_NS);
        let seek_s = format!("{}.{:09}", seek_ns / NS_PER_SECOND, seek_ns % NS_PER_SECOND);
        let ffmpeg_bin = toolchain.map(|tc| tc.ffmpeg.clone());
        let path_owned = video_path.to_path_buf();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        if is_pgs {
            let track = Arc::new(Mutex::new(BitmapSubtitleTrack::default()));
            let track_bg = Arc::clone(&track);
            let handle = thread::Builder::new()
                .name("pgs-sub-stream".into())
                .spawn(move || {
                    // Fast path: in-process `libavformat` PGS packet demuxer.
                    if let Some(api) = ffi_api {
                        if api.supports_subtitle_demux() {
                            if let Ok(mut reader) = FfmpegFfiSubtitleReader::open(
                                api,
                                &path_owned,
                                stream_index,
                                true,
                                seek_ns,
                            ) {
                                let mut parser = PgsStreamParser::new(0);
                                let mut payload = Vec::with_capacity(8192);
                                while !stop_flag.load(Ordering::Acquire) {
                                    match reader.read_next_pgs_packet(&mut payload) {
                                        Ok(Some(pts_ns)) => {
                                            let mut guard =
                                                track_bg.lock().unwrap_or_else(|e| e.into_inner());
                                            parser.push_packet_ns(
                                                pts_ns,
                                                &payload,
                                                &mut guard.cues,
                                            );
                                        }
                                        Ok(None) | Err(_) => break,
                                    }
                                }
                                {
                                    let mut guard =
                                        track_bg.lock().unwrap_or_else(|e| e.into_inner());
                                    PgsStreamParser::finish(&mut guard.cues);
                                }
                                return;
                            }
                        }
                    }

                    // Fallback: `ffmpeg -c:s copy -f sup pipe:1`.
                    let Some(ffmpeg_bin) = ffmpeg_bin else {
                        return;
                    };
                    let mut cmd = Command::new(ffmpeg_bin);
                    configure_hidden_command(&mut cmd);
                    cmd.args(["-hide_banner", "-loglevel", "error", "-ss", &seek_s, "-i"])
                        .arg(&path_owned)
                        .args([
                            "-map",
                            &format!("0:{stream_index}"),
                            "-vn",
                            "-an",
                            "-c:s",
                            "copy",
                            "-f",
                            "sup",
                            "pipe:1",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null());
                    let Ok(mut child) = cmd.spawn() else {
                        return;
                    };
                    let Some(mut stdout) = child.stdout.take() else {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    };
                    let mut parser = PgsStreamParser::new(seek_ns);
                    let mut chunk = [0u8; 16_384];
                    while !stop_flag.load(Ordering::Acquire) {
                        let Ok(n) = stdout.read(&mut chunk) else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        let mut guard = track_bg.lock().unwrap_or_else(|e| e.into_inner());
                        parser.push_bytes(&chunk[..n], &mut guard.cues);
                    }
                    {
                        let mut guard = track_bg.lock().unwrap_or_else(|e| e.into_inner());
                        PgsStreamParser::finish(&mut guard.cues);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                })
                .ok();
            Self {
                store: SubtitleStore::Bitmap(track),
                worker: Some(StreamWorker { stop, handle }),
                is_embedded: true,
                stream_start_ns: seek_ns,
            }
        } else {
            let track = Arc::new(Mutex::new(SubtitleTrackData::default()));
            let track_bg = Arc::clone(&track);
            let handle = thread::Builder::new()
                .name("text-sub-stream".into())
                .spawn(move || {
                    // Fast path: in-process `libavformat` text packet demuxer.
                    if let Some(api) = ffi_api {
                        if api.supports_subtitle_demux() {
                            if let Ok(mut reader) = FfmpegFfiSubtitleReader::open(
                                api,
                                &path_owned,
                                stream_index,
                                false,
                                seek_ns,
                            ) {
                                while !stop_flag.load(Ordering::Acquire) {
                                    match reader.read_next_text_event() {
                                        Ok(Some(EmbeddedTextEvent::Cue(cue))) => {
                                            push_sorted_text_cue(cue, &track_bg);
                                        }
                                        Ok(Some(EmbeddedTextEvent::Clear { pts_ns })) => {
                                            close_open_text_cue(pts_ns, &track_bg);
                                        }
                                        Ok(None) | Err(_) => break,
                                    }
                                }
                                finalize_open_text_cues(&track_bg);
                                return;
                            }
                        }
                    }

                    // Fallback: `ffmpeg -f srt pipe:1`.
                    let Some(ffmpeg_bin) = ffmpeg_bin else {
                        return;
                    };
                    let mut cmd = Command::new(ffmpeg_bin);
                    configure_hidden_command(&mut cmd);
                    cmd.args(["-hide_banner", "-loglevel", "error", "-ss", &seek_s, "-i"])
                        .arg(&path_owned)
                        .args([
                            "-map",
                            &format!("0:{stream_index}"),
                            "-vn",
                            "-an",
                            "-f",
                            "srt",
                            "pipe:1",
                        ])
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null());
                    let Ok(mut child) = cmd.spawn() else {
                        return;
                    };
                    let Some(stdout) = child.stdout.take() else {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    };
                    let mut reader = BufReader::new(stdout);
                    let mut block = String::new();
                    let mut line = String::new();
                    while !stop_flag.load(Ordering::Acquire) {
                        line.clear();
                        let Ok(n) = reader.read_line(&mut line) else {
                            break;
                        };
                        if n == 0 {
                            if !block.trim().is_empty() {
                                push_srt_block(&block, seek_ns, &track_bg);
                            }
                            break;
                        }
                        if line.trim().is_empty() {
                            if !block.trim().is_empty() {
                                push_srt_block(&block, seek_ns, &track_bg);
                                block.clear();
                            }
                        } else {
                            block.push_str(&line);
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                })
                .ok();
            Self {
                store: SubtitleStore::Text(track),
                worker: Some(StreamWorker { stop, handle }),
                is_embedded: true,
                stream_start_ns: seek_ns,
            }
        }
    }

    /// True if this is an embedded stream whose seek window does not cover `pts_ns`
    /// (e.g. user jumped backwards before `stream_start_ns`, or jumped far ahead).
    pub fn needs_reseek_for(&self, pts_ns: u64) -> bool {
        if !self.is_embedded {
            return false;
        }
        if pts_ns < self.stream_start_ns {
            return true;
        }
        // If user jumped more than 90 seconds ahead of the highest buffered cue,
        // re-seeking is much faster than waiting for sequential scan.
        let latest_ns = self.latest_buffered_pts_ns();
        pts_ns > latest_ns.saturating_add(90 * NS_PER_SECOND)
    }

    fn latest_buffered_pts_ns(&self) -> u64 {
        match &self.store {
            SubtitleStore::Text(track) => track
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cues
                .last()
                .map_or(self.stream_start_ns, |c| c.start_ns),
            SubtitleStore::Bitmap(track) => track
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cues
                .last()
                .map_or(self.stream_start_ns, |c| c.start_ns),
        }
    }

    /// Returns active text subtitle lines at `pts_ns` (empty for bitmap tracks).
    pub fn active_text_cues_at(&self, pts_ns: u64) -> Vec<String> {
        match &self.store {
            SubtitleStore::Text(track) => {
                let guard = track.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .active_cues_at(pts_ns)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            }
            SubtitleStore::Bitmap(_) => Vec::new(),
        }
    }

    /// Returns the active PGS bitmap cue's `start_ns` key (for GPU texture caching).
    pub fn active_bitmap_cue_key_at(&self, pts_ns: u64) -> Option<u64> {
        match &self.store {
            SubtitleStore::Bitmap(track) => {
                let guard = track.lock().unwrap_or_else(|e| e.into_inner());
                let idx = guard.active_cue_index_at(pts_ns)?;
                Some(guard.cues[idx].start_ns)
            }
            SubtitleStore::Text(_) => None,
        }
    }

    /// Decodes the active PGS bitmap cue at `pts_ns` into straight RGBA8 bitmaps.
    pub fn decode_active_bitmap_cue_at(&self, pts_ns: u64) -> Vec<DecodedBitmapSubtitle> {
        match &self.store {
            SubtitleStore::Bitmap(track) => {
                let guard = track.lock().unwrap_or_else(|e| e.into_inner());
                let Some(idx) = guard.active_cue_index_at(pts_ns) else {
                    return Vec::new();
                };
                guard.decode_cue(idx)
            }
            SubtitleStore::Text(_) => Vec::new(),
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.stop_now();
        }
    }
}

fn push_srt_block(block: &str, offset_ns: u64, track: &Arc<Mutex<SubtitleTrackData>>) {
    let parsed = parse_srt(block);
    if parsed.cues.is_empty() {
        return;
    }
    let mut guard = track.lock().unwrap_or_else(|e| e.into_inner());
    for mut cue in parsed.cues {
        cue.start_ns = cue.start_ns.saturating_add(offset_ns);
        cue.end_ns = cue.end_ns.saturating_add(offset_ns);
        guard.cues.push(cue);
    }
}

fn push_sorted_text_cue(cue: SubtitleCue, track: &Arc<Mutex<SubtitleTrackData>>) {
    let mut guard = track.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = guard.cues.last_mut() {
        if prev.end_ns == u64::MAX && cue.start_ns > prev.start_ns {
            prev.end_ns = cue.start_ns;
        }
    }
    if guard
        .cues
        .last()
        .is_none_or(|last| last.start_ns <= cue.start_ns)
    {
        guard.cues.push(cue);
    } else {
        let pos = guard.cues.partition_point(|c| c.start_ns <= cue.start_ns);
        guard.cues.insert(pos, cue);
    }
}

fn close_open_text_cue(pts_ns: u64, track: &Arc<Mutex<SubtitleTrackData>>) {
    let mut guard = track.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(prev) = guard.cues.last_mut() {
        if prev.end_ns == u64::MAX && pts_ns > prev.start_ns {
            prev.end_ns = pts_ns;
        }
    }
}

fn finalize_open_text_cues(track: &Arc<Mutex<SubtitleTrackData>>) {
    let mut guard = track.lock().unwrap_or_else(|e| e.into_inner());
    for cue in &mut guard.cues {
        if cue.end_ns == u64::MAX {
            cue.end_ns = cue.start_ns.saturating_add(5 * NS_PER_SECOND);
        }
    }
}
