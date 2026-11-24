use async_trait::async_trait;
use chrono::{DateTime, Utc};
use vx_core::{CalendarEvent, CalendarProvider, ConnectedAccount, VxError, VxResult};

/// Unified native calendar & invite provider across:
/// - Google Calendar REST API v3 + Gmail invite lookup (Workspace & Personal)
/// - Microsoft Graph Calendar + Mail (`chris@ndai.dev`)
/// - Apple iCloud CalDAV (PROPFIND / REPORT via `quick-xml` + `ical`)
/// - Generic `.ics` feed URLs (via `ical`)
pub struct NativeCalendarAggregator {
    _client: reqwest::Client,
}

impl NativeCalendarAggregator {
    pub fn new() -> Self {
        Self {
            _client: reqwest::Client::new(),
        }
    }
}

impl Default for NativeCalendarAggregator {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CalendarProvider for NativeCalendarAggregator {
    async fn list_events(
        &self,
        _account: &ConnectedAccount,
        _window_start: DateTime<Utc>,
        _window_end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>> {
        Err(VxError::NotImplemented {
            subsystem: "vx-cloud",
            feature: "NativeCalendarAggregator::list_events (Worker 3)",
        })
    }
}
