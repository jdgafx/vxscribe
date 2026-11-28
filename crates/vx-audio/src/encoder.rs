//! Pure in-process streaming audio encoders.

use std::ffi::c_void;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, Stream, StreamInfo};
use flacenc::error::Verify;
use flacenc::source::{Context, Fill, FrameBuf};
use libloading::Library;
use vx_core::{AudioFormat, VxError, VxResult};

/// Streaming in-process encoder for interleaved signed 16-bit PCM.
pub trait AudioEncoder: Send {
    fn write_interleaved_i16(&mut self, samples: &[i16]) -> VxResult<()>;
    fn finish(self: Box<Self>) -> VxResult<u64>;
}

/// Construct a streaming encoder. The output file is created immediately and can be fed
/// bounded-size PCM chunks for the duration of a recording.
pub fn create_audio_encoder(
    path: &Path,
    format: AudioFormat,
    sample_rate: u32,
    channels: u16,
) -> VxResult<Box<dyn AudioEncoder>> {
    if channels == 0 || sample_rate == 0 {
        return Err(VxError::Encode(
            "sample_rate and channels must be non-zero".into(),
        ));
    }
    if !matches!(channels, 1 | 2) {
        return Err(VxError::Encode(
            "audio encoders support one or two channels".into(),
        ));
    }
    match format {
        AudioFormat::Wav => Ok(Box::new(WavEncoder::new(path, sample_rate, channels)?)),
        AudioFormat::Flac => Ok(Box::new(FlacEncoder::new(path, sample_rate, channels)?)),
        AudioFormat::OggOpus => Ok(Box::new(OpusEncoder::new(path, sample_rate, channels)?)),
        AudioFormat::M4a | AudioFormat::WebM => Err(VxError::Encode(format!(
            "{} is an upload format; capture encodes to flac, wav or ogg_opus",
            format.extension()
        ))),
    }
}

/// Encode one interleaved PCM slice to a complete file without spawning a process.
pub fn encode_interleaved_i16(
    path: &Path,
    format: AudioFormat,
    sample_rate: u32,
    channels: u16,
    samples: &[i16],
) -> VxResult<u64> {
    if channels == 0 || sample_rate == 0 {
        return Err(VxError::Encode(
            "sample_rate and channels must be non-zero".into(),
        ));
    }
    if !samples.len().is_multiple_of(usize::from(channels)) {
        return Err(VxError::Encode(
            "interleaved sample buffer length is not a multiple of channels".into(),
        ));
    }
    let mut encoder = create_audio_encoder(path, format, sample_rate, channels)?;
    encoder.write_interleaved_i16(samples)?;
    encoder.finish()
}

/// Checks that a file this crate encoded is decodable to its end and complete (the stream's
/// final frame/page is intact and its declared length matches): WAV by decoding every sample,
/// FLAC by STREAMINFO plus the CRC-16 and number of every frame, Ogg/Opus by reading
/// every page to the end-of-stream page. `channels` / `frames` (per channel) are checked when
/// known. Returns the frame count.
pub fn verify_encoded_file(
    path: &Path,
    format: AudioFormat,
    channels: Option<u16>,
    frames: Option<u64>,
) -> VxResult<u64> {
    verify_encoded_channels(path, format, channels, frames).map(|(_, frames)| frames)
}

/// [`verify_encoded_file`], returning the channel count too.
pub fn verify_encoded_channels(
    path: &Path,
    format: AudioFormat,
    channels: Option<u16>,
    frames: Option<u64>,
) -> VxResult<(u16, u64)> {
    let bad = |why: String| VxError::Encode(format!("{} is damaged: {why}", path.display()));
    let (found_channels, found_frames) = match format {
        AudioFormat::Wav => {
            let mut reader = hound::WavReader::open(path).map_err(|e| bad(e.to_string()))?;
            let spec = reader.spec();
            let declared = u64::from(reader.duration());
            let mut samples = 0u64;
            for sample in reader.samples::<i16>() {
                sample.map_err(|e| bad(e.to_string()))?;
                samples += 1;
            }
            if samples != declared * u64::from(spec.channels) {
                return Err(bad(format!(
                    "{samples} samples, header declares {declared} frames"
                )));
            }
            (spec.channels, declared)
        }
        AudioFormat::Flac => verify_flac(File::open(path)?).map_err(bad)?,
        AudioFormat::OggOpus => verify_ogg_opus(File::open(path)?).map_err(bad)?,
        AudioFormat::M4a | AudioFormat::WebM => {
            return Err(bad(format!(
                "{} is not a capture format",
                format.extension()
            )));
        }
    };
    if channels.is_some_and(|c| c != found_channels) || frames.is_some_and(|f| f != found_frames) {
        return Err(bad(format!(
            "{found_channels} channels x {found_frames} frames, expected {channels:?} x {frames:?}"
        )));
    }
    Ok((found_channels, found_frames))
}

