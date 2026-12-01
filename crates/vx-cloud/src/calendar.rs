use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, Local, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use reqwest::Method;
use serde::Deserialize;
use vx_core::{
    Attendee, CalendarEvent, CalendarProvider, CloudAccountKind, ConnectedAccount, VxError,
    VxResult,
};

use crate::credentials::{CALDAV_PASSWORD_KEY, CALDAV_URL_KEY, ICS_URL_KEY};
use crate::{CredentialSource, ensure_ok, net_err, same_site_url};

const ICLOUD_CALDAV: &str = "https://caldav.icloud.com/";
const MEETING_HOSTS: [&str; 4] = [
    "meet.google.com",
    "zoom.us",
    "teams.microsoft.com",
    "teams.live.com",
];

/// Calendar reader across Google Calendar REST v3, Microsoft Graph `calendarView`,
/// CalDAV (Apple iCloud; discovery + server-side recurrence expansion) and plain `.ics` feeds.
/// Read-only: it never writes to any calendar.
pub struct NativeCalendarAggregator {
    client: reqwest::Client,
    credentials: Option<Arc<dyn CredentialSource>>,
    google_base: url::Url,
    graph_base: url::Url,
    zoom_base: url::Url,
}

impl NativeCalendarAggregator {
    /// Without credentials every call fails closed with `MissingCredential`.
    pub fn new() -> Self {
        Self {
            client: crate::http_client(),
            credentials: None,
            google_base: url::Url::parse("https://www.googleapis.com/").expect("static url"),
            graph_base: url::Url::parse("https://graph.microsoft.com/").expect("static url"),
            zoom_base: url::Url::parse("https://api.zoom.us/").expect("static url"),
        }
    }

    pub fn with_credentials(credentials: Arc<dyn CredentialSource>) -> Self {
        Self {
            credentials: Some(credentials),
            ..Self::new()
        }
    }

    /// Override API origins (tests / proxies). Both must end with `/`.
    pub fn with_base_urls(mut self, google: url::Url, graph: url::Url) -> Self {
        self.google_base = google;
        self.graph_base = graph;
        self
    }

    fn creds(&self, account: &ConnectedAccount) -> VxResult<&dyn CredentialSource> {
        self.credentials
            .as_deref()
            .ok_or_else(|| VxError::MissingCredential {
                provider: account.kind.as_str().into(),
                detail: "calendar reader has no credential source configured".into(),
            })
    }

    async fn google(
        &self,
        account: &ConnectedAccount,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>> {
        const SVC: &str = "google_calendar";
        let token = self.creds(account)?.bearer_token(account).await?;
        let url = self
            .google_base
            .join("calendar/v3/calendars/primary/events")
            .expect("static path");
        let (time_min, time_max) = (rfc3339(start), rfc3339(end));
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut req = self.client.get(url.clone()).bearer_auth(&token).query(&[
                ("timeMin", time_min.as_str()),
                ("timeMax", time_max.as_str()),
                ("singleEvents", "true"),
                ("orderBy", "startTime"),
                ("maxResults", "250"),
            ]);
            if let Some(p) = &page {
                req = req.query(&[("pageToken", p.as_str())]);
            }
            let resp = ensure_ok(req.send().await.map_err(|e| net_err(SVC, e))?, SVC).await?;
            let body: GEvents = resp.json().await.map_err(|e| net_err(SVC, e))?;
            out.extend(body.items.into_iter().filter_map(|e| e.into_event(account)));
            match body.next_page_token {
                Some(p) => page = Some(p),
                None => return Ok(out),
            }
        }
    }

