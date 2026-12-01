//! Free on-device speech-to-text via local `faster-whisper` (CTranslate2 + PyAV).
//! Decodes FLAC, WAV, Ogg/Opus, M4A, and WebM in-process via PyAV without shelling out to ffmpeg.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;

use chrono::Utc;
use serde::Deserialize;
use tokio::process::Command;
use vx_core::{
    ChannelLayout, ProviderVendor, SttRequest, Transcript, TranscriptSegment, VxError, VxResult,
};

use crate::stt::NO_SPEECH;

pub const DEFAULT_MODEL: &str = "small.en";

pub const KNOWN_MODELS: &[&str] = &[
    "small.en",
    "small",
    "base",
    "tiny.en",
    "tiny",
    "medium",
    "large-v3-turbo",
];

const WHISPER_SCRIPT: &str = r#"
import json
import os
import sys
import av
import numpy as np
from faster_whisper import WhisperModel

audio_path, model_id, stereo_flag, language = sys.argv[1:5]
offline = os.environ.get("VXSCRIBE_LOCAL_WHISPER_OFFLINE", "") == "1"
want_stereo = stereo_flag == "1"
lang = language.strip() or None

def load_model():
    try:
        return WhisperModel(model_id, device="cpu", compute_type="int8", local_files_only=True)
    except Exception:
        if offline:
            raise
        return WhisperModel(model_id, device="cpu", compute_type="int8", local_files_only=False)

container = av.open(audio_path)
stream = next((s for s in container.streams if s.type == "audio"), None)
if stream is None:
    raise RuntimeError("audio file contains no audio stream")

channels = getattr(stream, "channels", 1) or 1
use_stereo = want_stereo and channels >= 2
resampler = av.AudioResampler(
    format="fltp",
    layout="stereo" if use_stereo else "mono",
    rate=16000,
)

chunks_l = []
chunks_r = []
for frame in container.decode(stream):
    for out_frame in resampler.resample(frame):
        arr = out_frame.to_ndarray()
        chunks_l.append(arr[0].astype(np.float32, copy=False))
        if use_stereo and arr.shape[0] > 1:
            chunks_r.append(arr[1].astype(np.float32, copy=False))
for out_frame in resampler.resample(None):
    arr = out_frame.to_ndarray()
    chunks_l.append(arr[0].astype(np.float32, copy=False))
    if use_stereo and arr.shape[0] > 1:
        chunks_r.append(arr[1].astype(np.float32, copy=False))

if not chunks_l:
    print(json.dumps({"language": lang, "duration_sec": 0.0, "segments": []}))
    sys.exit(0)

model = load_model()
left = np.concatenate(chunks_l)
duration_sec = float(len(left)) / 16000.0
out_segments = []
detected_lang = lang

def run_channel(samples, channel_idx, speaker_id):
    global detected_lang
    segs, info = model.transcribe(
        samples,
        language=lang,
        vad_filter=True,
        vad_parameters={"min_silence_duration_ms": 500},
    )
    if not detected_lang and getattr(info, "language", None):
        detected_lang = info.language
    for seg in segs:
        text = (seg.text or "").strip()
        if not text:
            continue
        out_segments.append({
            "start_sec": float(seg.start),
            "end_sec": float(seg.end),
            "channel": channel_idx,
            "speaker_id": speaker_id,
            "text": text,
        })

if use_stereo and chunks_r:
    right = np.concatenate(chunks_r)
    run_channel(left, 0, "Channel 0")
    run_channel(right, 1, "Channel 1 Speaker 0")
    out_segments.sort(key=lambda s: (s["start_sec"], s["end_sec"]))
else:
    run_channel(left, None, "Speaker 0")

print(json.dumps({
    "language": detected_lang,
    "duration_sec": duration_sec,
    "segments": out_segments,
}))
"#;

fn python_bin() -> String {
    std::env::var("VXSCRIBE_WHISPER_PYTHON")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "python3".to_owned())
}

fn check_python_ready(bin: &str) -> bool {
    std::process::Command::new(bin)
        .args(["-c", "import faster_whisper, av, numpy"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether `faster_whisper` + `av` + `numpy` are importable on this computer.
pub fn available() -> bool {
    if let Ok(custom) = std::env::var("VXSCRIBE_WHISPER_PYTHON")
        && !custom.trim().is_empty()
    {
        return check_python_ready(custom.trim());
    }
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| check_python_ready("python3"))
}

/// Faster-whisper models already cached in HuggingFace's local cache directory.
pub fn cached_models() -> Vec<String> {
    let hub_dir = std::env::var_os("HF_HUB_CACHE")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".cache/huggingface/hub"))
        });
    let Some(dir) = hub_dir else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter_map(|name| name.strip_prefix("models--Systran--faster-whisper-").map(str::to_owned))
        .collect();
    out.sort();
    out
}

pub fn validate_model_id(model: &str) -> VxResult<String> {
    let model = model.trim();
    if model.is_empty()
        || model.len() > 80
        || model.starts_with('-')
        || !model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/-".contains(c))
    {
        return Err(VxError::InvalidInput(format!(
            "invalid local Whisper model id {model:?}"
        )));
    }
    Ok(model.to_owned())
}