/// True for an MP4/M4A container (it starts with `ftyp`) that has no complete `moov`: the index
/// players need, which a recorder writes only when it stops, so the recording was cut off.
/// shortcut: such a file is reported, not repaired; rebuilding the index needs an AAC frame parser.
pub fn mp4_is_cut_off(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let (mut at, mut header) = (0u64, [0u8; 16]);
    while at + 8 <= len {
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut header[..8])?;
        let kind = &header[4..8];
        if at == 0 && kind != b"ftyp" {
            return Ok(false); // not MP4: the transcription provider decides
        }
        let moov = kind == b"moov";
        let size = match u32::from_be_bytes(header[..4].try_into().expect("4 bytes")) {
            0 => len - at, // runs to the end of the file
            1 if at + 16 <= len => {
                file.read_exact(&mut header[8..16])?;
                u64::from_be_bytes(header[8..16].try_into().expect("8 bytes"))
            }
            1 => break,
            n => u64::from(n),
        };
        if size < 8 {
            break;
        }
        if moov {
            return Ok(at.saturating_add(size) > len); // a moov the cut tore is no index either
        }
        at = at.saturating_add(size);
    }
    Ok(len >= 8)
}

fn verify_flac(mut file: File) -> Result<(u16, u64), String> {
    use std::io::Read;
    // shortcut: holds the whole file in memory (tens of MB per hour); stream it if recordings run many hours.
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(|e| e.to_string())?;
    if data.len() < 42 || &data[..4] != b"fLaC" || data[4] & 0x7f != 0 {
        return Err("no FLAC STREAMINFO".into());
    }
    let info = &data[8..42];
    let max_block = u64::from(u16::from_be_bytes([info[2], info[3]]));
    let channels = u16::from((info[12] >> 1) & 0x7) + 1;
    let total = (u64::from(info[13] & 0x0f) << 32)
        | u64::from(u32::from_be_bytes([info[14], info[15], info[16], info[17]]));
    if total == 0 || max_block == 0 {
        return Err("no audio frames".into());
    }
    let mut start = 4;
    loop {
        let header = data
            .get(start..start + 4)
            .ok_or("FLAC metadata is cut off")?;
        start += 4 + u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        if header[0] & 0x80 != 0 {
            break;
        }
    }
    let sync = |at: usize, number: u64| {
        data.get(at..at + 2) == Some(&[0xFF, 0xF8][..])
            && data.get(at + 4..).and_then(flac_utf8_number) == Some(number)
    };
    // Every frame, in order, must end where its CRC-16 (over the whole frame) matches and the
    // next frame begins; the last must end the file. So one damaged byte anywhere fails.
    let last_number = (total - 1) / max_block;
    for number in 0..=last_number {
        if !sync(start, number) {
            return Err(format!("FLAC frame {number} is missing or damaged"));
        }
        let mut crc = 0u16;
        let mut end = None;
        for k in start..data.len().saturating_sub(1) {
            let next = k + 2;
            if k >= start + 6
                && u16::from_be_bytes([data[k], data[k + 1]]) == crc
                && if number == last_number {
                    next == data.len()
                } else {
                    sync(next, number + 1)
                }
            {
                end = Some(next);
                break;
            }
            crc = flac_crc16_step(crc, data[k]);
        }
        start =
            end.ok_or_else(|| format!("FLAC frame {number} of {last_number} is damaged or torn"))?;
    }
    Ok((channels, total))
}

fn flac_crc16_step(mut crc: u16, byte: u8) -> u16 {
    crc ^= u16::from(byte) << 8;
    for _ in 0..8 {
        crc = if crc & 0x8000 != 0 {
            (crc << 1) ^ 0x8005
        } else {
            crc << 1
        };
    }
    crc
}

/// FLAC's UTF-8-style coded frame number.
fn flac_utf8_number(bytes: &[u8]) -> Option<u64> {
    let first = *bytes.first()?;
    let extra = match first.leading_ones() {
        0 => return Some(u64::from(first)),
        n @ 2..=7 => n as usize - 1,
        _ => return None,
    };
    let mut value = u64::from(first & (0x7F >> (extra + 1)));
    for byte in bytes.get(1..=extra)? {
        if byte & 0xC0 != 0x80 {
            return None;
        }
        value = (value << 6) | u64::from(byte & 0x3F);
    }
    Some(value)
}

