//! Windows WASAPI Exclusive IEC 61937 bitstream passthrough for Dolby Atmos
//! (TrueHD / E-AC3), AC3, DTS, and DTS-HD MA / DTS:X.
//!
//! All `unsafe` COM / WASAPI calls live exclusively in this module so
//! `media-video` and `viewer-app` remain `#![forbid(unsafe_code)]`.
//! Non-Windows targets compile cleanly with a stub returning an error so the
//! caller automatically falls back to multi-channel PCM.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use viewer_core::error::{MediaError, Result};

/// Compressed surround bitstream codec transported inside IEC 61937 frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitstreamCodec {
    /// Dolby Digital (AC-3): 2ch 16-bit @ 48 kHz (or 44.1 kHz).
    Ac3,
    /// Dolby Digital Plus (E-AC-3 / DD+ Atmos): 2ch 16-bit @ 192 kHz (4× base rate).
    Eac3,
    /// Dolby TrueHD / Dolby Atmos (HDMI HBR MAT 2.0): 8ch 16-bit @ 192 kHz.
    TrueHd,
    /// DTS Core (5.1): 2ch 16-bit @ 48 kHz (or 44.1 kHz).
    Dts,
    /// DTS-HD MA / DTS-HD HRA / DTS:X (HDMI HBR): 8ch 16-bit @ 192 kHz.
    DtsHd,
}

impl BitstreamCodec {
    /// Classifies an FFmpeg codec name + optional ffprobe profile into a
    /// supported IEC 61937 bitstream codec, or `None` for non-bitstream codecs.
    pub fn from_codec_and_profile(codec: &str, profile: Option<&str>) -> Option<Self> {
        let lower = codec.to_ascii_lowercase();
        let prof_upper = profile.unwrap_or_default().to_ascii_uppercase();
        match lower.as_str() {
            "ac3" => Some(Self::Ac3),
            "eac3" => Some(Self::Eac3),
            "truehd" | "mlp" => Some(Self::TrueHd),
            "dts" | "dca" => {
                if prof_upper.contains("DTS-HD")
                    || prof_upper.contains("DTS:X")
                    || prof_upper.contains("MA")
                    || prof_upper.contains("HRA")
                {
                    Some(Self::DtsHd)
                } else {
                    Some(Self::Dts)
                }
            }
            _ => None,
        }
    }

    /// True for HDMI High-Bitrate (HBR) 8ch 192 kHz formats (TrueHD / DTS-HD).
    pub fn is_hbr(self) -> bool {
        matches!(self, Self::TrueHd | Self::DtsHd)
    }

    /// True when FFmpeg's `spdif` muxer should be given `-dtshd_rate 768000`.
    pub fn needs_dtshd_rate(self) -> bool {
        matches!(self, Self::DtsHd)
    }

    /// IEC 61937 transport channel count (`2` for standard S/PDIF & DD+, `8` for HDMI HBR).
    pub fn transport_channels(self) -> u16 {
        if self.is_hbr() {
            8
        } else {
            2
        }
    }

    /// IEC 61937 transport sample rate in Hz.
    pub fn transport_sample_rate(self, source_rate: u32) -> u32 {
        match self {
            Self::Ac3 | Self::Dts => {
                if source_rate == 44_100 {
                    44_100
                } else {
                    48_000
                }
            }
            Self::Eac3 => {
                if source_rate == 44_100 {
                    176_400
                } else {
                    192_000
                }
            }
            Self::TrueHd | Self::DtsHd => 192_000,
        }
    }

    /// Minimum pre-buffer size in bytes (~1 full IEC 61937 burst) required
    /// before WASAPI begins consuming from the queue, preventing startup tearing.
    pub fn min_burst_bytes(self) -> usize {
        match self {
            Self::TrueHd => 61_440,
            Self::DtsHd => 32_768,
            Self::Eac3 => 24_576,
            Self::Ac3 | Self::Dts => 6_144,
        }
    }

    /// Human-readable label shown in the audio menu status line.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Ac3 => "Dolby Digital (AC-3)",
            Self::Eac3 => "Dolby Digital+ / Atmos",
            Self::TrueHd => "Dolby TrueHD / Atmos",
            Self::Dts => "DTS",
            Self::DtsHd => "DTS-HD MA / DTS:X",
        }
    }
}

/// Thread-safe byte FIFO bridging the FFmpeg `spdif` feeder to the WASAPI
/// Exclusive render thread.
pub struct BitstreamByteQueue {
    bytes: Mutex<VecDeque<u8>>,
    max_bytes: usize,
    prebuffer_bytes: usize,
    primed: AtomicBool,
}

