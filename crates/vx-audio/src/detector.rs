//! Botless meeting observation from native audio streams and passive local browser tabs.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::Utc;
use vx_core::{DetectedMeeting, MeetingDetector, VxError, VxResult};

#[cfg(test)]
use crate::pulse_ffi::PulseSource;
use crate::pulse_ffi::{PulseAudioClient, PulseRuntimeProbe, PulseSnapshot};

const CHROME_DEBUG_PORTS: [u16; 2] = [9222, 9223];
const DEVTOOLS_TIMEOUT: Duration = Duration::from_millis(150);
const MAX_DEVTOOLS_RESPONSE: usize = 1_000_000;

/// Platform-independent, botless meeting detector. It never joins or interacts with a call.
pub struct BotlessMeetingDetector;

impl BotlessMeetingDetector {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BotlessMeetingDetector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MeetingDetector for BotlessMeetingDetector {
    async fn poll_once(&self) -> VxResult<Option<DetectedMeeting>> {
        let snapshot = match tokio::task::spawn_blocking(PulseRuntimeProbe::inspect).await {
            Ok(Ok(snapshot)) => snapshot,
            Ok(Err(error)) => {
                tracing::debug!(%error, "PulseAudio introspection unavailable; meeting detector returning no match");
                return Ok(None);
            }
            Err(error) => {
                return Err(VxError::Detection(format!(
                    "audio snapshot worker failed: {error}"
                )));
            }
        };

        let live = |c: &PulseAudioClient| !c.corked && !is_ignored(c);
        if !snapshot
            .source_outputs
            .iter()
            .chain(&snapshot.sink_inputs)
            .any(live)
        {
            return Ok(None);
        }
        let tab = match tokio::task::spawn_blocking(read_chrome_meeting_tab).await {
            Ok(tab) => tab,
            Err(error) => {
                tracing::debug!(%error, "passive Chrome tab inspection failed");
                None
            }
        };
        Ok(assess(&snapshot, tab.as_ref()))
    }
}

/// Decide from one stream list (and a meeting tab, when a DevTools port shows one).
///
/// The signal that is there for every browser and every call app: one application both
/// capturing a microphone (a live, uncorked capture on a source that is not a speakers monitor)
/// and playing audio. A video or music plays without capturing; dictation captures without
/// playing; dictation in one app while a video plays in another is two applications.
fn assess(snapshot: &PulseSnapshot, tab: Option<&BrowserMeetingTab>) -> Option<DetectedMeeting> {
    let microphone_source_indices = snapshot
        .sources
        .iter()
        .filter(|source| source.monitor_of_sink_name.is_none())
        .map(|source| source.index)
        .collect::<std::collections::HashSet<_>>();
    let live_mics = snapshot
        .source_outputs
        .iter()
        .filter(|client| {
            !client.corked
                && !is_ignored(client)
                && microphone_source_indices.contains(&client.device_index)
        })
        .collect::<Vec<_>>();
    let live_playback = snapshot
        .sink_inputs
        .iter()
        .filter(|client| !client.corked && !is_ignored(client))
        .collect::<Vec<_>>();
    let mic_present = !live_mics.is_empty();
    let playback_present = !live_playback.is_empty();
    if !mic_present && !playback_present {
        return None;
    }
    // The playback stream of an app that also captures the mic, e.g. Chrome's "Google Chrome"
    // next to its "Google Chrome input".
    let two_way = live_playback
        .iter()
        .find(|play| live_mics.iter().any(|mic| same_app(mic, play)));

    let client_names = snapshot
        .source_outputs
        .iter()
        .chain(snapshot.sink_inputs.iter())
        .filter(|client| !client.corked && !is_ignored(client))
        .flat_map(|client| {
            [
                client.application_name.as_deref().unwrap_or_default(),
                client.process_binary.as_deref().unwrap_or_default(),
                client.stream_name.as_str(),
            ]
        })
        .collect::<Vec<_>>();
    let client_app = client_names
        .iter()
        .find_map(|name| classify_meeting_app(name));
    let tab_app = tab.and_then(|tab| classify_meeting_app(&format!("{} {}", tab.title, tab.url)));
    let app_name = tab_app
        .or(client_app)
        .map(str::to_string)
        .or_else(|| two_way.map(|play| display_client_name(play)))?;

    // A matching browser call tab is strong evidence; client names alone need both active
    // capture and playback to avoid reporting a passive app launch as a meeting.
    let confidence = if tab_app.is_some() {
        if mic_present && playback_present {
            0.98
        } else {
            0.90
        }
    } else if two_way.is_some() {
        0.88
    } else if client_app.is_some() && mic_present && playback_present {
        0.82
    } else if mic_present {
        0.68
    } else {
        0.58
    };
    Some(DetectedMeeting {
        app_name,
        window_title: tab.map(|tab| tab.title.clone()),
        chrome_tab_title: tab.map(|tab| tab.title.clone()),
        active_mic_clients: live_mics.iter().map(|c| display_client_name(c)).collect(),
        active_playback_clients: live_playback
            .iter()
            .map(|c| display_client_name(c))
            .collect(),
        confidence,
        detected_at: Utc::now(),
    })
}

/// Same program: its binary when the server reports one, else its name without Chrome's
/// " input" suffix.
fn same_app(a: &PulseAudioClient, b: &PulseAudioClient) -> bool {
    if let (Some(x), Some(y)) = (&a.process_binary, &b.process_binary) {
        return !x.is_empty() && x.eq_ignore_ascii_case(y);
    }
    let name = |c: &PulseAudioClient| {
        let n = c.application_name.as_deref().unwrap_or_default().trim();
        n.strip_suffix(" input").unwrap_or(n).to_ascii_lowercase()
    };
    !name(a).is_empty() && name(a) == name(b)
}

/// Streams that never make a meeting: VXScribe's own, desktop audio settings/alerts, and a
/// voice assistant's (talking to the Claude or ChatGPT desktop app holds the mic and plays audio,
/// like a call, but it is not one).
fn is_ignored(client: &PulseAudioClient) -> bool {
    is_vxscribe(client) || is_voice_assistant(client) || is_desktop_shell_audio(client)
}

fn is_desktop_shell_audio(client: &PulseAudioClient) -> bool {
    let binary = client.process_binary.as_deref().unwrap_or_default();
    let app = client.application_name.as_deref().unwrap_or_default();
    let stream = client.stream_name.as_str();
    [binary, app, stream].iter().any(|v| {
        let low = v.to_ascii_lowercase();
        low.contains("plasmashell")
            || low.contains("org.kde.plasma-pa")
            || low.contains("pavucontrol")
            || low.contains("canberra")
            || low.contains("systemsettings")
            || low.contains("mictest-playback")
    })
}

fn is_voice_assistant(client: &PulseAudioClient) -> bool {
    let binary = client.process_binary.as_deref().unwrap_or_default();
    let app = client.application_name.as_deref().unwrap_or_default().trim();
    ["claude-desktop", "claude", "chatgpt"]
        .iter()
        .any(|b| binary.eq_ignore_ascii_case(b))
        || ["claude", "chatgpt"]
            .iter()
            .any(|a| app.eq_ignore_ascii_case(a))
}

fn is_vxscribe(client: &PulseAudioClient) -> bool {
    [
        client.application_name.as_deref(),
        client.process_binary.as_deref(),
        Some(client.stream_name.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|value| {
        let value = value.to_ascii_lowercase();
        value.contains("vxscribe") || value.contains("vx-audio") || value.contains("copilot")
    })
}

fn display_client_name(client: &PulseAudioClient) -> String {
    client
        .application_name
        .as_deref()
        .or(client.process_binary.as_deref())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&client.stream_name)
        .to_string()
}

/// Classify a browser tab title + URL as a meeting platform when recognized.
pub fn classify_browser_tab(title: &str, url: &str) -> Option<&'static str> {
    classify_meeting_app(&format!("{title} {url}"))
}