fn verify_ogg_opus(file: File) -> Result<(u16, u64), String> {
    let mut reader = ogg::PacketReader::new(std::io::BufReader::new(file));
    let head = reader
        .read_packet()
        .map_err(|e| e.to_string())?
        .filter(|p| p.data.len() >= 19 && p.data.starts_with(b"OpusHead"))
        .ok_or("no OpusHead")?;
    let channels = u16::from(head.data[9]);
    let pre_skip = u64::from(u16::from_le_bytes([head.data[10], head.data[11]]));
    let rate = u64::from(u32::from_le_bytes(
        head.data[12..16].try_into().expect("4 bytes"),
    ));
    let mut last = None;
    while let Some(packet) = reader.read_packet().map_err(|e| e.to_string())? {
        last = Some((packet.last_in_stream(), packet.absgp_page()));
    }
    match last {
        Some((true, granule)) if granule > pre_skip && rate > 0 => {
            Ok((channels, (granule - pre_skip) * rate / 48_000))
        }
        _ => Err("the Ogg stream has no end-of-stream page".into()),
    }
}

struct WavEncoder {
    writer: Option<hound::WavWriter<BufWriter<File>>>,
    path: std::path::PathBuf,
    channels: usize,
}

impl WavEncoder {
    fn new(path: &Path, sample_rate: u32, channels: u16) -> VxResult<Self> {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let writer = hound::WavWriter::create(path, spec)
            .map_err(|e| VxError::Encode(format!("WAV create failed: {e}")))?;
        Ok(Self {
            writer: Some(writer),
            path: path.to_path_buf(),
            channels: channels as usize,
        })
    }
}

impl AudioEncoder for WavEncoder {
    fn write_interleaved_i16(&mut self, samples: &[i16]) -> VxResult<()> {
        if !samples.len().is_multiple_of(self.channels) {
            return Err(VxError::Encode(
                "PCM write is not aligned to WAV channels".into(),
            ));
        }
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| VxError::Encode("WAV encoder is already finalized".into()))?;
        for &sample in samples {
            writer
                .write_sample(sample)
                .map_err(|e| VxError::Encode(format!("WAV write failed: {e}")))?;
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> VxResult<u64> {
        self.writer
            .take()
            .ok_or_else(|| VxError::Encode("WAV encoder is already finalized".into()))?
            .finalize()
            .map_err(|e| VxError::Encode(format!("WAV finalize failed: {e}")))?;
        Ok(std::fs::metadata(&self.path)?.len())
    }
}

struct FlacEncoder {
    file: File,
    path: std::path::PathBuf,
    channels: usize,
    block_size: usize,
    frame_number: usize,
    stream_info: StreamInfo,
    config: flacenc::error::Verified<flacenc::config::Encoder>,
    frame_buffer: FrameBuf,
    context: Context,
    pending: Vec<i16>,
    samples_written: usize,
    min_block: usize,
    max_block: usize,
    min_frame_bytes: usize,
    max_frame_bytes: usize,
}

impl FlacEncoder {
    fn new(path: &Path, sample_rate: u32, channels: u16) -> VxResult<Self> {
        let sample_rate_usize = usize::try_from(sample_rate)
            .map_err(|_| VxError::Encode("sample rate is out of range".into()))?;
        let channels_usize = usize::from(channels);
        let config = flacenc::config::Encoder::default()
            .into_verified()
            .map_err(|(_, e)| VxError::Encode(format!("invalid FLAC encoder config: {e:?}")))?;
        let block_size = config.block_size;
        let mut stream_info = StreamInfo::new(sample_rate_usize, channels_usize, 16)
            .map_err(|e| VxError::Encode(format!("invalid FLAC stream parameters: {e:?}")))?;
        stream_info
            .set_block_sizes(block_size, block_size)
            .map_err(|e| VxError::Encode(format!("invalid FLAC block size: {e:?}")))?;
        stream_info
            .set_frame_sizes(0, 0)
            .map_err(|e| VxError::Encode(format!("invalid FLAC frame size range: {e:?}")))?;
        let mut file = File::create(path)?;
        let mut header_sink = ByteSink::new();
        Stream::with_stream_info(stream_info.clone())
            .write(&mut header_sink)
            .map_err(|e| VxError::Encode(format!("FLAC header serialization failed: {e:?}")))?;
        file.write_all(header_sink.as_slice())?;
        file.flush()?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            channels: channels_usize,
            block_size,
            frame_number: 0,
            stream_info,
            config,
            frame_buffer: FrameBuf::with_size(channels_usize, block_size).map_err(|e| {
                VxError::Encode(format!("FLAC frame buffer creation failed: {e:?}"))
            })?,
            context: Context::new(16, channels_usize),
            pending: Vec::with_capacity(block_size.saturating_mul(channels_usize)),
            samples_written: 0,
            min_block: usize::MAX,
            max_block: 0,
            min_frame_bytes: usize::MAX,
            max_frame_bytes: 0,
        })
    }

    fn encode_frame(&mut self, pcm: &[i16]) -> VxResult<()> {
        if !pcm.len().is_multiple_of(self.channels) || pcm.len() > self.block_size * self.channels {
            return Err(VxError::Encode(
                "internal FLAC frame has invalid channel alignment or size".into(),
            ));
        }
        let frame_samples = pcm.len() / self.channels;
        let i32_samples: Vec<i32> = pcm.iter().map(|sample| i32::from(*sample)).collect();
        self.context
            .fill_interleaved(&i32_samples)
            .map_err(|e| VxError::Encode(format!("FLAC checksum update failed: {e:?}")))?;
        self.frame_buffer
            .fill_interleaved(&i32_samples)
            .map_err(|e| VxError::Encode(format!("FLAC frame buffer update failed: {e:?}")))?;
        let frame_info = self.stream_info.clone();
        let frame = flacenc::encode_fixed_size_frame(
            &self.config,
            &self.frame_buffer,
            self.frame_number,
            &frame_info,
        )
        .map_err(|e| VxError::Encode(format!("FLAC frame encode failed: {e:?}")))?;
        let mut sink = ByteSink::new();
        frame
            .write(&mut sink)
            .map_err(|e| VxError::Encode(format!("FLAC frame serialization failed: {e:?}")))?;
        self.file.write_all(sink.as_slice())?;
        // STREAMINFO min block excludes the last frame, which FLAC lets be shorter.
        self.min_block = self.min_block.min(frame_samples.max(16));
        self.max_block = self.max_block.max(frame_samples.max(16));
        self.min_frame_bytes = self.min_frame_bytes.min(sink.as_slice().len());
        self.max_frame_bytes = self.max_frame_bytes.max(sink.as_slice().len());
        self.samples_written += frame_samples;
        self.frame_number += 1;
        Ok(())
    }

    fn rewrite_header(&mut self) -> VxResult<()> {
        if self.frame_number > 0 {
            self.stream_info
                .set_block_sizes(self.min_block, self.max_block)
                .map_err(|e| {
                    VxError::Encode(format!("FLAC block statistics update failed: {e:?}"))
                })?;
            self.stream_info
                .set_frame_sizes(self.min_frame_bytes, self.max_frame_bytes)
                .map_err(|e| {
                    VxError::Encode(format!("FLAC frame statistics update failed: {e:?}"))
                })?;
        }
        self.stream_info.set_total_samples(self.samples_written);
        self.stream_info.set_md5_digest(&self.context.md5_digest());
        let mut sink = ByteSink::new();
        Stream::with_stream_info(self.stream_info.clone())
            .write(&mut sink)
            .map_err(|e| {
                VxError::Encode(format!("FLAC final header serialization failed: {e:?}"))
            })?;
        let bytes = sink.as_slice();
        if bytes.len() != 42 {
            return Err(VxError::Encode(format!(
                "unexpected FLAC header size: {}",
                bytes.len()
            )));
        }
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(bytes)?;
        self.file.flush()?;
        self.file.sync_all()?;
        Ok(())
    }
}