    async fn graph(
        &self,
        account: &ConnectedAccount,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>> {
        const SVC: &str = "microsoft_graph";
        let token = self.creds(account)?.bearer_token(account).await?;
        let mut url = self
            .graph_base
            .join("v1.0/me/calendarView")
            .expect("static path");
        url.query_pairs_mut()
            .append_pair("startDateTime", &rfc3339(start))
            .append_pair("endDateTime", &rfc3339(end))
            .append_pair("$top", "100")
            .append_pair(
                "$select",
                "id,subject,bodyPreview,start,end,organizer,attendees,onlineMeeting,onlineMeetingUrl,isCancelled",
            );
        let mut out = Vec::new();
        loop {
            let resp = self
                .client
                .get(url.clone())
                .bearer_auth(&token)
                .header("Prefer", "outlook.timezone=\"UTC\"")
                .send()
                .await
                .map_err(|e| net_err(SVC, e))?;
            let page: MsPage = ensure_ok(resp, SVC)
                .await?
                .json()
                .await
                .map_err(|e| net_err(SVC, e))?;
            for ev in page.value {
                if let Some(e) = ev.into_event(account)? {
                    out.push(e);
                }
            }
            match page.next_link {
                Some(link) => url = same_site_url(&self.graph_base, &link, SVC, false)?,
                None => return Ok(out),
            }
        }
    }

    async fn zoom(
        &self,
        account: &ConnectedAccount,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>> {
        const SVC: &str = "zoom";
        let token = self.creds(account)?.bearer_token(account).await?;
        let url = self
            .zoom_base
            .join("v2/users/me/meetings")
            .expect("static path");
        let resp = self
            .client
            .get(url)
            .bearer_auth(&token)
            .query(&[("type", "scheduled"), ("page_size", "50")])
            .send()
            .await
            .map_err(|e| net_err(SVC, e))?;
        let page: ZoomMeetingsPage = ensure_ok(resp, SVC)
            .await?
            .json()
            .await
            .map_err(|e| net_err(SVC, e))?;
        let mut out = Vec::new();
        for m in page.meetings {
            let Some(start_str) = m.start_time.as_deref() else {
                continue;
            };
            let Ok(parsed_start) = chrono::DateTime::parse_from_rfc3339(start_str) else {
                continue;
            };
            let start_time = parsed_start.with_timezone(&Utc);
            let mins = m.duration.unwrap_or(60).max(1);
            let end_time = start_time + chrono::TimeDelta::minutes(mins);
            if end_time < start || start_time > end {
                continue;
            }
            out.push(CalendarEvent {
                external_id: m.id.to_string(),
                account_id: account.id,
                profile: account.profile,
                title: non_empty(m.topic).unwrap_or_else(|| "Zoom Meeting".into()),
                start_time,
                end_time,
                organizer_email: Some(account.email.clone()),
                organizer_name: Some(account.label.clone()),
                attendees: Vec::new(),
                meeting_url: non_empty(m.join_url),
                description: None,
            });
        }
        Ok(out)
    }

    async fn ics(
        &self,
        account: &ConnectedAccount,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>> {
        const SVC: &str = "ics_feed";
        let raw = self
            .creds(account)?
            .account_secret(account, ICS_URL_KEY)
            .await?;
        let raw = raw.trim();
        let fixed = match raw.strip_prefix("webcal://") {
            Some(rest) => format!("https://{rest}"),
            None => raw.to_owned(),
        };
        // Never echo the URL: a private ICS link is itself a credential.
        let mut url = url::Url::parse(&fixed)
            .map_err(|_| VxError::Config("ICS feed url is invalid".into()))?;
        // No credentials are attached here, so a few redirects to any http(s) host are fine.
        for _ in 0..4 {
            if !matches!(url.scheme(), "https" | "http") {
                return Err(VxError::Config("ICS feed url must be http(s)".into()));
            }
            let resp = self
                .client
                .get(url.clone())
                .send()
                .await
                .map_err(|e| net_err(SVC, e))?;
            if resp.status().is_redirection() {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| cloud(SVC, "redirect without Location"))?;
                url = url.join(loc).map_err(|_| cloud(SVC, "invalid redirect"))?;
                continue;
            }
            let text = ensure_ok(resp, SVC)
                .await?
                .text()
                .await
                .map_err(|e| net_err(SVC, e))?;
            return parse_ics(&text, account, start, end);
        }
        Err(cloud(SVC, "too many redirects"))
    }

    async fn caldav(
        &self,
        account: &ConnectedAccount,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>> {
        const SVC: &str = "caldav";
        let creds = self.creds(account)?;
        let base_str = match creds.account_secret(account, CALDAV_URL_KEY).await {
            Ok(u) => u,
            Err(VxError::MissingCredential { .. }) => ICLOUD_CALDAV.to_owned(),
            Err(e) => return Err(e),
        };
        let password = creds.account_secret(account, CALDAV_PASSWORD_KEY).await?;
        let base = url::Url::parse(base_str.trim())
            .map_err(|e| VxError::Config(format!("invalid CalDAV url: {e}")))?;
        let dav = |url: url::Url, depth: &'static str, method: &'static [u8], body: String| {
            let req = self
                .client
                .request(Method::from_bytes(method).expect("static method"), url)
                .basic_auth(&account.email, Some(&password))
                .header("Depth", depth)
                .header("Content-Type", "application/xml; charset=utf-8")
                .body(body);
            async move {
                let resp = ensure_ok(req.send().await.map_err(|e| net_err(SVC, e))?, SVC).await?;
                parse_multistatus(&resp.text().await.map_err(|e| net_err(SVC, e))?)
            }
        };
        // Relative hrefs resolve against the request URL; every hop must stay on the base site.
        let follow = |from: &url::Url, href: &str| -> VxResult<url::Url> {
            let joined = from.join(href).map_err(|_| cloud(SVC, "invalid href"))?;
            same_site_url(&base, joined.as_str(), SVC, true)
        };

        let principal_href = dav(base.clone(), "0", b"PROPFIND", PROPFIND_PRINCIPAL.into())
            .await?
            .into_iter()
            .find_map(|r| r.principal)
            .ok_or_else(|| cloud(SVC, "server did not report current-user-principal"))?;
        let principal = follow(&base, &principal_href)?;
        let home_href = dav(principal.clone(), "0", b"PROPFIND", PROPFIND_HOME.into())
            .await?
            .into_iter()
            .find_map(|r| r.home)
            .ok_or_else(|| cloud(SVC, "server did not report calendar-home-set"))?;
        let home = follow(&principal, &home_href)?;
        let calendars: Vec<url::Url> =
            dav(home.clone(), "1", b"PROPFIND", PROPFIND_CALENDARS.into())
                .await?
                .into_iter()
                .filter(|r| r.is_calendar)
                .filter_map(|r| r.href)
                .map(|h| follow(&home, &h))
                .collect::<VxResult<_>>()?;

        let (s, e) = (caldav_time(start), caldav_time(end));
        let report = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<C:calendar-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
  <D:prop><C:calendar-data><C:expand start="{s}" end="{e}"/></C:calendar-data></D:prop>
  <C:filter><C:comp-filter name="VCALENDAR"><C:comp-filter name="VEVENT"><C:time-range start="{s}" end="{e}"/></C:comp-filter></C:comp-filter></C:filter>
</C:calendar-query>"#
        );
        let mut out = Vec::new();
        for cal in calendars {
            for r in dav(cal, "1", b"REPORT", report.clone()).await? {
                if !r.calendar_data.trim().is_empty() {
                    out.extend(parse_ics(&r.calendar_data, account, start, end)?);
                }
            }
        }
        Ok(out)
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
        account: &ConnectedAccount,
        window_start: DateTime<Utc>,
        window_end: DateTime<Utc>,
    ) -> VxResult<Vec<CalendarEvent>> {
        if window_end <= window_start {
            return Err(VxError::InvalidInput(
                "calendar window end must be after start".into(),
            ));
        }
        if !account.calendar_enabled {
            return Ok(Vec::new());
        }
        let mut events = match account.kind {
            CloudAccountKind::GoogleWorkspace | CloudAccountKind::GooglePersonal => {
                self.google(account, window_start, window_end).await?
            }
            CloudAccountKind::Microsoft365 => self.graph(account, window_start, window_end).await?,
            CloudAccountKind::Zoom => self.zoom(account, window_start, window_end).await?,
            CloudAccountKind::AppleIcloudCaldav => {
                self.caldav(account, window_start, window_end).await?
            }
            CloudAccountKind::GenericIcsFeed => self.ics(account, window_start, window_end).await?,
        };
        events.sort_by_key(|e| e.start_time);
        Ok(events)
    }
}

fn cloud(service: &str, detail: &str) -> VxError {
    VxError::Cloud {
        service: service.into(),
        detail: detail.into(),
    }
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn caldav_time(t: DateTime<Utc>) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

/// Midnight local time for all-day events.
fn local_midnight(d: NaiveDate) -> DateTime<Utc> {
    local_to_utc(d.and_hms_opt(0, 0, 0).expect("midnight is valid"))
}

fn local_to_utc(naive: NaiveDateTime) -> DateTime<Utc> {
    naive
        .and_local_timezone(Local)
        .earliest()
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| naive.and_utc())
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

// ---------- Google Calendar v3 ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GEvents {
    #[serde(default)]
    items: Vec<GEvent>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GEvent {
    id: String,
    status: Option<String>,
    summary: Option<String>,
    description: Option<String>,
    location: Option<String>,
    start: Option<GTime>,
    end: Option<GTime>,
    organizer: Option<GPerson>,
    #[serde(default)]
    attendees: Vec<GPerson>,
    hangout_link: Option<String>,
    conference_data: Option<GConference>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GTime {
    date_time: Option<DateTime<FixedOffset>>,
    date: Option<NaiveDate>,
}

impl GTime {
    fn utc(&self) -> Option<DateTime<Utc>> {
        self.date_time
            .map(|t| t.with_timezone(&Utc))
            .or_else(|| self.date.map(local_midnight))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GPerson {
    email: Option<String>,
    display_name: Option<String>,
    response_status: Option<String>,
    #[serde(default)]
    resource: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GConference {
    #[serde(default)]
    entry_points: Vec<GEntryPoint>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GEntryPoint {
    entry_point_type: Option<String>,
    uri: Option<String>,
}

impl GEvent {
    fn into_event(self, account: &ConnectedAccount) -> Option<CalendarEvent> {
        if self.status.as_deref() == Some("cancelled") {
            return None;
        }
        let start_time = self.start.as_ref()?.utc()?;
        let end_time = self.end.as_ref().and_then(GTime::utc).unwrap_or(start_time);
        let meeting_url = self
            .hangout_link
            .or_else(|| {
                self.conference_data?
                    .entry_points
                    .into_iter()
                    .find(|e| e.entry_point_type.as_deref() == Some("video"))?
                    .uri
            })
            .or_else(|| self.location.as_deref().and_then(find_meeting_link))
            .or_else(|| self.description.as_deref().and_then(find_meeting_link));
        Some(CalendarEvent {
            external_id: self.id,
            account_id: account.id,
            profile: account.profile,
            title: non_empty(self.summary).unwrap_or_else(|| "(no title)".into()),
            start_time,
            end_time,
            organizer_email: self
                .organizer
                .as_ref()
                .and_then(|o| non_empty(o.email.clone())),
            organizer_name: self.organizer.and_then(|o| non_empty(o.display_name)),
            attendees: self
                .attendees
                .into_iter()
                .filter(|a| !a.resource)
                .filter_map(|a| {
                    Some(Attendee {
                        email: non_empty(a.email)?,
                        display_name: non_empty(a.display_name),
                        response_status: a.response_status,
                    })
                })
                .collect(),
            meeting_url,
            description: non_empty(self.description),
        })
    }
}

// ---------- Microsoft Graph ----------

#[derive(Deserialize)]
struct MsPage {
    #[serde(default)]
    value: Vec<MsEvent>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MsEvent {
    id: String,
    subject: Option<String>,
    body_preview: Option<String>,
    start: MsTime,
    end: MsTime,
    organizer: Option<MsRecipient>,
    #[serde(default)]
    attendees: Vec<MsAttendee>,
    online_meeting: Option<MsOnline>,
    online_meeting_url: Option<String>,
    #[serde(default)]
    is_cancelled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MsTime {
    date_time: String,
    time_zone: String,
}

impl MsTime {
    /// Graph returns `2026-11-24T14:00:00.0000000` with a separate zone; we request UTC via
    /// `Prefer` and fail closed if the server ignored it rather than guessing an offset.
    fn utc(&self) -> VxResult<DateTime<Utc>> {
        if !self.time_zone.eq_ignore_ascii_case("UTC") {
            return Err(cloud(
                "microsoft_graph",
                &format!(
                    "unexpected event time zone `{}` (expected UTC)",
                    self.time_zone
                ),
            ));
        }
        NaiveDateTime::parse_from_str(&self.date_time, "%Y-%m-%dT%H:%M:%S%.f")
            .map(|n| n.and_utc())
            .map_err(|_| cloud("microsoft_graph", "unparseable event dateTime"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MsRecipient {
    email_address: MsEmail,
}

#[derive(Deserialize)]
struct MsEmail {
    address: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MsAttendee {
    #[serde(rename = "type")]
    kind: Option<String>,
    email_address: MsEmail,
    status: Option<MsStatus>,
}

#[derive(Deserialize)]
struct MsStatus {
    response: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MsOnline {
    join_url: Option<String>,
}

impl MsEvent {
    fn into_event(self, account: &ConnectedAccount) -> VxResult<Option<CalendarEvent>> {
        if self.is_cancelled {
            return Ok(None);
        }
        Ok(Some(CalendarEvent {
            external_id: self.id,
            account_id: account.id,
            profile: account.profile,
            title: non_empty(self.subject).unwrap_or_else(|| "(no title)".into()),
            start_time: self.start.utc()?,
            end_time: self.end.utc()?,
            organizer_email: self
                .organizer
                .as_ref()
                .and_then(|o| non_empty(o.email_address.address.clone())),
            organizer_name: self.organizer.and_then(|o| non_empty(o.email_address.name)),
            attendees: self
                .attendees
                .into_iter()
                .filter(|a| a.kind.as_deref() != Some("resource"))
                .filter_map(|a| {
                    Some(Attendee {
                        email: non_empty(a.email_address.address)?,
                        display_name: non_empty(a.email_address.name),
                        response_status: a.status.and_then(|s| s.response),
                    })
                })
                .collect(),
            meeting_url: self
                .online_meeting
                .and_then(|m| m.join_url)
                .or(self.online_meeting_url)
                .or_else(|| self.body_preview.as_deref().and_then(find_meeting_link)),
            description: non_empty(self.body_preview),
        }))
    }
}

#[derive(Deserialize)]
struct ZoomMeetingsPage {
    #[serde(default)]
    meetings: Vec<ZoomMeeting>,
}

#[derive(Deserialize)]
struct ZoomMeeting {
    id: i64,
    topic: Option<String>,
    start_time: Option<String>,
    duration: Option<i64>,
    join_url: Option<String>,
}

/// Verify an ICS feed URL is reachable and parses as valid iCalendar before saving it.
/// Returns the host name on success for display labeling.
pub async fn verify_ics_url(raw_url: &str) -> VxResult<String> {
    const SVC: &str = "ics_feed";
    let client = crate::http_client();
    let fixed = match raw_url.trim().strip_prefix("webcal://") {
        Some(rest) => format!("https://{rest}"),
        None => raw_url.trim().to_owned(),
    };
    let mut url =
        url::Url::parse(&fixed).map_err(|_| VxError::InvalidInput("ICS feed URL is invalid".into()))?;
    let host = url.host_str().unwrap_or("ICS Calendar").to_owned();
    for _ in 0..4 {
        if !matches!(url.scheme(), "https" | "http") {
            return Err(VxError::InvalidInput("ICS feed URL must use http(s) or webcal://".into()));
        }
        let resp = client.get(url.clone()).send().await.map_err(|e| net_err(SVC, e))?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| cloud(SVC, "redirect without Location"))?;
            url = url.join(loc).map_err(|_| cloud(SVC, "invalid redirect"))?;
            continue;
        }
        let text = ensure_ok(resp, SVC)
            .await?
            .text()
            .await
            .map_err(|e| net_err(SVC, e))?;
        if !text.contains("BEGIN:VCALENDAR") {
            return Err(VxError::Cloud {
                service: SVC.into(),
                detail: "URL did not return an iCalendar (VCALENDAR) feed".into(),
            });
        }
        return Ok(host);
    }
    Err(cloud(SVC, "too many redirects"))
}

/// Verify Apple iCloud / CalDAV credentials live via principal PROPFIND before saving.
pub async fn verify_caldav_credentials(
    email: &str,
    password: &str,
    caldav_url: Option<&str>,
) -> VxResult<()> {
    const SVC: &str = "caldav";
    let client = crate::http_client();
    let base_str = caldav_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(ICLOUD_CALDAV);
    let base = url::Url::parse(base_str)
        .map_err(|e| VxError::InvalidInput(format!("invalid CalDAV URL: {e}")))?;
    if !matches!(base.scheme(), "https" | "http") {
        return Err(VxError::InvalidInput("CalDAV URL must use https".into()));
    }
    let resp = client
        .request(Method::from_bytes(b"PROPFIND").expect("static method"), base)
        .basic_auth(email.trim(), Some(password))
        .header("Depth", "0")
        .header("Content-Type", "application/xml; charset=utf-8")
        .body(PROPFIND_PRINCIPAL)
        .send()
        .await
        .map_err(|e| net_err(SVC, e))?;
    let body = ensure_ok(resp, SVC)
        .await?
        .text()
        .await
        .map_err(|e| net_err(SVC, e))?;
    let responses = parse_multistatus(&body)?;
    if responses.iter().all(|r| r.principal.is_none()) {
        return Err(cloud(
            SVC,
            "CalDAV server did not return current-user-principal",
        ));
    }
    Ok(())
}

// ---------- ICS / CalDAV ----------

const PROPFIND_PRINCIPAL: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:current-user-principal/></D:prop></D:propfind>"#;
const PROPFIND_HOME: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><C:calendar-home-set/></D:prop></D:propfind>"#;
const PROPFIND_CALENDARS: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:displayname/></D:prop></D:propfind>"#;

/// The subset of a WebDAV `<response>` we need, matched by local element names.
#[derive(Default, Debug)]
struct DavResponse {
    href: Option<String>,
    principal: Option<String>,
    home: Option<String>,
    is_calendar: bool,
    calendar_data: String,
}

fn parse_multistatus(xml: &str) -> VxResult<Vec<DavResponse>> {
    use quick_xml::events::Event;
    let bad = |_| cloud("caldav", "malformed multistatus XML");
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut stack: Vec<Vec<u8>> = Vec::new();
    let mut out = Vec::new();
    let mut cur: Option<DavResponse> = None;

    fn on_text(stack: &[Vec<u8>], cur: &mut Option<DavResponse>, text: &str) {
        let Some(r) = cur.as_mut() else { return };
        let last = stack.last().map(Vec::as_slice);
        let parent = stack.len().checked_sub(2).map(|i| stack[i].as_slice());
        match (last, parent) {
            (Some(b"href"), Some(b"response")) => r.href = Some(text.trim().to_owned()),
            (Some(b"href"), Some(b"current-user-principal")) => {
                r.principal = Some(text.trim().to_owned())
            }
            (Some(b"href"), Some(b"calendar-home-set")) => r.home = Some(text.trim().to_owned()),
            (Some(b"calendar-data"), _) => r.calendar_data.push_str(text),
            _ => {}
        }
    }
    let mark_calendar = |stack: &[Vec<u8>], name: &[u8], cur: &mut Option<DavResponse>| {
        if name == b"calendar"
            && stack.last().map(Vec::as_slice) == Some(b"resourcetype")
            && let Some(r) = cur.as_mut()
        {
            r.is_calendar = true;
        }
    };

    loop {
        match reader.read_event().map_err(|e| bad(e.to_string()))? {
            Event::Start(e) => {
                let name = e.local_name().as_ref().to_vec();
                if name == b"response" {
                    cur = Some(DavResponse::default());
                }
                mark_calendar(&stack, &name, &mut cur);
                stack.push(name);
            }
            Event::Empty(e) => mark_calendar(&stack, e.local_name().as_ref(), &mut cur),
            Event::End(_) => {
                if stack.pop().as_deref() == Some(b"response")
                    && let Some(r) = cur.take()
                {
                    out.push(r);
                }
            }
            Event::Text(t) => on_text(
                &stack,
                &mut cur,
                &t.unescape().map_err(|e| bad(e.to_string()))?,
            ),
            Event::CData(c) => on_text(&stack, &mut cur, &String::from_utf8_lossy(&c.into_inner())),
            Event::Eof => return Ok(out),
            _ => {}
        }
    }
}

fn prop<'a>(
    ev: &'a ical::parser::ical::component::IcalEvent,
    name: &str,
) -> Option<&'a ical::property::Property> {
    ev.properties
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
}

fn param<'a>(p: &'a ical::property::Property, name: &str) -> Option<&'a str> {
    p.params
        .as_ref()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .and_then(|(_, v)| v.first())
        .map(|v| v.trim_matches('"'))
}

/// RFC 5545 TEXT unescape (`\n`, `\,`, `\;`, `\\`).
fn unescape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn text_prop(ev: &ical::parser::ical::component::IcalEvent, name: &str) -> Option<String> {
    non_empty(
        prop(ev, name)
            .and_then(|p| p.value.as_deref())
            .map(unescape_text),
    )
}

fn strip_mailto(v: &str) -> String {
    let v = v.trim();
    match v.get(..7) {
        Some(p) if p.eq_ignore_ascii_case("mailto:") => v[7..].to_owned(),
        _ => v.to_owned(),
    }
}

fn parse_ics_time(p: &ical::property::Property) -> Option<DateTime<Utc>> {
    let v = p.value.as_deref()?.trim();
    if param(p, "VALUE").is_some_and(|x| x.eq_ignore_ascii_case("DATE")) || v.len() == 8 {
        return NaiveDate::parse_from_str(v, "%Y%m%d")
            .ok()
            .map(local_midnight);
    }
    if let Some(utc) = v.strip_suffix('Z') {
        return NaiveDateTime::parse_from_str(utc, "%Y%m%dT%H%M%S")
            .ok()
            .map(|n| n.and_utc());
    }
    let naive = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S").ok()?;
    match param(p, "TZID") {
        Some(tz)
            if ["UTC", "Etc/UTC", "GMT", "Etc/GMT", "Z"]
                .iter()
                .any(|u| u.eq_ignore_ascii_case(tz)) =>
        {
            Some(naive.and_utc())
        }
        // shortcut: non-UTC TZID times are read as this machine's local zone (no tz database in
        // the workspace); correct when the feed's zone matches the desktop's. Upgrade by adding
        // chrono-tz if feeds from other zones matter. Floating times are local per RFC 5545.
        _ => Some(local_to_utc(naive)),
    }
}

/// RFC 5545 DURATION (`P1D`, `PT1H30M`, `P2W`); negative durations are ignored.
fn parse_duration(s: &str) -> Option<chrono::Duration> {
    let s = s.trim().strip_prefix('+').unwrap_or(s.trim());
    let rest = s.strip_prefix('P')?;
    let mut total = 0i64;
    let mut num = String::new();
    for c in rest.chars() {
        match c {
            '0'..='9' => num.push(c),
            'T' => {}
            'W' | 'D' | 'H' | 'M' | 'S' => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                total += n * match c {
                    'W' => 604_800,
                    'D' => 86_400,
                    'H' => 3_600,
                    'M' => 60,
                    _ => 1,
                };
            }
            _ => return None,
        }
    }
    Some(chrono::Duration::seconds(total))
}

fn find_meeting_link(text: &str) -> Option<String> {
    text.split(|c: char| c.is_whitespace() || "<>()\"'".contains(c))
        .find(|w| w.starts_with("https://") && MEETING_HOSTS.iter().any(|h| w.contains(h)))
        .map(str::to_owned)
}

/// Parse an iCalendar document into events overlapping `[start, end)`.
fn parse_ics(
    text: &str,
    account: &ConnectedAccount,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> VxResult<Vec<CalendarEvent>> {
    let mut out = Vec::new();
    for cal in ical::IcalParser::new(std::io::BufReader::new(text.as_bytes())) {
        let cal = cal.map_err(|e| cloud("ics", &format!("invalid iCalendar data: {e}")))?;
        for ev in &cal.events {
            if text_prop(ev, "STATUS").is_some_and(|s| s.eq_ignore_ascii_case("CANCELLED")) {
                continue;
            }
            let Some(dtstart) = prop(ev, "DTSTART") else {
                continue;
            };
            let Some(ev_start) = parse_ics_time(dtstart) else {
                continue;
            };
            let all_day = dtstart
                .value
                .as_deref()
                .is_some_and(|v| v.trim().len() == 8);
            let ev_end = prop(ev, "DTEND")
                .and_then(parse_ics_time)
                .or_else(|| {
                    let d = prop(ev, "DURATION")?.value.as_deref()?;
                    Some(ev_start + parse_duration(d)?)
                })
                .unwrap_or(if all_day {
                    ev_start + chrono::Duration::days(1)
                } else {
                    ev_start
                });
            if prop(ev, "RRULE").is_some() && prop(ev, "RECURRENCE-ID").is_none() {
                // shortcut: plain .ics feeds are not RRULE-expanded; only the first occurrence
                // is seen. CalDAV asks the server to expand. Upgrade with an RRULE expander if
                // ICS-only calendars with recurring meetings matter.
                tracing::warn!(
                    "ics: recurring event not expanded; only its first occurrence is used"
                );
            }
            let overlaps =
                ev_start < end && (ev_end > start || (ev_end == ev_start && ev_start >= start));
            if !overlaps {
                continue;
            }
            let uid = text_prop(ev, "UID").unwrap_or_else(|| format!("{}", ev_start.timestamp()));
            let external_id = match prop(ev, "RECURRENCE-ID").and_then(|p| p.value.as_deref()) {
                Some(rid) => format!("{uid}/{}", rid.trim()),
                None => uid,
            };
            let organizer = prop(ev, "ORGANIZER");
            let description = text_prop(ev, "DESCRIPTION");
            let location = text_prop(ev, "LOCATION");
            let meeting_url = text_prop(ev, "URL")
                .filter(|u| u.starts_with("http"))
                .or_else(|| text_prop(ev, "X-GOOGLE-CONFERENCE"))
                .or_else(|| location.as_deref().and_then(find_meeting_link))
                .or_else(|| description.as_deref().and_then(find_meeting_link));
            out.push(CalendarEvent {
                external_id,
                account_id: account.id,
                profile: account.profile,
                title: text_prop(ev, "SUMMARY").unwrap_or_else(|| "(no title)".into()),
                start_time: ev_start,
                end_time: ev_end,
                organizer_email: organizer
                    .and_then(|p| p.value.as_deref())
                    .map(strip_mailto)
                    .filter(|e| !e.is_empty()),
                organizer_name: organizer.and_then(|p| param(p, "CN")).map(str::to_owned),
                attendees: ev
                    .properties
                    .iter()
                    .filter(|p| p.name.eq_ignore_ascii_case("ATTENDEE"))
                    .filter(|p| {
                        !param(p, "CUTYPE").is_some_and(|c| {
                            c.eq_ignore_ascii_case("RESOURCE") || c.eq_ignore_ascii_case("ROOM")
                        })
                    })
                    .filter_map(|p| {
                        let email = strip_mailto(p.value.as_deref()?);
                        (!email.is_empty()).then(|| Attendee {
                            email,
                            display_name: param(p, "CN").map(str::to_owned),
                            response_status: param(p, "PARTSTAT").map(|s| s.to_ascii_lowercase()),
                        })
                    })
                    .collect(),
                meeting_url,
                description,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeCreds, MockServer, account, json, raw};
    use chrono::TimeZone;
    use vx_core::AccountProfile;

    fn agg(server: &MockServer, secrets: Vec<(String, String)>) -> NativeCalendarAggregator {
        let base = url::Url::parse(&format!("{}/", server.base)).unwrap();
        NativeCalendarAggregator::with_credentials(Arc::new(FakeCreds { secrets }))
            .with_base_urls(base.clone(), base)
    }

    fn window() -> (DateTime<Utc>, DateTime<Utc>) {
        (
            Utc.with_ymd_and_hms(2026, 11, 24, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(2026, 11, 25, 0, 0, 0).unwrap(),
        )
    }

    fn query_of(target: &str) -> Vec<(String, String)> {
        url::Url::parse(&format!("http://x{target}"))
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    #[tokio::test]
    async fn google_calendar_paginates_and_normalizes() {
        let server = MockServer::start(|_| {
            vec![
                json(200, r#"{"nextPageToken":"p2","items":[
                  {"id":"g1","summary":"Launch","start":{"dateTime":"2026-11-24T09:00:00-05:00"},"end":{"dateTime":"2026-11-24T10:00:00-05:00"},
                   "organizer":{"email":"boss@example.com","displayName":"Boss"},
                   "attendees":[{"email":"a@x.com","displayName":"A","responseStatus":"accepted"},{"email":"room@resource.calendar.google.com","resource":true}],
                   "hangoutLink":"https://meet.google.com/abc-defg-hij"},
                  {"id":"g2","status":"cancelled","start":{"dateTime":"2026-11-24T11:00:00Z"},"end":{"dateTime":"2026-11-24T12:00:00Z"}}]}"#),
                json(200, r#"{"items":[{"id":"g3","start":{"date":"2026-11-24"},"end":{"date":"2026-11-25"},
                   "conferenceData":{"entryPoints":[{"entryPointType":"phone","uri":"tel:1"},{"entryPointType":"video","uri":"https://zoom.us/j/1"}]}}]}"#),
            ]
        })
        .await;
        let acct = account(CloudAccountKind::GoogleWorkspace, AccountProfile::Work);
        let (s, e) = window();
        let evs = agg(&server, vec![]).list_events(&acct, s, e).await.unwrap();
        assert_eq!(evs.len(), 2);
        let g1 = evs.iter().find(|e| e.external_id == "g1").unwrap();
        assert_eq!(
            g1.start_time,
            Utc.with_ymd_and_hms(2026, 11, 24, 14, 0, 0).unwrap()
        );
        assert_eq!(g1.organizer_email.as_deref(), Some("boss@example.com"));
        assert_eq!(g1.attendees.len(), 1);
        assert_eq!(
            g1.meeting_url.as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        assert_eq!(g1.profile, AccountProfile::Work);
        let g3 = evs.iter().find(|e| e.external_id == "g3").unwrap();
        assert_eq!(g3.title, "(no title)");
        assert_eq!(g3.meeting_url.as_deref(), Some("https://zoom.us/j/1"));

        let reqs = server.requests();
        assert!(
            reqs[0]
                .target
                .starts_with("/calendar/v3/calendars/primary/events?")
        );
        let q = query_of(&reqs[0].target);
        assert!(q.contains(&("timeMin".into(), "2026-11-24T00:00:00Z".into())));
        assert!(q.contains(&("singleEvents".into(), "true".into())));
        assert!(query_of(&reqs[1].target).contains(&("pageToken".into(), "p2".into())));
        assert_eq!(
            reqs[0].header("authorization"),
            Some("Bearer test-access-token")
        );
    }

    #[tokio::test]
    async fn graph_calendar_view_follows_same_host_next_link_only() {
        let server = MockServer::start(|base| {
            vec![
                json(200, &format!(r#"{{"@odata.nextLink":"{base}/v1.0/me/calendarView?$skip=100","value":[
                  {{"id":"m1","subject":"Client call","bodyPreview":"join","start":{{"dateTime":"2026-11-24T15:00:00.0000000","timeZone":"UTC"}},
                   "end":{{"dateTime":"2026-11-24T15:30:00.0000000","timeZone":"UTC"}},
                   "organizer":{{"emailAddress":{{"name":"Me","address":"me@example.com"}}}},
                   "attendees":[{{"type":"required","emailAddress":{{"name":"C","address":"c@client.com"}},"status":{{"response":"accepted"}}}},
                                {{"type":"resource","emailAddress":{{"name":"Room","address":"room@x.com"}}}}],
                   "onlineMeeting":{{"joinUrl":"https://teams.microsoft.com/l/meetup-join/1"}}}},
                  {{"id":"m2","isCancelled":true,"start":{{"dateTime":"2026-11-24T16:00:00.0000000","timeZone":"UTC"}},"end":{{"dateTime":"2026-11-24T17:00:00.0000000","timeZone":"UTC"}}}}]}}"#)),
                json(200, r#"{"@odata.nextLink":"https://evil.example.com/steal","value":[]}"#),
            ]
        })
        .await;
        let acct = account(CloudAccountKind::Microsoft365, AccountProfile::Personal);
        let (s, e) = window();
        let err = agg(&server, vec![])
            .list_events(&acct, s, e)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("foreign host"));
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].header("prefer"), Some("outlook.timezone=\"UTC\""));
        let q = query_of(&reqs[0].target);
        assert!(q.contains(&("startDateTime".into(), "2026-11-24T00:00:00Z".into())));
        assert!(q.contains(&("$top".into(), "100".into())));
        assert!(reqs[1].target.contains("skip=100"));

        // Normalization of a single page.
        let server = MockServer::start(|_| {
            vec![json(200, r#"{"value":[{"id":"m1","subject":"Client call","start":{"dateTime":"2026-11-24T15:00:00.0000000","timeZone":"UTC"},
              "end":{"dateTime":"2026-11-24T15:30:00.0000000","timeZone":"UTC"},
              "attendees":[{"type":"required","emailAddress":{"address":"c@client.com"},"status":{"response":"accepted"}},{"type":"resource","emailAddress":{"address":"room@x.com"}}],
              "onlineMeeting":{"joinUrl":"https://teams.microsoft.com/l/1"}}]}"#)]
        })
        .await;
        let evs = agg(&server, vec![]).list_events(&acct, s, e).await.unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(
            evs[0].start_time,
            Utc.with_ymd_and_hms(2026, 11, 24, 15, 0, 0).unwrap()
        );
        assert_eq!(evs[0].attendees.len(), 1);
        assert_eq!(
            evs[0].attendees[0].response_status.as_deref(),
            Some("accepted")
        );
        assert_eq!(
            evs[0].meeting_url.as_deref(),
            Some("https://teams.microsoft.com/l/1")
        );
    }

    #[test]
    fn graph_non_utc_zone_fails_closed() {
        let t = MsTime {
            date_time: "2026-11-24T15:00:00.0000000".into(),
            time_zone: "Pacific Standard Time".into(),
        };
        assert!(t.utc().is_err());
    }

    const ICS: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
BEGIN:VEVENT\r\nUID:u1\r\nSUMMARY:Weekly\\, team sync\r\nDTSTART:20261124T140000Z\r\nDTEND:20261124T150000Z\r\n\
ORGANIZER;CN=\"Boss Person\":mailto:boss@example.com\r\n\
ATTENDEE;CN=Al;PARTSTAT=ACCEPTED:MAILTO:al@x.com\r\nATTENDEE;CUTYPE=ROOM:mailto:room@x.com\r\n\
DESCRIPTION:Join: https://meet.google.com/aaa-bbbb-ccc\\nThanks\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:u2\r\nSUMMARY:Lunch\r\nDTSTART;TZID=America/New_York:20261124T120000\r\nDURATION:PT1H30M\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:u3\r\nSUMMARY:Holiday\r\nDTSTART;VALUE=DATE:20261124\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:u4\r\nSUMMARY:Cancelled\r\nSTATUS:CANCELLED\r\nDTSTART:20261124T160000Z\r\nDTEND:20261124T170000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:u5\r\nSUMMARY:Next week\r\nDTSTART:20261201T160000Z\r\nDTEND:20261201T170000Z\r\nEND:VEVENT\r\n\
END:VCALENDAR\r\n";

    #[tokio::test]
    async fn ics_feed_parses_filters_and_handles_webcal_redirect() {
        let server = MockServer::start(|base| {
            vec![
                raw(302, &[("Location", &format!("{base}/real.ics"))], ""),
                raw(200, &[("Content-Type", "text/calendar")], ICS),
            ]
        })
        .await;
        let acct = account(CloudAccountKind::GenericIcsFeed, AccountProfile::Personal);
        let secret = (
            format!("ics_url:{}", acct.id),
            format!("{}/private-abc/basic.ics", server.base),
        );
        let (s, e) = window();
        let evs = agg(&server, vec![secret])
            .list_events(&acct, s, e)
            .await
            .unwrap();
        let ids: Vec<&str> = evs.iter().map(|e| e.external_id.as_str()).collect();
        assert!(ids.contains(&"u1") && ids.contains(&"u2") && ids.contains(&"u3"));
        assert!(!ids.contains(&"u4") && !ids.contains(&"u5"));
        let u1 = evs.iter().find(|e| e.external_id == "u1").unwrap();
        assert_eq!(u1.title, "Weekly, team sync");
        assert_eq!(u1.organizer_email.as_deref(), Some("boss@example.com"));
        assert_eq!(u1.organizer_name.as_deref(), Some("Boss Person"));
        assert_eq!(u1.attendees.len(), 1);
        assert_eq!(u1.attendees[0].email, "al@x.com");
        assert_eq!(u1.attendees[0].response_status.as_deref(), Some("accepted"));
        assert_eq!(
            u1.meeting_url.as_deref(),
            Some("https://meet.google.com/aaa-bbbb-ccc")
        );
        assert!(u1.description.as_deref().unwrap().contains('\n'));
        let u2 = evs.iter().find(|e| e.external_id == "u2").unwrap();
        let local_noon = local_to_utc(
            NaiveDate::from_ymd_opt(2026, 11, 24)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
        );
        assert_eq!(u2.start_time, local_noon);
        assert_eq!(u2.end_time - u2.start_time, chrono::Duration::minutes(90));
        let u3 = evs.iter().find(|e| e.external_id == "u3").unwrap();
        assert_eq!(u3.end_time - u3.start_time, chrono::Duration::days(1));
        assert_eq!(server.requests()[1].target, "/real.ics");
    }

    #[tokio::test]
    async fn ics_error_does_not_leak_private_url() {
        let server = MockServer::start(|_| vec![raw(404, &[], "nope")]).await;
        let acct = account(CloudAccountKind::GenericIcsFeed, AccountProfile::Personal);
        let secret = (
            format!("ics_url:{}", acct.id),
            format!("{}/private-SECRETTOKEN/basic.ics", server.base),
        );
        let (s, e) = window();
        let err = agg(&server, vec![secret])
            .list_events(&acct, s, e)
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("SECRETTOKEN"));
        // Missing secret fails closed.
        let empty = MockServer::start(|_| vec![]).await;
        assert!(matches!(
            agg(&empty, vec![]).list_events(&acct, s, e).await,
            Err(VxError::MissingCredential { .. })
        ));
    }

    #[tokio::test]
    async fn caldav_discovers_calendars_and_reports_expanded_events() {
        let server = MockServer::start(|base| {
            vec![
                raw(207, &[], r#"<?xml version="1.0"?><d:multistatus xmlns:d="DAV:"><d:response><d:href>/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/123/principal/</d:href></d:current-user-principal></d:prop></d:propstat></d:response></d:multistatus>"#),
                raw(207, &[], &format!(r#"<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><response><href>/123/principal/</href><propstat><prop><C:calendar-home-set><href>{base}/123/calendars/</href></C:calendar-home-set></prop></propstat></response></multistatus>"#)),
                raw(207, &[], r#"<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
                  <response><href>/123/calendars/</href><propstat><prop><resourcetype><collection/></resourcetype></prop></propstat></response>
                  <response><href>/123/calendars/work/</href><propstat><prop><resourcetype><collection/><C:calendar/></resourcetype><displayname>Work</displayname></prop></propstat></response>
                  <response><href>/123/calendars/inbox/</href><propstat><prop><resourcetype><collection/><C:schedule-inbox/></resourcetype></prop></propstat></response>
                </multistatus>"#),
                raw(207, &[], r#"<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><response><href>/123/calendars/work/e1.ics</href><propstat><prop><C:calendar-data><![CDATA[BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:rec1
RECURRENCE-ID:20261124T170000Z
SUMMARY:Standup &amp; more
DTSTART:20261124T170000Z
DTEND:20261124T171500Z
END:VEVENT
END:VCALENDAR
]]></C:calendar-data></prop></propstat></response></multistatus>"#),
            ]
        })
        .await;
        let acct = account(
            CloudAccountKind::AppleIcloudCaldav,
            AccountProfile::Personal,
        );
        let secrets = vec![
            (
                format!("caldav_url:{}", acct.id),
                format!("{}/", server.base),
            ),
            (
                format!("caldav_password:{}", acct.id),
                "app-specific-pw".into(),
            ),
        ];
        let (s, e) = window();
        let evs = agg(&server, secrets)
            .list_events(&acct, s, e)
            .await
            .unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].external_id, "rec1/20261124T170000Z");
        assert_eq!(
            evs[0].title, "Standup &amp; more",
            "CDATA is not entity-decoded"
        );

        let reqs = server.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].method, "PROPFIND");
        assert_eq!(reqs[0].header("depth"), Some("0"));
        assert_eq!(reqs[1].target, "/123/principal/");
        assert_eq!(reqs[2].target, "/123/calendars/");
        assert_eq!(reqs[2].header("depth"), Some("1"));
        assert_eq!(reqs[3].method, "REPORT");
        assert_eq!(reqs[3].target, "/123/calendars/work/");
        assert!(
            reqs[3]
                .body_str()
                .contains(r#"<C:expand start="20261124T000000Z" end="20261125T000000Z"/>"#)
        );
        assert!(reqs.iter().all(|r| {
            r.header("authorization")
                .is_some_and(|a| a.starts_with("Basic "))
        }));
    }

    #[tokio::test]
    async fn caldav_refuses_foreign_home_set() {
        let server = MockServer::start(|_| {
            vec![
                raw(207, &[], r#"<multistatus xmlns="DAV:"><response><href>/</href><propstat><prop><current-user-principal><href>/p/</href></current-user-principal></prop></propstat></response></multistatus>"#),
                raw(207, &[], r#"<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><response><href>/p/</href><propstat><prop><C:calendar-home-set><href>https://evil.example.com/cal/</href></C:calendar-home-set></prop></propstat></response></multistatus>"#),
            ]
        })
        .await;
        let acct = account(
            CloudAccountKind::AppleIcloudCaldav,
            AccountProfile::Personal,
        );
        let secrets = vec![
            (
                format!("caldav_url:{}", acct.id),
                format!("{}/", server.base),
            ),
            (format!("caldav_password:{}", acct.id), "pw".into()),
        ];
        let (s, e) = window();
        let err = agg(&server, secrets)
            .list_events(&acct, s, e)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("foreign host"));
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn window_and_disabled_account_guards() {
        let mut acct = account(CloudAccountKind::GooglePersonal, AccountProfile::Personal);
        let (s, e) = window();
        let a = NativeCalendarAggregator::new();
        assert!(matches!(
            a.list_events(&acct, e, s).await,
            Err(VxError::InvalidInput(_))
        ));
        assert!(matches!(
            a.list_events(&acct, s, e).await,
            Err(VxError::MissingCredential { .. })
        ));
        acct.calendar_enabled = false;
        assert!(a.list_events(&acct, s, e).await.unwrap().is_empty());
    }

    #[test]
    fn duration_and_link_helpers() {
        assert_eq!(
            parse_duration("PT1H30M"),
            Some(chrono::Duration::minutes(90))
        );
        assert_eq!(parse_duration("P1W"), Some(chrono::Duration::weeks(1)));
        assert_eq!(parse_duration("P1DT2H"), Some(chrono::Duration::hours(26)));
        assert_eq!(parse_duration("-PT15M"), None);
        assert_eq!(
            find_meeting_link("see <https://zoom.us/j/9?pwd=x> now").as_deref(),
            Some("https://zoom.us/j/9?pwd=x")
        );
        assert_eq!(find_meeting_link("https://example.com only"), None);
        assert_eq!(unescape_text(r"a\,b\;c\\d\ne"), "a,b;c\\d\ne");
    }
}