fn classify_meeting_app(value: &str) -> Option<&'static str> {
    let value = value.to_ascii_lowercase();
    // Native clients' PulseAudio process binaries; exact, since "zoom" is a common substring.
    match value.trim() {
        "zoom" | "zoom.real" => return Some("Zoom"),
        "teams" | "teams-for-linux" => return Some("Microsoft Teams"),
        _ => {}
    }
    let indicators: [(&[&str], &str); 9] = [
        (&["google meet", "meet.google.com", "gmeet"], "Google Meet"),
        (
            &[
                "zoom.us",
                "zoom meeting",
                "zoom webinar",
                "zoommtg",
                "zoom voiceengine",
                "app.zoom.us",
            ],
            "Zoom",
        ),
        (
            &["microsoft teams", "teams.microsoft.com", "teams.live.com", "teams call"],
            "Microsoft Teams",
        ),
        (&["webex", "cisco meeting"], "Webex"),
        (
            &["slack huddle", "slack call", "app.slack.com/huddle"],
            "Slack Huddle",
        ),
        (&["discord", "discord.com/app", "discord.com/channels"], "Discord"),
        (&["whereby.com", "meet.jit.si", "chime.aws", "ringcentral"], "Video Call"),
        (&["nhep", "nhep call", "nhep meeting"], "NHEP"),
        (&["huddle"], "Huddle"),
    ];
    indicators.iter().find_map(|(needles, app)| {
        needles
            .iter()
            .any(|needle| value.contains(needle))
            .then_some(*app)
    })
}

