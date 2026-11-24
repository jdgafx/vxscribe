//! Native cloud integrations with zero external CLI dependencies (`rclone` / `gws` never used):
//! - OAuth 2.0 + PKCE localhost callback (Google Workspace/Personal + Microsoft 365/Outlook).
//! - Google Drive REST API v3 publisher (smart per-meeting folder, `01..04` files, `INDEX.md`, `_Inbox` poller).
//! - Unified calendar & invite sync (Google Calendar + Gmail, Microsoft Graph Calendar + Mail, Apple iCloud CalDAV, generic ICS feeds).
//! - Deterministic per-meeting account routing (Work PME vs Personal + 1-click override).

pub mod calendar;
pub mod google_drive;
pub mod oauth;
pub mod router;

pub use calendar::NativeCalendarAggregator;
pub use google_drive::NativeGoogleDrivePublisher;
pub use oauth::{OAuthPkceChallenge, OAuthPkceFlow, OAuthProviderConfig};
pub use router::{AccountRouter, RouteDecision};
