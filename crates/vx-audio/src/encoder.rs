use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use vx_core::{AudioFormat, VxError, VxResult};

/// Streaming or buffered in-process audio encoder trait for `vx-audio`.
pub trait AudioEncoder: Send {
    fn write_interleaved_i16(&mut self, samples: &[i16]) -> VxResult<()>;
    fn finish(self: Box<Self>) -> VxResult<u64>;
}

/// Pure-Rust in-process encoder for interleaved 16-bit PCM samples.
///
/// - `AudioFormat::Wav`: pure-Rust `hound`.
/// - `AudioFormat::Flac`: pure-Rust `flacenc`.
/// - `AudioFormat::OggOpus`: pure-Rust `ogg` container + runtime `libopus.so.0` (Worker 1).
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
    if samples.len() % (channels as usize) != 0 {
        return Err(VxError::Encode(
            "interleaved sample buffer length is not a multiple of channels".into(),
        ));
    }

    match format {
        AudioFormat::Wav => encode_wav(path, sample_rate, channels, samples),
        AudioFormat::Flac => encode_flac(path, sample_rate, channels, samples),
        AudioFormat::OggOpus => {
            let _ = ogg::writing::PacketWriter::new(Vec::<u8>::new());
            Err(VxError::NotImplemented {
                subsystem: "vx-audio",
                feature: "OggOpus encoding via ogg + dlopen libopus.so.0 (Worker 1)",
            })
        }
    }
}

fn encode_wav(path: &Path, sample_rate: u32, channels: u16, samples: &[i16]) -> VxResult<u64> {
    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .map_err(|e| VxError::Encode(format!("WAV create failed: {e}")))?;
    for &sample in samples {
        writer
            .write_sample(sample)
            .map_err(|e| VxError::Encode(format!("WAV write failed: {e}")))?;
    }
    writer
        .finalize()
        .map_err(|e| VxError::Encode(format!("WAV finalize failed: {e}")))?;
    Ok(std::fs::metadata(path)?.len())
}

fn encode_flac(path: &Path, sample_rate: u32, channels: u16, samples: &[i16]) -> VxResult<u64> {
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| VxError::Encode(format!("invalid FLAC encoder config: {e:?}")))?;
    let i32_samples: Vec<i32> = samples.iter().map(|&s| i32::from(s)).collect();
    let source = flacenc::source::MemSource::from_samples(
        &i32_samples,
        channels as usize,
        16,
        sample_rate as usize,
    );
    let flac_stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| VxError::Encode(format!("FLAC encode failed: {e:?}")))?;
    let mut sink = ByteSink::new();
    flac_stream
        .write(&mut sink)
        .map_err(|e| VxError::Encode(format!("FLAC bitstream serialization failed: {e:?}")))?;
    let bytes = sink.as_slice();
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    std::io::Write::write_all(&mut writer, bytes)?;
    std::io::Write::flush(&mut writer)?;
    Ok(bytes.len() as u64)
}