#[derive(Debug, Clone)]
struct BrowserMeetingTab {
    title: String,
    url: String,
}

fn read_chrome_meeting_tab() -> Option<BrowserMeetingTab> {
    let started = Instant::now();
    for port in CHROME_DEBUG_PORTS {
        if started.elapsed() > Duration::from_millis(500) {
            break;
        }
        if let Some(tab) = read_chrome_port(port)
            .into_iter()
            .flatten()
            .find(|tab| classify_meeting_app(&format!("{} {}", tab.title, tab.url)).is_some())
        {
            return Some(tab);
        }
    }
    None
}

fn read_chrome_port(port: u16) -> Option<Vec<BrowserMeetingTab>> {
    // Port 9224 is intentionally excluded because it is reserved for the trading browser.
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, DEVTOOLS_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(DEVTOOLS_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(DEVTOOLS_TIMEOUT)).ok()?;
    let request =
        format!("GET /json HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = Vec::with_capacity(4096);
    let mut buffer = [0u8; 8192];
    while response.len() < MAX_DEVTOOLS_RESPONSE {
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&buffer[..read.min(MAX_DEVTOOLS_RESPONSE - response.len())]);
    }
    let response = String::from_utf8_lossy(&response);
    let (_, body) = response.split_once("\r\n\r\n")?;
    parse_chrome_tabs(body)
}

fn parse_chrome_tabs(body: &str) -> Option<Vec<BrowserMeetingTab>> {
    let mut parser = JsonCursor {
        bytes: body.as_bytes(),
        position: 0,
    };
    parser.skip_whitespace();
    parser.expect(b'[')?;
    let mut tabs = Vec::new();
    parser.skip_whitespace();
    if parser.consume(b']') {
        return Some(tabs);
    }
    loop {
        let (kind, title, url) = parser.parse_tab_object()?;
        let title = title.unwrap_or_default();
        if kind.as_deref().is_none_or(|kind| kind == "page") && !title.trim().is_empty() {
            tabs.push(BrowserMeetingTab {
                title,
                url: url.unwrap_or_default(),
            });
        }
        if parser.consume(b']') {
            break;
        }
        parser.expect(b',')?;
    }
    parser.skip_whitespace();
    (parser.position == parser.bytes.len()).then_some(tabs)
}