impl AudioEncoder for FlacEncoder {
    fn write_interleaved_i16(&mut self, samples: &[i16]) -> VxResult<()> {
        if !samples.len().is_multiple_of(self.channels) {
            return Err(VxError::Encode(
                "PCM write is not aligned to FLAC channels".into(),
            ));
        }
        self.pending.extend_from_slice(samples);
        let full_frame = self.block_size * self.channels;
        while self.pending.len() >= full_frame {
            let frame: Vec<i16> = self.pending[..full_frame].to_vec();
            self.encode_frame(&frame)?;
            self.pending.drain(..full_frame);
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> VxResult<u64> {
        if !self.pending.is_empty() {
            let tail = std::mem::take(&mut self.pending);
            self.encode_frame(&tail)?;
        }
        self.rewrite_header()?;
        Ok(std::fs::metadata(&self.path)?.len())
    }
}

type OpusEncoderCreate = unsafe extern "C" fn(i32, i32, i32, *mut i32) -> *mut c_void;
type OpusEncode = unsafe extern "C" fn(*mut c_void, *const i16, i32, *mut u8, i32) -> i32;
type OpusEncoderDestroy = unsafe extern "C" fn(*mut c_void);
const OPUS_PRE_SKIP_48KHZ: u16 = 312;

struct OpusApi {
    _lib: Library,
    encoder_create: OpusEncoderCreate,
    encode: OpusEncode,
    encoder_destroy: OpusEncoderDestroy,
}

impl OpusApi {
    fn load() -> VxResult<Self> {
        // SAFETY: All symbols are resolved from the official libopus runtime SONAME and kept alive.
        unsafe {
            let lib = Library::new("libopus.so.0").map_err(|e| {
                VxError::Encode(format!(
                    "Ogg/Opus was requested but libopus.so.0 is unavailable: {e}"
                ))
            })?;
            let encoder_create = *lib
                .get::<OpusEncoderCreate>(b"opus_encoder_create\0")
                .map_err(|e| {
                    VxError::Encode(format!("libopus.so.0 is missing opus_encoder_create: {e}"))
                })?;
            let encode = *lib.get::<OpusEncode>(b"opus_encode\0").map_err(|e| {
                VxError::Encode(format!("libopus.so.0 is missing opus_encode: {e}"))
            })?;
            let encoder_destroy = *lib
                .get::<OpusEncoderDestroy>(b"opus_encoder_destroy\0")
                .map_err(|e| {
                    VxError::Encode(format!("libopus.so.0 is missing opus_encoder_destroy: {e}"))
                })?;
            Ok(Self {
                _lib: lib,
                encoder_create,
                encode,
                encoder_destroy,
            })
        }
    }
}

struct OpusEncoder {
    api: OpusApi,
    encoder: *mut c_void,
    writer: Option<ogg::writing::PacketWriter<'static, BufWriter<File>>>,
    path: std::path::PathBuf,
    channels: usize,
    sample_rate: u32,
    pending_pcm: Vec<i16>,
    pending_packet: Option<Vec<u8>>,
    samples_written: u64,
    packet_number: u64,
    serial: u32,
}

// The encoder is created and then used/destroyed by one owner thread; libopus state is not shared.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    fn new(path: &Path, sample_rate: u32, channels: u16) -> VxResult<Self> {
        if !matches!(sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000) {
            return Err(VxError::Encode(
                "Opus supports input rates of 8000, 12000, 16000, 24000, or 48000 Hz".into(),
            ));
        }
        if !matches!(channels, 1 | 2) {
            return Err(VxError::Encode("Ogg/Opus supports mono or stereo".into()));
        }
        let api = OpusApi::load()?;
        let mut error = 0;
        // OPUS_APPLICATION_VOIP; input is speech, and audio quality remains high.
        let encoder = unsafe {
            (api.encoder_create)(sample_rate as i32, i32::from(channels), 2048, &mut error)
        };
        if encoder.is_null() || error != 0 {
            return Err(VxError::Encode(format!(
                "libopus encoder creation failed with error {error}"
            )));
        }
        let file = File::create(path)?;
        let mut writer = ogg::writing::PacketWriter::new(BufWriter::new(file));
        let serial = 0x5658_5343;
        let mut opus_head = Vec::with_capacity(19);
        opus_head.extend_from_slice(b"OpusHead");
        opus_head.push(1); // mapping version
        opus_head.push(channels as u8);
        opus_head.extend_from_slice(&OPUS_PRE_SKIP_48KHZ.to_le_bytes());
        opus_head.extend_from_slice(&sample_rate.to_le_bytes());
        opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        opus_head.push(0); // mapping family 0: mono/stereo
        writer
            .write_packet(
                opus_head,
                serial,
                ogg::writing::PacketWriteEndInfo::EndPage,
                0,
            )
            .map_err(|e| VxError::Encode(format!("Ogg OpusHead write failed: {e}")))?;
        let vendor = b"vx-audio";
        let mut opus_tags = Vec::with_capacity(16 + vendor.len());
        opus_tags.extend_from_slice(b"OpusTags");
        opus_tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        opus_tags.extend_from_slice(vendor);
        opus_tags.extend_from_slice(&0u32.to_le_bytes()); // no comments
        writer
            .write_packet(
                opus_tags,
                serial,
                ogg::writing::PacketWriteEndInfo::EndPage,
                0,
            )
            .map_err(|e| VxError::Encode(format!("Ogg OpusTags write failed: {e}")))?;
        Ok(Self {
            api,
            encoder,
            writer: Some(writer),
            path: path.to_path_buf(),
            channels: usize::from(channels),
            sample_rate,
            pending_pcm: Vec::new(),
            pending_packet: None,
            samples_written: 0,
            packet_number: 0,
            serial,
        })
    }