impl BitstreamByteQueue {
    pub fn new(max_bytes: usize, prebuffer_bytes: usize) -> Self {
        let cap = max_bytes.max(prebuffer_bytes).max(4096);
        Self {
            bytes: Mutex::new(VecDeque::with_capacity(cap)),
            max_bytes: cap,
            prebuffer_bytes: prebuffer_bytes.min(cap),
            primed: AtomicBool::new(false),
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn len(&self) -> usize {
        self.bytes.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.bytes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.primed.store(false, Ordering::Release);
    }

    pub fn push(&self, data: &[u8]) -> usize {
        if data.is_empty() {
            return 0;
        }
        let mut guard = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        let avail = self.max_bytes.saturating_sub(guard.len());
        let take = data.len().min(avail);
        guard.extend(&data[..take]);
        take
    }

    /// Copies an exact full WASAPI buffer from the queue into `dst`.
    ///
    /// Never consumes partial bytes on underrun (and waits for `prebuffer_bytes`
    /// on startup) so IEC 61937 / Dolby MAT bursts are never torn or zero-padded
    /// mid-packet.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn pop_into(&self, dst: &mut [u8], muted: bool) {
        let mut guard = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        let required = if self.primed.load(Ordering::Acquire) {
            dst.len()
        } else {
            dst.len().max(self.prebuffer_bytes)
        };
        if guard.len() < required {
            self.primed.store(false, Ordering::Release);
            dst.fill(0);
            return;
        }
        self.primed.store(true, Ordering::Release);
        let take = dst.len();
        if muted {
            // Drain full buffer to stay synchronized with video while outputting silence.
            guard.drain(..take);
            dst.fill(0);
            return;
        }
        let (front, back) = guard.as_slices();
        let first = take.min(front.len());
        dst[..first].copy_from_slice(&front[..first]);
        if take > first {
            let rem = take - first;
            dst[first..take].copy_from_slice(&back[..rem]);
        }
        guard.drain(..take);
    }
}

/// Active WASAPI Exclusive IEC 61937 output stream.
pub struct BitstreamOutputStream {
    codec: BitstreamCodec,
    sample_rate: u32,
    channels: u16,
    queue: Arc<BitstreamByteQueue>,
    muted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl BitstreamOutputStream {
    /// Attempts to open the default Windows render endpoint in WASAPI Exclusive
    /// mode for the given IEC 61937 codec. Returns `Err` if unsupported (e.g.
    /// non-HDMI speakers/headphones or non-Windows OS) so the caller can fall
    /// back to multi-channel PCM seamlessly.
    pub fn try_open(
        codec: BitstreamCodec,
        source_sample_rate: u32,
        source_channels: u16,
    ) -> Result<Self> {
        #[cfg(windows)]
        {
            win_impl::try_open_wasapi_exclusive(codec, source_sample_rate, source_channels)
        }
        #[cfg(not(windows))]
        {
            let _ = (codec, source_sample_rate, source_channels);
            Err(MediaError::External(
                "WASAPI Exclusive IEC61937 passthrough is only supported on Windows.".into(),
            ))
        }
    }

    pub fn codec(&self) -> BitstreamCodec {
        self.codec
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn queue(&self) -> Arc<BitstreamByteQueue> {
        Arc::clone(&self.queue)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
    }

    /// Returns `false` if the WASAPI Exclusive render thread exited (e.g. HDMI
    /// endpoint invalidation on mode/surface change) so the caller can reopen it.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.queue.clear();
    }
}

impl Drop for BitstreamOutputStream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
mod win_impl {
    use std::sync::mpsc;
    use std::thread;

    use windows::core::GUID;
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_EXCLUSIVE,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
        WAVEFORMATEXTENSIBLE_0,
    };
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    use super::*;

    // Standard Microsoft IEC 61937 SubFormat GUIDs (ksmedia.h):
    // Note: AC-3 and DTS Core use Data2 = 0x0000, whereas CEA-861 HDMI formats
    // (E-AC-3, DTS-HD, TrueHD/MLP) use Data2 = 0x0cea.
    const KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL: GUID =
        GUID::from_u128(0x00000092_0000_0010_8000_00aa00389b71);
    const KSDATAFORMAT_SUBTYPE_IEC61937_DTS: GUID =
        GUID::from_u128(0x00000008_0000_0010_8000_00aa00389b71);
    const KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL_PLUS: GUID =
        GUID::from_u128(0x0000000a_0cea_0010_8000_00aa00389b71);
    const KSDATAFORMAT_SUBTYPE_IEC61937_DTS_HD: GUID =
        GUID::from_u128(0x0000000b_0cea_0010_8000_00aa00389b71);
    const KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_MLP: GUID =
        GUID::from_u128(0x0000000c_0cea_0010_8000_00aa00389b71);