struct JsonCursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl JsonCursor<'_> {
    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.position += 1;
        }
    }

    fn consume(&mut self, expected: u8) -> bool {
        self.skip_whitespace();
        if self.bytes.get(self.position) == Some(&expected) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: u8) -> Option<()> {
        self.consume(expected).then_some(())
    }

    fn parse_string(&mut self) -> Option<String> {
        self.skip_whitespace();
        self.expect(b'"')?;
        let mut result = String::new();
        loop {
            let byte = *self.bytes.get(self.position)?;
            self.position += 1;
            match byte {
                b'"' => return Some(result),
                b'\\' => {
                    let escaped = *self.bytes.get(self.position)?;
                    self.position += 1;
                    match escaped {
                        b'"' => result.push('"'),
                        b'\\' => result.push('\\'),
                        b'/' => result.push('/'),
                        b'b' => result.push('\u{0008}'),
                        b'f' => result.push('\u{000c}'),
                        b'n' => result.push('\n'),
                        b'r' => result.push('\r'),
                        b't' => result.push('\t'),
                        b'u' => {
                            let first = self.parse_hex_quad()?;
                            let scalar = if (0xd800..=0xdbff).contains(&first) {
                                if self.bytes.get(self.position..self.position + 2)? != b"\\u" {
                                    return None;
                                }
                                self.position += 2;
                                let second = self.parse_hex_quad()?;
                                if !(0xdc00..=0xdfff).contains(&second) {
                                    return None;
                                }
                                0x10000
                                    + ((u32::from(first) - 0xd800) << 10)
                                    + (u32::from(second) - 0xdc00)
                            } else {
                                u32::from(first)
                            };
                            result.push(char::from_u32(scalar)?);
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1f => return None,
                0x20..=0x7f => result.push(char::from(byte)),
                _ => {
                    self.position -= 1;
                    let rest = std::str::from_utf8(&self.bytes[self.position..]).ok()?;
                    let ch = rest.chars().next()?;
                    self.position += ch.len_utf8();
                    result.push(ch);
                }
            }
        }
    }

    fn parse_hex_quad(&mut self) -> Option<u16> {
        let digits = self.bytes.get(self.position..self.position + 4)?;
        let mut value = 0u16;
        for digit in digits {
            value = value.checked_mul(16)? + u16::from((*digit as char).to_digit(16)? as u8);
        }
        self.position += 4;
        Some(value)
    }

    fn parse_tab_object(&mut self) -> Option<(Option<String>, Option<String>, Option<String>)> {
        self.expect(b'{')?;
        let mut kind = None;
        let mut title = None;
        let mut url = None;
        self.skip_whitespace();
        if self.consume(b'}') {
            return Some((kind, title, url));
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            let target = match key.as_str() {
                "type" => Some(&mut kind),
                "title" => Some(&mut title),
                "url" => Some(&mut url),
                _ => None,
            };
            if let Some(target) = target {
                if self.bytes.get(self.position).copied() == Some(b'"') {
                    *target = self.parse_string();
                } else {
                    self.skip_value()?;
                }
            } else {
                self.skip_value()?;
            }
            if self.consume(b'}') {
                return Some((kind, title, url));
            }
            self.expect(b',')?;
        }
    }

    fn skip_value(&mut self) -> Option<()> {
        self.skip_whitespace();
        match *self.bytes.get(self.position)? {
            b'"' => {
                self.parse_string()?;
            }
            b'{' => {
                self.position += 1;
                if self.consume(b'}') {
                    return Some(());
                }
                loop {
                    self.parse_string()?;
                    self.expect(b':')?;
                    self.skip_value()?;
                    if self.consume(b'}') {
                        break;
                    }
                    self.expect(b',')?;
                }
            }
            b'[' => {
                self.position += 1;
                if self.consume(b']') {
                    return Some(());
                }
                loop {
                    self.skip_value()?;
                    if self.consume(b']') {
                        break;
                    }
                    self.expect(b',')?;
                }
            }
            _ => {
                while self.bytes.get(self.position).is_some_and(|byte| {
                    !matches!(*byte, b',' | b']' | b'}') && !byte.is_ascii_whitespace()
                }) {
                    self.position += 1;
                }
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn poll_once_runs_cleanly_and_ignores_vxscribe_clients() {
        let result = BotlessMeetingDetector::new().poll_once().await;
        assert!(
            result.is_ok(),
            "meeting poll should tolerate absent PulseAudio state: {result:?}"
        );
        let own_client = PulseAudioClient {
            client_index: 1,
            device_index: 2,
            stream_name: "VXScribe mic capture".into(),
            application_name: Some("vxscribe".into()),
            process_binary: Some("vxscribe".into()),
            process_id: Some("123".into()),
            corked: false,
        };
        assert!(is_vxscribe(&own_client));
        assert_eq!(
            classify_meeting_app("Google Meet - Weekly planning"),
            Some("Google Meet")
        );
        assert_eq!(classify_meeting_app("music player"), None);
    }

    #[test]
    fn native_zoom_client_is_recognised_but_a_bare_browser_is_not() {
        // How the Linux Zoom client registers its PulseAudio streams.
        assert_eq!(classify_meeting_app("ZOOM VoiceEngine"), Some("Zoom"));
        assert_eq!(classify_meeting_app("zoom"), Some("Zoom"));
        assert_eq!(classify_meeting_app("zoom.real"), Some("Zoom"));
        assert_eq!(
            classify_meeting_app("teams-for-linux"),
            Some("Microsoft Teams")
        );
        // Substrings of unrelated names must not match.
        assert_eq!(classify_meeting_app("zoomer audio editor"), None);
        // A browser with mic + playback could be dictation or a video; only a call tab says call.
        assert_eq!(classify_meeting_app("Google Chrome"), None);
    }

    #[test]
    fn chrome_tab_parser_handles_escaped_titles_and_nested_fields() {
        let tabs = parse_chrome_tabs(r#"[{"type":"background_page","title":"ignored","nested":{"x":[1,true]}},{"type":"page","title":"Meet \"Planning\" \uD83D\uDE80","url":"https://meet.google.com/abc"}]"#).unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].title, "Meet \"Planning\" 🚀");
        assert_eq!(tabs[0].url, "https://meet.google.com/abc");
    }

    /// Streams as the live check listed them (`runs/live-chrome-call.txt`): Chrome's capture is
    /// "Google Chrome input" / "RecordStream", its playback "Google Chrome" / "Playback".
    fn stream(app: &str, binary: &str, name: &str, device: u32, corked: bool) -> PulseAudioClient {
        PulseAudioClient {
            client_index: 1,
            device_index: device,
            stream_name: name.into(),
            application_name: Some(app.into()),
            process_binary: Some(binary.into()),
            process_id: Some("217".into()),
            corked,
        }
    }

    const MIC: u32 = 59;
    const MONITOR: u32 = 39;

    fn snapshot(mics: Vec<PulseAudioClient>, plays: Vec<PulseAudioClient>) -> PulseSnapshot {
        PulseSnapshot {
            server_name: None,
            server_version: None,
            default_source_name: None,
            default_sink_name: None,
            default_monitor_name: None,
            sources: vec![
                PulseSource {
                    index: MIC,
                    name: "mic".into(),
                    monitor_of_sink_name: None,
                },
                PulseSource {
                    index: MONITOR,
                    name: "speakers.monitor".into(),
                    monitor_of_sink_name: Some("speakers".into()),
                },
            ],
            sinks: vec![],
            source_outputs: mics,
            sink_inputs: plays,
        }
    }

    fn chrome_mic(corked: bool) -> PulseAudioClient {
        stream("Google Chrome input", "chrome", "RecordStream", MIC, corked)
    }

    fn chrome_playback() -> PulseAudioClient {
        stream("Google Chrome", "chrome", "Playback", 52, false)
    }

    #[test]
    fn a_call_in_a_browser_tab_is_a_meeting_without_any_debug_port() {
        let m = assess(
            &snapshot(vec![chrome_mic(false)], vec![chrome_playback()]),
            None,
        )
        .expect("a browser call");
        assert!(m.confidence >= 0.8, "{m:?}");
        assert_eq!(m.app_name, "Google Chrome");
        // Muted (Chrome keeps the capture open and uncorked): still the same meeting.
        assert!(
            assess(
                &snapshot(vec![chrome_mic(false)], vec![chrome_playback()]),
                None
            )
            .is_some()
        );
    }

    #[test]
    fn a_video_or_music_in_the_browser_is_not_a_meeting() {
        let only_playback = assess(&snapshot(vec![], vec![chrome_playback()]), None);
        assert!(
            only_playback.as_ref().is_none_or(|m| m.confidence < 0.8),
            "{only_playback:?}"
        );
        // A corked capture (a page that opened the mic and paused it) is not live.
        let corked = assess(
            &snapshot(vec![chrome_mic(true)], vec![chrome_playback()]),
            None,
        );
        assert!(
            corked.as_ref().is_none_or(|m| m.confidence < 0.8),
            "{corked:?}"
        );
    }

    #[test]
    fn dictation_holding_the_mic_while_the_browser_plays_a_video_is_not_a_meeting() {
        let dictation = stream(
            "ALSA plug-in [python3]",
            "python3",
            "ALSA Capture",
            MIC,
            false,
        );
        let m = assess(&snapshot(vec![dictation], vec![chrome_playback()]), None);
        assert!(m.as_ref().is_none_or(|m| m.confidence < 0.8), "{m:?}");
    }

    #[test]
    fn the_audio_servers_own_loopback_is_not_a_meeting() {
        // As pipewire-pulse lists module-loopback (`runs/live-loopback.txt`): no name, no binary.
        let unnamed = |name: &str, device| PulseAudioClient {
            application_name: None,
            process_binary: None,
            ..stream("", "", name, device, false)
        };
        let m = assess(
            &snapshot(
                vec![unnamed("loopback-33-12 input", MIC)],
                vec![unnamed("loopback-33-12 output", 52)],
            ),
            None,
        );
        assert!(m.as_ref().is_none_or(|m| m.confidence < 0.8), "{m:?}");
    }

    #[test]
    fn a_voice_call_with_the_claude_desktop_app_is_not_a_meeting() {
        // As pipewire-pulse lists the Claude desktop app in voice mode (2026-11-28): it captures
        // the mic and plays back, which alone scored 0.88 and opened VXScribe's mic.
        let claude_mic = stream("Claude", "claude-desktop", "RecordStream", MIC, false);
        let claude_play = stream("Claude", "claude-desktop", "Playback", 52, false);
        assert!(is_voice_assistant(&claude_mic));
        let m = assess(
            &snapshot(vec![claude_mic.clone()], vec![claude_play.clone()]),
            None,
        );
        assert!(m.is_none(), "{m:?}");
        // A real call in the browser next to it is still a meeting, named for the browser.
        let m = assess(
            &snapshot(
                vec![claude_mic, chrome_mic(false)],
                vec![claude_play, chrome_playback()],
            ),
            None,
        )
        .expect("the browser call");
        assert!(m.confidence >= 0.8, "{m:?}");
        assert_eq!(m.app_name, "Google Chrome");
        assert!(!is_voice_assistant(&chrome_mic(false)));
    }

    #[test]
    fn a_browser_recording_the_speakers_monitor_is_not_a_meeting() {
        let monitor = stream(
            "Google Chrome input",
            "chrome",
            "RecordStream",
            MONITOR,
            false,
        );
        let m = assess(&snapshot(vec![monitor], vec![chrome_playback()]), None);
        assert!(m.as_ref().is_none_or(|m| m.confidence < 0.8), "{m:?}");
    }
}