    fn encode_packet(&mut self, pcm: &[i16], final_packet: bool) -> VxResult<()> {
        let mut packet = vec![0u8; 1275];
        // 20ms frames (320 samples at 16kHz, scaled for supported rates).
        let frame_samples = (self.sample_rate / 50) as usize;
        let encoded = unsafe {
            (self.api.encode)(
                self.encoder,
                pcm.as_ptr(),
                frame_samples as i32,
                packet.as_mut_ptr(),
                packet.len() as i32,
            )
        };
        if encoded < 0 {
            return Err(VxError::Encode(format!(
                "libopus frame encoding failed with error {encoded}"
            )));
        }
        packet.truncate(encoded as usize);
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| VxError::Encode("Opus encoder is already finalized".into()))?;
        if let Some(previous) = self.pending_packet.replace(packet) {
            let granule_pos = u64::from(OPUS_PRE_SKIP_48KHZ)
                + (self.packet_number + 1) * (u64::from(self.sample_rate) / 50) * 48_000
                    / u64::from(self.sample_rate);
            writer
                .write_packet(
                    previous,
                    self.serial,
                    ogg::writing::PacketWriteEndInfo::NormalPacket,
                    granule_pos,
                )
                .map_err(|e| VxError::Encode(format!("Ogg Opus audio packet write failed: {e}")))?;
            self.packet_number += 1;
        }
        if final_packet {
            self.finish_pending_packet()?;
        }
        Ok(())
    }

    fn finish_pending_packet(&mut self) -> VxResult<()> {
        let Some(packet) = self.pending_packet.take() else {
            return Ok(());
        };
        let final_gp = u64::from(OPUS_PRE_SKIP_48KHZ)
            + self
                .samples_written
                .saturating_mul(48_000 / u64::from(self.sample_rate));
        self.writer
            .as_mut()
            .ok_or_else(|| VxError::Encode("Opus encoder is already finalized".into()))?
            .write_packet(
                packet,
                self.serial,
                ogg::writing::PacketWriteEndInfo::EndStream,
                final_gp,
            )
            .map_err(|e| VxError::Encode(format!("Ogg Opus final packet write failed: {e}")))
    }
}