#[derive(Deserialize)]
struct WhisperOutput {
    language: Option<String>,
    duration_sec: f64,
    segments: Vec<WhisperSegment>,
}

#[derive(Deserialize)]
struct WhisperSegment {
    start_sec: f64,
    end_sec: f64,
    channel: Option<u8>,
    speaker_id: String,
    text: String,
}

pub async fn transcribe(request: &SttRequest, model: &str) -> VxResult<Transcript> {
    let model = validate_model_id(model)?;
    if !request.audio_path.exists() {
        return Err(VxError::InvalidInput(format!(
            "audio file does not exist: {}",
            request.audio_path.display()
        )));
    }
    let py = python_bin();
    if !check_python_ready(&py) {
        return Err(VxError::Config(
            "Local Whisper requires Python `faster-whisper`, `av`, and `numpy` installed."
                .to_owned(),
        ));
    }
    let stereo = request.enable_multichannel
        && request.layout == ChannelLayout::StereoMicLeftMonitorRight;
    let language = request
        .language
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();

    let output = Command::new(&py)
        .arg("-c")
        .arg(WHISPER_SCRIPT)
        .arg(&request.audio_path)
        .arg(&model)
        .arg(if stereo { "1" } else { "0" })
        .arg(&language)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| VxError::Provider {
            provider: ProviderVendor::LocalWhisper.as_str().to_owned(),
            detail: format!("failed to start local Whisper ({py}): {e}"),
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let snippet = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("local Whisper process failed");
        return Err(VxError::Provider {
            provider: ProviderVendor::LocalWhisper.as_str().to_owned(),
            detail: format!("local Whisper exited with {}: {snippet}", output.status),
        });
    }

    let stdout = String::from_utf8(output.stdout).map_err(|_| VxError::Provider {
        provider: ProviderVendor::LocalWhisper.as_str().to_owned(),
        detail: "local Whisper returned non-UTF-8 output".to_owned(),
    })?;
    let parsed: WhisperOutput = serde_json::from_str(stdout.trim()).map_err(|e| VxError::Provider {
        provider: ProviderVendor::LocalWhisper.as_str().to_owned(),
        detail: format!("local Whisper returned unreadable JSON: {e}"),
    })?;

    let mut segments = Vec::with_capacity(parsed.segments.len());
    for seg in parsed.segments {
        let text = seg.text.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        segments.push(TranscriptSegment {
            index: segments.len(),
            start_sec: seg.start_sec.max(0.0),
            end_sec: seg.end_sec.max(seg.start_sec),
            channel: seg.channel,
            speaker_id: seg.speaker_id,
            speaker_name: None,
            text,
            confidence: None,
        });
    }

    if segments.is_empty() {
        return Err(VxError::Refused(NO_SPEECH.to_owned()));
    }

    let full_text = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");

    Ok(Transcript {
        provider: ProviderVendor::LocalWhisper,
        model_id: model,
        language: parsed.language,
        duration_sec: parsed
            .duration_sec
            .max(segments.last().map_or(0.0, |s| s.end_sec)),
        segments,
        full_text,
        created_at: Utc::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use vx_core::AudioFormat;

    #[test]
    fn rejects_invalid_model_ids() {
        assert!(validate_model_id("").is_err());
        assert!(validate_model_id("--bad").is_err());
        assert!(validate_model_id("bad model").is_err());
        assert_eq!(validate_model_id("small.en").unwrap(), "small.en");
        assert_eq!(
            validate_model_id("large-v3-turbo").unwrap(),
            "large-v3-turbo"
        );
    }

    #[tokio::test]
    async fn missing_audio_file_fails_closed() {
        let err = transcribe(
            &SttRequest {
                audio_path: PathBuf::from("/nonexistent/vxscribe-missing.flac"),
                format: AudioFormat::Flac,
                layout: ChannelLayout::MonoExternal,
                model_id: None,
                language: None,
                enable_diarization: false,
                enable_multichannel: false,
                keyterms: Vec::new(),
            },
            "small.en",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, VxError::InvalidInput(_)), "{err}");
    }

    #[tokio::test]
    async fn real_local_whisper_transcribes_provider_test_clip() {
        if !available() || !cached_models().iter().any(|m| m == "small.en") {
            return;
        }
        let clip = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../vx-app/assets/provider-test.flac");
        let t = transcribe(
            &SttRequest {
                audio_path: clip,
                format: AudioFormat::Flac,
                layout: ChannelLayout::MonoExternal,
                model_id: None,
                language: Some("en".into()),
                enable_diarization: false,
                enable_multichannel: false,
                keyterms: Vec::new(),
            },
            "small.en",
        )
        .await
        .expect("local whisper transcribes test clip");
        assert_eq!(t.provider, ProviderVendor::LocalWhisper);
        assert!(
            t.full_text.to_lowercase().contains("testing"),
            "unexpected transcript: {}",
            t.full_text
        );
        assert!(!t.segments.is_empty());
    }
}