    const KSAUDIO_SPEAKER_STEREO: u32 = 0x0000_0003;
    const KSAUDIO_SPEAKER_7POINT1: u32 = 0x0000_00FF;
    const KSAUDIO_SPEAKER_7POINT1_SURROUND: u32 = 0x0000_063F;

    /// Win32 `WAVEFORMATEXTENSIBLE_IEC61937` (52 bytes total, `cbSize = 34`).
    #[repr(C, packed(1))]
    struct WaveFormatExtensibleIec61937 {
        format_ext: WAVEFORMATEXTENSIBLE,
        dw_encoded_samples_per_sec: u32,
        dw_encoded_channel_count: u32,
        dw_average_bytes_per_sec: u32,
    }

    fn subformat_guid(codec: BitstreamCodec) -> GUID {
        match codec {
            BitstreamCodec::Ac3 => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL,
            BitstreamCodec::Eac3 => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL_PLUS,
            BitstreamCodec::TrueHd => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_MLP,
            BitstreamCodec::Dts => KSDATAFORMAT_SUBTYPE_IEC61937_DTS,
            BitstreamCodec::DtsHd => KSDATAFORMAT_SUBTYPE_IEC61937_DTS_HD,
        }
    }

    fn build_iec61937_format(
        codec: BitstreamCodec,
        source_rate: u32,
        source_channels: u16,
        channel_mask: u32,
        extended_iec: bool,
    ) -> WaveFormatExtensibleIec61937 {
        let channels = codec.transport_channels();
        let sample_rate = codec.transport_sample_rate(source_rate);
        let bits_per_sample: u16 = 16;
        let block_align = channels * (bits_per_sample / 8);
        let avg_bytes_per_sec = sample_rate * u32::from(block_align);
        let encoded_rate = if source_rate > 0 { source_rate } else { 48_000 };
        let encoded_channels = u32::from(source_channels.max(2));

        WaveFormatExtensibleIec61937 {
            format_ext: WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                    nChannels: channels,
                    nSamplesPerSec: sample_rate,
                    nAvgBytesPerSec: avg_bytes_per_sec,
                    nBlockAlign: block_align,
                    wBitsPerSample: bits_per_sample,
                    cbSize: if extended_iec { 34 } else { 22 },
                },
                Samples: WAVEFORMATEXTENSIBLE_0 {
                    wValidBitsPerSample: 16,
                },
                dwChannelMask: channel_mask,
                SubFormat: subformat_guid(codec),
            },
            dw_encoded_samples_per_sec: encoded_rate,
            dw_encoded_channel_count: encoded_channels,
            dw_average_bytes_per_sec: 0,
        }
    }

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }

    pub fn try_open_wasapi_exclusive(
        codec: BitstreamCodec,
        source_sample_rate: u32,
        source_channels: u16,
    ) -> Result<BitstreamOutputStream> {
        let channels = codec.transport_channels();
        let sample_rate = codec.transport_sample_rate(source_sample_rate);
        let block_align = usize::from(channels) * 2;
        // ~1.0 second byte buffer (e.g. ~3 MB for 192kHz 8ch HBR, ~192 KB for 48kHz 2ch).
        let queue_bytes = (sample_rate as usize) * block_align;
        let queue = Arc::new(BitstreamByteQueue::new(
            queue_bytes,
            codec.min_burst_bytes(),
        ));
        let muted = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
        let queue_bg = Arc::clone(&queue);
        let muted_bg = Arc::clone(&muted);
        let stop_bg = Arc::clone(&stop);
        let alive_bg = Arc::clone(&alive);

        let handle = thread::Builder::new()
            .name("wasapi-iec61937".into())
            .spawn(move || {
                let res = unsafe {
                    run_wasapi_loop(
                        codec,
                        source_sample_rate,
                        source_channels,
                        block_align,
                        &queue_bg,
                        &muted_bg,
                        &stop_bg,
                        &init_tx,
                    )
                };
                alive_bg.store(false, Ordering::Release);
                if let Err(err) = res {
                    let _ = init_tx.send(Err(err));
                }
            })
            .map_err(|err| MediaError::External(format!("failed to spawn WASAPI thread: {err}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(BitstreamOutputStream {
                codec,
                sample_rate,
                channels,
                queue,
                muted,
                stop,
                alive,
                handle: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                Err(MediaError::External(
                    "WASAPI Exclusive render thread exited unexpectedly.".into(),
                ))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn run_wasapi_loop(
        codec: BitstreamCodec,
        source_sample_rate: u32,
        source_channels: u16,
        block_align: usize,
        queue: &BitstreamByteQueue,
        muted: &AtomicBool,
        stop: &AtomicBool,
        init_tx: &mpsc::SyncSender<Result<()>>,
    ) -> Result<()> {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            return Err(MediaError::External(format!("CoInitializeEx failed: {hr}")));
        }
        let _com = ComGuard;

        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| {
                MediaError::External(format!("MMDeviceEnumerator creation failed: {e}"))
            })?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| MediaError::External(format!("GetDefaultAudioEndpoint failed: {e}")))?;

        let mut audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| MediaError::External(format!("IAudioClient Activate failed: {e}")))?;

        // Probe canonical WAVEFORMATEXTENSIBLE_IEC61937 (cbSize=34) first, then
        // plain WAVEFORMATEXTENSIBLE (cbSize=22), plus legacy 7.1 mask for HBR.
        let masks: &[u32] = if codec.is_hbr() {
            &[KSAUDIO_SPEAKER_7POINT1_SURROUND, KSAUDIO_SPEAKER_7POINT1]
        } else {
            &[KSAUDIO_SPEAKER_STEREO]
        };
        let mut chosen_fmt: Option<WaveFormatExtensibleIec61937> = None;
        'probe: for &mask in masks {
            for extended_iec in [true, false] {
                let cand = build_iec61937_format(
                    codec,
                    source_sample_rate,
                    source_channels,
                    mask,
                    extended_iec,
                );
                let ptr = std::ptr::addr_of!(cand).cast::<WAVEFORMATEX>();
                if audio_client
                    .IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, ptr, None)
                    .is_ok()
                {
                    chosen_fmt = Some(cand);
                    break 'probe;
                }
            }
        }
        let fmt = chosen_fmt.ok_or_else(|| {
            MediaError::External(format!(
                "Device does not support WASAPI Exclusive {} passthrough",
                codec.display_name()
            ))
        })?;
        let fmt_ptr = std::ptr::addr_of!(fmt).cast::<WAVEFORMATEX>();

        let mut default_period: i64 = 0;
        let mut min_period: i64 = 0;
        audio_client
            .GetDevicePeriod(Some(&mut default_period), Some(&mut min_period))
            .map_err(|e| MediaError::External(format!("GetDevicePeriod failed: {e}")))?;

        // Target ~40ms buffer for stable HDMI HBR bitstream delivery.
        let mut period = default_period.max(min_period).max(400_000);

        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_EXCLUSIVE,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            period,
            period,
            fmt_ptr,
            None,
        );
        if let Err(err) = init_res {
            if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                let aligned_frames = audio_client
                    .GetBufferSize()
                    .map_err(|e| MediaError::External(format!("GetBufferSize failed: {e}")))?;
                let rate = f64::from(codec.transport_sample_rate(source_sample_rate));
                period = ((10_000_000.0 * f64::from(aligned_frames) / rate) + 0.5) as i64;
                audio_client = device.Activate(CLSCTX_ALL, None).map_err(|e| {
                    MediaError::External(format!("IAudioClient re-activate failed: {e}"))
                })?;
                audio_client
                    .Initialize(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        period,
                        period,
                        fmt_ptr,
                        None,
                    )
                    .map_err(|e| {
                        MediaError::External(format!("IAudioClient aligned Initialize failed: {e}"))
                    })?;
            } else {
                return Err(MediaError::External(format!(
                    "IAudioClient Exclusive Initialize failed: {err}"
                )));
            }
        }

        let buffer_frames = audio_client
            .GetBufferSize()
            .map_err(|e| MediaError::External(format!("GetBufferSize failed: {e}")))?;
        let event = CreateEventW(None, false, false, None)
            .map_err(|e| MediaError::External(format!("CreateEventW failed: {e}")))?;
        audio_client.SetEventHandle(event).map_err(|e| {
            let _ = CloseHandle(event);
            MediaError::External(format!("SetEventHandle failed: {e}"))
        })?;
        let render_client: IAudioRenderClient = audio_client.GetService().map_err(|e| {
            let _ = CloseHandle(event);
            MediaError::External(format!("GetService<IAudioRenderClient> failed: {e}"))
        })?;

        // Pre-fill initial buffer with silence before starting.
        if let Ok(buf_ptr) = render_client.GetBuffer(buffer_frames) {
            let byte_len = (buffer_frames as usize) * block_align;
            std::ptr::write_bytes(buf_ptr, 0, byte_len);
            let _ = render_client.ReleaseBuffer(buffer_frames, 0);
        }

        audio_client.Start().map_err(|e| {
            let _ = CloseHandle(event);
            MediaError::External(format!("IAudioClient::Start failed: {e}"))
        })?;

        // Signal caller that Exclusive IEC61937 stream is live!
        let _ = init_tx.send(Ok(()));

        let mut consecutive_timeouts = 0u32;
        while !stop.load(Ordering::Acquire) {
            let wait = WaitForSingleObject(event, 100);
            if stop.load(Ordering::Acquire) {
                break;
            }
            if wait == WAIT_OBJECT_0 {
                consecutive_timeouts = 0;
                match render_client.GetBuffer(buffer_frames) {
                    Ok(buf_ptr) => {
                        let byte_len = (buffer_frames as usize) * block_align;
                        let dst = std::slice::from_raw_parts_mut(buf_ptr, byte_len);
                        queue.pop_into(dst, muted.load(Ordering::Acquire));
                        if render_client.ReleaseBuffer(buffer_frames, 0).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        // Endpoint invalidated (e.g. HDMI audio reset on DWM/HDR switch).
                        // Exit cleanly so `is_alive()` signals the player to reopen WASAPI.
                        break;
                    }
                }
            } else {
                consecutive_timeouts = consecutive_timeouts.saturating_add(1);
                // If WASAPI stops signaling events for >500ms, treat endpoint as stalled.
                if consecutive_timeouts >= 5 {
                    break;
                }
            }
        }

        let _ = audio_client.Stop();
        let _ = CloseHandle(event);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_atmos_truehd_and_dtsx_codecs() {
        assert_eq!(
            BitstreamCodec::from_codec_and_profile("truehd", Some("Dolby TrueHD + Dolby Atmos")),
            Some(BitstreamCodec::TrueHd)
        );
        assert_eq!(
            BitstreamCodec::from_codec_and_profile("dts", Some("DTS-HD MA + DTS:X")),
            Some(BitstreamCodec::DtsHd)
        );
        assert_eq!(
            BitstreamCodec::from_codec_and_profile("dts", Some("DTS")),
            Some(BitstreamCodec::Dts)
        );
        assert_eq!(
            BitstreamCodec::from_codec_and_profile("eac3", None),
            Some(BitstreamCodec::Eac3)
        );
        assert_eq!(BitstreamCodec::from_codec_and_profile("aac", None), None);
    }

    #[test]
    fn transport_specs_match_iec61937_standards() {
        assert_eq!(BitstreamCodec::TrueHd.transport_channels(), 8);
        assert_eq!(
            BitstreamCodec::TrueHd.transport_sample_rate(48_000),
            192_000
        );
        assert_eq!(BitstreamCodec::DtsHd.transport_channels(), 8);
        assert!(BitstreamCodec::DtsHd.needs_dtshd_rate());
        assert_eq!(BitstreamCodec::Eac3.transport_channels(), 2);
        assert_eq!(BitstreamCodec::Eac3.transport_sample_rate(48_000), 192_000);
        assert_eq!(BitstreamCodec::Ac3.transport_channels(), 2);
        assert_eq!(BitstreamCodec::Ac3.transport_sample_rate(48_000), 48_000);
        assert_eq!(BitstreamCodec::Eac3.transport_sample_rate(44_100), 176_400);
    }

    #[test]
    fn byte_queue_never_tears_partial_burst_on_underrun() {
        let q = BitstreamByteQueue::new(4096, 16);
        q.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let mut out = [0xFFu8; 8];
        // Not yet primed (< 16 bytes): outputs pure silence and preserves queued bytes.
        q.pop_into(&mut out, false);
        assert_eq!(out, [0u8; 8]);
        assert_eq!(q.len(), 8);

        // Push remaining 8 bytes -> primed; pops exact first 8 bytes intact.
        q.push(&[9, 10, 11, 12, 13, 14, 15, 16]);
        q.pop_into(&mut out, false);
        assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(q.len(), 8);

        // Requesting 12 bytes when only 8 remain must not tear the 8 bytes.
        let mut big = [0xAAu8; 12];
        q.pop_into(&mut big, false);
        assert_eq!(big, [0u8; 12]);
        assert_eq!(q.len(), 8);
    }
}
