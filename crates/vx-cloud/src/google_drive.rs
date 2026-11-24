use std::path::Path;

use async_trait::async_trait;
use vx_core::{
    ConnectedAccount, DriveInboxFile, DrivePublisher, PublishBundle, PublishedMeetingLinks,
    VxError, VxResult,
};

/// Native Google Drive REST API v3 publisher & `_Inbox` poller.
///
/// Worker 3 owns:
/// - Idempotent root folder (`VXScribe` / configured root) and per-meeting smart folder creation.
/// - Resumable/multipart uploads for:
///   - `01_Summary_and_Notes.md`
///   - `02_Transcript.md`
///   - `03_Transcript.json`
///   - `04_Recording.<ext>`
/// - Upserting root `INDEX.md` with chronological meeting links.
/// - Polling `_Inbox` folder and streaming new files for automated ingestion.
pub struct NativeGoogleDrivePublisher {
    _client: reqwest::Client,
}

impl NativeGoogleDrivePublisher {
    pub fn new() -> Self {
        Self {
            _client: reqwest::Client::new(),
        }
    }
}

impl Default for NativeGoogleDrivePublisher {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl DrivePublisher for NativeGoogleDrivePublisher {
    async fn publish_meeting(
        &self,
        _account: &ConnectedAccount,
        _bundle: &PublishBundle,
    ) -> VxResult<PublishedMeetingLinks> {
        Err(VxError::NotImplemented {
            subsystem: "vx-cloud",
            feature: "NativeGoogleDrivePublisher::publish_meeting (Worker 3)",
        })
    }

    async fn poll_inbox(&self, _account: &ConnectedAccount) -> VxResult<Vec<DriveInboxFile>> {
        Err(VxError::NotImplemented {
            subsystem: "vx-cloud",
            feature: "NativeGoogleDrivePublisher::poll_inbox (Worker 3)",
        })
    }

    async fn download_inbox_file(
        &self,
        _account: &ConnectedAccount,
        _file_id: &str,
        _dest_path: &Path,
    ) -> VxResult<u64> {
        Err(VxError::NotImplemented {
            subsystem: "vx-cloud",
            feature: "NativeGoogleDrivePublisher::download_inbox_file (Worker 3)",
        })
    }
}