impl AudioEncoder for OpusEncoder {
    fn write_interleaved_i16(&mut self, samples: &[i16]) -> VxResult<()> {
        if !samples.len().is_multiple_of(self.channels) {
            return Err(VxError::Encode(
                "PCM write is not aligned to Opus channels".into(),
            ));
        }
        self.pending_pcm.extend_from_slice(samples);
        let frame_values = (self.sample_rate as usize / 50) * self.channels;
        while self.pending_pcm.len() >= frame_values {
            let frame: Vec<i16> = self.pending_pcm.drain(..frame_values).collect();
            self.samples_written += (frame_values / self.channels) as u64;
            self.encode_packet(&frame, false)?;
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> VxResult<u64> {
        if !self.pending_pcm.is_empty() {
            let frame_values = (self.sample_rate as usize / 50) * self.channels;
            let actual_samples = self.pending_pcm.len() / self.channels;
            let mut frame = std::mem::take(&mut self.pending_pcm);
            frame.resize(frame_values, 0);
            self.samples_written += actual_samples as u64;
            self.encode_packet(&frame, true)?;
        } else if self.pending_packet.is_some() {
            self.finish_pending_packet()?;
        } else if self.samples_written == 0 {
            return Err(VxError::Encode(
                "cannot finalize an empty Ogg/Opus stream".into(),
            ));
        }
        // For exactly aligned input the final packet is still held back until here.
        self.finish_pending_packet()?;
        if let Some(writer) = self.writer.take() {
            let mut output = writer.into_inner();
            output
                .flush()
                .map_err(|e| VxError::Encode(format!("Ogg Opus flush failed: {e}")))?;
        }
        Ok(std::fs::metadata(&self.path)?.len())
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        if !self.encoder.is_null() {
            unsafe { (self.api.encoder_destroy)(self.encoder) };
            self.encoder = std::ptr::null_mut();
        }
    }
}

/// True when the captured right channel is below an audible RMS threshold throughout.
#[cfg(test)]
fn right_channel_is_silent(interleaved_stereo: &[i16]) -> bool {
    if !interleaved_stereo.len().is_multiple_of(2) || interleaved_stereo.is_empty() {
        return true;
    }
    let mut count = 0u64;
    let mut peak = 0i16;
    for sample in interleaved_stereo.iter().skip(1).step_by(2) {
        count += 1;
        peak = peak.max(sample.saturating_abs());
    }
    right_channel_silence_metrics(count, peak)
}

/// Digital silence only (peak <= about -66 dBFS): a quiet but present monitor is real speech.
const SILENT_MONITOR_PEAK: i16 = 16;

pub(crate) fn right_channel_silence_metrics(count: u64, peak: i16) -> bool {
    count == 0 || peak <= SILENT_MONITOR_PEAK
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;

    use super::*;

    fn synthetic(channels: usize, frames: usize) -> Vec<i16> {
        let mut result = Vec::with_capacity(channels * frames);
        for frame in 0..frames {
            let left = ((frame as f64 * 0.07).sin() * 20_000.0) as i16;
            let right = ((frame as f64 * 0.11).cos() * 9_000.0) as i16;
            result.push(left);
            if channels == 2 {
                result.push(right);
            }
        }
        result
    }

    fn temp_path(ext: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("vx-audio-tests-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir.join(format!("test.{ext}"))
    }

    #[test]
    fn wav_stereo_and_mono_round_trip_headers_and_samples() {
        for channels in [1u16, 2u16] {
            let path = temp_path("wav");
            let pcm = synthetic(usize::from(channels), 2_000);
            let bytes =
                encode_interleaved_i16(&path, AudioFormat::Wav, 16_000, channels, &pcm).unwrap();
            assert!(bytes > 44);
            let mut reader = hound::WavReader::open(&path).unwrap();
            assert_eq!(reader.spec().channels, channels);
            assert_eq!(reader.spec().sample_rate, 16_000);
            let decoded: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
            assert_eq!(decoded, pcm);
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn flac_stereo_and_mono_round_trip_headers_and_samples() {
        for channels in [1u16, 2u16] {
            let path = temp_path("flac");
            let pcm = synthetic(usize::from(channels), 5_000);
            let bytes =
                encode_interleaved_i16(&path, AudioFormat::Flac, 16_000, channels, &pcm).unwrap();
            let encoded = fs::read(&path).unwrap();
            assert_eq!(&encoded[..4], b"fLaC");
            assert!(bytes > 42);
            let streaminfo = u32::from_be_bytes(encoded[18..22].try_into().unwrap());
            assert_eq!(((streaminfo >> 9) & 0x7) + 1, u32::from(channels));
            let total_samples = ((u64::from(encoded[21] & 0x0f) << 32)
                | (u64::from(encoded[22]) << 24)
                | (u64::from(encoded[23]) << 16)
                | (u64::from(encoded[24]) << 8)
                | u64::from(encoded[25]))
                & 0x0f_ffff_ffff;
            assert_eq!(total_samples, 5_000);
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn flac_short_final_block_is_not_padded_past_the_declared_length() {
        // 4096 + 5 samples: the final frame must hold exactly 5, or decoders emit extra zeros
        // and the STREAMINFO MD5 (computed over 4101 samples) no longer verifies.
        let path = temp_path("flac");
        let pcm = synthetic(1, 4_101);
        encode_interleaved_i16(&path, AudioFormat::Flac, 16_000, 1, &pcm).unwrap();
        let encoded = fs::read(&path).unwrap();
        // Last frame header: sync FFF8, blocksize code 0b0110 (8-bit size-1 after the
        // one-byte frame number 1), mono/16-bit.
        let last = (42..encoded.len() - 6)
            .rev()
            .find(|&i| {
                encoded[i] == 0xFF
                    && encoded[i + 1] == 0xF8
                    && encoded[i + 2] >> 4 == 0b0110
                    && encoded[i + 4] == 0x01
            })
            .expect("final frame header");
        let block = usize::from(encoded[last + 5]) + 1;
        assert_eq!(block, 5, "final frame must not be zero-padded");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn ogg_opus_stereo_and_mono_headers_and_packet_counts() {
        for channels in [1u16, 2u16] {
            let path = temp_path("ogg");
            let pcm = synthetic(usize::from(channels), 1_000);
            let result =
                encode_interleaved_i16(&path, AudioFormat::OggOpus, 16_000, channels, &pcm);
            let bytes = match result {
                Ok(bytes) => bytes,
                Err(VxError::Encode(message))
                    if message.contains("libopus.so.0 is unavailable") =>
                {
                    return;
                }
                Err(error) => panic!("unexpected Opus encode failure: {error}"),
            };
            assert!(bytes > 100);
            let data = fs::read(&path).unwrap();
            assert!(data.starts_with(b"OggS"));
            let mut reader = ogg::PacketReader::new(Cursor::new(data));
            let head = reader.read_packet().unwrap().unwrap();
            assert_eq!(&head.data[..8], b"OpusHead");
            assert_eq!(head.data[9], channels as u8);
            let tags = reader.read_packet().unwrap().unwrap();
            assert_eq!(&tags.data[..8], b"OpusTags");
            let audio = reader.read_packet().unwrap().unwrap();
            assert!(!audio.data.is_empty());
            let mut audio_packets = 1;
            while let Some(packet) = reader.read_packet().unwrap() {
                assert!(!packet.data.is_empty());
                audio_packets += 1;
            }
            assert!(audio_packets >= 3);
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn verify_accepts_every_complete_encode_and_rejects_torn_ones() {
        // Short edge lengths, then 40 s: past FLAC frame 128 (~33 s), where numbers go multi-byte.
        for frames in [160, 4_095, 4_096, 4_097, 40 * 16_000 + 123] {
            for format in [AudioFormat::Wav, AudioFormat::Flac, AudioFormat::OggOpus] {
                for channels in [1u16, 2] {
                    let path = temp_path(format.extension());
                    let pcm = synthetic(usize::from(channels), frames);
                    match encode_interleaved_i16(&path, format, 16_000, channels, &pcm) {
                        Err(VxError::Encode(m)) if m.contains("libopus.so.0 is unavailable") => {
                            continue;
                        }
                        other => other.unwrap(),
                    };
                    let label = format!("{format:?} x{channels} {frames} frames");
                    let n = frames as u64;
                    assert_eq!(
                        verify_encoded_file(&path, format, Some(channels), Some(n)).unwrap(),
                        n,
                        "{label}"
                    );
                    assert_eq!(
                        verify_encoded_file(&path, format, None, None).unwrap(),
                        n,
                        "{label}"
                    );
                    assert!(
                        verify_encoded_file(&path, format, Some(3 - channels), None).is_err(),
                        "{label}"
                    );
                    assert!(
                        verify_encoded_file(&path, format, None, Some(n + 1)).is_err(),
                        "{label}"
                    );
                    let whole = fs::read(&path).unwrap();
                    let cuts = [1, 2, 3, 100, 5_000, whole.len() / 2, whole.len() - 30];
                    for cut in cuts.into_iter().filter(|c| *c < whole.len()) {
                        fs::write(&path, &whole[..whole.len() - cut]).unwrap();
                        assert!(
                            verify_encoded_file(&path, format, None, None).is_err(),
                            "{label} cut {cut} bytes"
                        );
                    }
                    let _ = fs::remove_file(path);
                }
            }
        }
    }

    #[test]
    fn flac_damaged_in_the_middle_is_rejected() {
        for channels in [1u16, 2] {
            let path = temp_path("flac");
            let pcm = synthetic(usize::from(channels), 40 * 16_000);
            encode_interleaved_i16(&path, AudioFormat::Flac, 16_000, channels, &pcm).unwrap();
            let whole = fs::read(&path).unwrap();
            // One flipped bit at a quarter, a half and in the second frame: header and last frame intact.
            for at in [whole.len() / 4, whole.len() / 2, 42 + 4_000] {
                let mut bad = whole.clone();
                bad[at] ^= 0x10;
                fs::write(&path, &bad).unwrap();
                assert!(
                    verify_encoded_file(&path, AudioFormat::Flac, None, None).is_err(),
                    "x{channels} bit flipped at byte {at} of {}",
                    whole.len()
                );
            }
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn flac_frame_numbers_decode_at_every_width() {
        for (bytes, n) in [
            (&[0x7F][..], 127),
            (&[0xC2, 0x80], 128),
            (&[0xDF, 0xBF], 2_047),
            (&[0xE0, 0xA0, 0x80], 2_048),
            (&[0xEF, 0xBF, 0xBF], 65_535),
            (&[0xF0, 0x90, 0x80, 0x80], 65_536),
        ] {
            assert_eq!(flac_utf8_number(bytes), Some(n), "{bytes:02X?}");
        }
        assert_eq!(flac_utf8_number(&[0xC2]), None, "truncated");
        assert_eq!(flac_utf8_number(&[0xC2, 0x00]), None, "bad continuation");
        assert_eq!(flac_utf8_number(&[0x80]), None, "stray continuation");
    }

    #[test]
    fn silent_right_channel_is_classified_as_mono_speakerphone() {
        let mut stereo = synthetic(2, 1000);
        for sample in stereo.iter_mut().skip(1).step_by(2) {
            *sample = 0;
        }
        assert!(right_channel_is_silent(&stereo));
        let audible = synthetic(2, 1000);
        assert!(!right_channel_is_silent(&audible));
    }

    #[test]
    fn quiet_but_present_monitor_is_not_discarded() {
        let tone = |dbfs: f64| -> Vec<i16> {
            let amp = 32768.0 * 10f64.powf(dbfs / 20.0);
            // A short burst in a mostly empty channel: low RMS, audible peak.
            let mut s = synthetic(2, 1000);
            for (i, v) in s.iter_mut().skip(1).step_by(2).enumerate() {
                *v = if i < 100 {
                    ((i as f64 * 0.11).sin() * amp) as i16
                } else {
                    0
                };
            }
            s
        };
        assert!(!right_channel_is_silent(&tone(-50.0)));
        assert!(right_channel_is_silent(&tone(-80.0)));
    }

    #[test]
    fn invalid_interleaving_is_rejected_before_file_write() {
        let error = match encode_interleaved_i16(
            Path::new("ignored.wav"),
            AudioFormat::Wav,
            16_000,
            2,
            &[1],
        ) {
            Ok(_) => panic!("invalid interleaving should fail"),
            Err(error) => error,
        };
        assert!(matches!(error, VxError::Encode(_)));
    }
}
