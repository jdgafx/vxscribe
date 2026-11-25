use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use vx_core::{
    AudioFormat, ConnectedAccount, DriveFolderStatus, DrivePublisher, PublishBundle,
    PublishedMeetingLinks, VxError, VxResult,
};

use crate::{CredentialSource, ensure_ok, net_err, same_site_url};

const SERVICE: &str = "google_drive";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const DEFAULT_ROOT_NAME: &str = "VXScribe";
const INDEX_NAME: &str = "INDEX.md";
const MEETING_ID_PROP: &str = "vxscribe_meeting_id";
const INDEX_HEADER: &str = "# VXScribe Meetings\n\n";
/// Resumable chunk size; must be a multiple of 256 KiB per the Drive API.
const DEFAULT_CHUNK: usize = 8 * 1024 * 1024;

/// Native Google Drive REST API v3 publisher.
///
/// Layout per account: `<root>/<meeting folder>/{01_Summary_and_Notes.md, 02_Transcript.md,
/// 03_Transcript.json, 04_Recording.<ext>}` plus `<root>/INDEX.md`. Under the `drive.file` scope
/// Drive shows VXScribe only what it created, so a fresh account gets its own new root folder.
/// Every step is find-or-create / find-or-update, so a retried publish job never duplicates.
pub struct NativeGoogleDrivePublisher {
    client: reqwest::Client,
    credentials: Option<Arc<dyn CredentialSource>>,
    api_base: url::Url,
    chunk_size: usize,
}

impl NativeGoogleDrivePublisher {
    /// Without credentials every call fails closed with `MissingCredential`.
    pub fn new() -> Self {
        Self {
            client: crate::http_client(),
            credentials: None,
            api_base: url::Url::parse("https://www.googleapis.com/").expect("static url"),
            chunk_size: DEFAULT_CHUNK,
        }
    }

    pub fn with_credentials(credentials: Arc<dyn CredentialSource>) -> Self {
        Self {
            credentials: Some(credentials),
            ..Self::new()
        }
    }

    /// Point at a different API origin (tests / proxies). Must end with `/`.
    pub fn with_api_base(mut self, base: url::Url) -> Self {
        self.api_base = base;
        self
    }

    async fn token(&self, account: &ConnectedAccount) -> VxResult<String> {
        match &self.credentials {
            Some(c) => c.bearer_token(account).await,
            None => Err(VxError::MissingCredential {
                provider: account.kind.as_str().into(),
                detail: "Drive publisher has no credential source configured".into(),
            }),
        }
    }

    fn url(&self, path: &str) -> url::Url {
        self.api_base.join(path).expect("static relative path")
    }

    async fn send_json<T: for<'de> Deserialize<'de>>(
        &self,
        req: reqwest::RequestBuilder,
    ) -> VxResult<T> {
        let resp = ensure_ok(req.send().await.map_err(|e| net_err(SERVICE, e))?, SERVICE).await?;
        resp.json().await.map_err(|e| net_err(SERVICE, e))
    }

    async fn list(&self, token: &str, q: &str) -> VxResult<FileList> {
        let req = self
            .client
            .get(self.url("drive/v3/files"))
            .bearer_auth(token)
            .query(&[
                ("q", q),
                ("fields", "incompleteSearch,files(id,appProperties)"),
                ("supportsAllDrives", "true"),
                ("includeItemsFromAllDrives", "true"),
                ("corpora", "allDrives"),
                ("pageSize", "100"),
            ]);
        let list: FileList = self.send_json(req).await?;
        // A partial result must not be read as "not found" (that would create duplicates).
        if list.incomplete_search {
            return Err(cloud(
                "Drive search returned incomplete results; retry later",
            ));
        }
        Ok(list)
    }

    async fn find_child(
        &self,
        token: &str,
        parent: &str,
        name: &str,
        folder: bool,
    ) -> VxResult<Option<DriveFile>> {
        let op = if folder { "=" } else { "!=" };
        let q = format!(
            "name = '{}' and '{}' in parents and trashed = false and mimeType {op} '{FOLDER_MIME}'",
            q_escape(name),
            parent
        );
        Ok(self.list(token, &q).await?.files.into_iter().next())
    }

    async fn find_child_id(
        &self,
        token: &str,
        parent: &str,
        name: &str,
        folder: bool,
    ) -> VxResult<Option<String>> {
        Ok(self
            .find_child(token, parent, name, folder)
            .await?
            .map(|f| f.id))
    }

    async fn create_folder(
        &self,
        token: &str,
        parent: &str,
        name: &str,
        app_properties: serde_json::Value,
    ) -> VxResult<String> {
        let req = self
            .client
            .post(self.url("drive/v3/files"))
            .bearer_auth(token)
            .query(&[("supportsAllDrives", "true"), ("fields", "id")])
            .json(&json!({"name": name, "mimeType": FOLDER_MIME, "parents": [parent], "appProperties": app_properties}));
        Ok(self.send_json::<FileId>(req).await?.id)
    }

    async fn ensure_folder(&self, token: &str, parent: &str, name: &str) -> VxResult<String> {
        match self.find_child_id(token, parent, name, true).await? {
            Some(id) => Ok(id),
            None => self.create_folder(token, parent, name, json!({})).await,
        }
    }

    /// Find-or-create the meeting folder, tagged with the meeting id so a different meeting that
    /// got the same folder name never overwrites it: it gets a deterministic `[<id8>]` suffix.
    async fn meeting_folder(
        &self,
        token: &str,
        root: &str,
        name: &str,
        meeting_id: uuid::Uuid,
    ) -> VxResult<(String, String)> {
        let id = meeting_id.to_string();
        let candidates = [name.to_owned(), format!("{name} [{}]", &id[..8])];
        for candidate in candidates {
            match self.find_child(token, root, &candidate, true).await? {
                Some(f) if f.app_properties.get(MEETING_ID_PROP) == Some(&id) => {
                    return Ok((f.id, candidate));
                }
                Some(_) => continue,
                None => {
                    let folder = self
                        .create_folder(token, root, &candidate, json!({ MEETING_ID_PROP: id }))
                        .await?;
                    return Ok((folder, candidate));
                }
            }
        }
        Err(cloud("meeting folder name collides with other folders"))
    }

    async fn root_folder(&self, token: &str, account: &ConnectedAccount) -> VxResult<String> {
        if let Some(id) = &account.drive_root_folder_id {
            return checked_id(id).map(str::to_owned);
        }
        let name = account
            .drive_root_folder_name
            .as_deref()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(DEFAULT_ROOT_NAME);
        self.ensure_folder(token, "root", name).await
    }

    /// Create-or-replace a small file in one multipart/related request.
    async fn upload_small(
        &self,
        token: &str,
        parent: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> VxResult<String> {
        let existing = self.find_child_id(token, parent, name, false).await?;
        let (method, path, meta) = match &existing {
            Some(id) => (
                Method::PATCH,
                format!("upload/drive/v3/files/{id}"),
                json!({"name": name}),
            ),
            None => (
                Method::POST,
                "upload/drive/v3/files".to_owned(),
                json!({"name": name, "mimeType": mime, "parents": [parent]}),
            ),
        };
        let boundary = format!("vxscribe-{}", uuid::Uuid::new_v4().simple());
        let mut body = format!(
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{meta}\r\n--{boundary}\r\nContent-Type: {mime}\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let req = self
            .client
            .request(method, self.url(&path))
            .bearer_auth(token)
            .query(&[
                ("uploadType", "multipart"),
                ("supportsAllDrives", "true"),
                ("fields", "id"),
            ])
            .header(
                "Content-Type",
                format!("multipart/related; boundary={boundary}"),
            )
            .body(body);
        Ok(self.send_json::<FileId>(req).await?.id)
    }

    /// Create-or-replace a (potentially large) file with a chunked resumable upload session,
    /// streaming from disk and honouring the server's committed `Range` on each `308`.
    async fn upload_resumable(
        &self,
        token: &str,
        parent: &str,
        name: &str,
        mime: &str,
        path: &Path,
    ) -> VxResult<String> {
        let mut file = tokio::fs::File::open(path).await?;
        let total = file.metadata().await?.len();
        let existing = self.find_child_id(token, parent, name, false).await?;
        let (method, url_path, meta) = match &existing {
            Some(id) => (
                Method::PATCH,
                format!("upload/drive/v3/files/{id}"),
                json!({"name": name}),
            ),
            None => (
                Method::POST,
                "upload/drive/v3/files".to_owned(),
                json!({"name": name, "mimeType": mime, "parents": [parent]}),
            ),
        };
        let init = self
            .client
            .request(method, self.url(&url_path))
            .bearer_auth(token)
            .query(&[
                ("uploadType", "resumable"),
                ("supportsAllDrives", "true"),
                ("fields", "id"),
            ])
            .header("X-Upload-Content-Type", mime)
            .header("X-Upload-Content-Length", total.to_string())
            .json(&meta)
            .send()
            .await
            .map_err(|e| net_err(SERVICE, e))?;
        let init = ensure_ok(init, SERVICE).await?;
        let location = init
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| cloud("resumable session returned no Location"))?;
        let session = same_site_url(&self.api_base, location, SERVICE, false)?;

        let mut offset: u64 = 0;
        let mut stalls = 0;
        let mut buf = vec![0u8; self.chunk_size];
        loop {
            let len = (total - offset).min(self.chunk_size as u64) as usize;
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            file.read_exact(&mut buf[..len]).await?;
            let range = if total == 0 {
                "bytes */0".to_owned()
            } else {
                format!("bytes {offset}-{}/{total}", offset + len as u64 - 1)
            };
            let resp = self
                .client
                .put(session.clone())
                .bearer_auth(token)
                .header("Content-Range", range)
                // Bounds a stalled chunk write (read_timeout only covers the response).
                .timeout(std::time::Duration::from_secs(600))
                .body(buf[..len].to_vec())
                .send()
                .await
                .map_err(|e| net_err(SERVICE, e))?;
            if resp.status().as_u16() == 308 {
                // `Range: bytes=0-N` is what the server has durably committed.
                let next = resp
                    .headers()
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|r| r.rsplit('-').next())
                    .and_then(|n| n.parse::<u64>().ok())
                    .map_or(0, |n| n + 1);
                stalls = if next > offset { 0 } else { stalls + 1 };
                if stalls >= 3 || next > total {
                    return Err(cloud("resumable upload made no progress"));
                }
                offset = next;
                continue;
            }
            let resp = ensure_ok(resp, SERVICE).await?;
            return Ok(resp
                .json::<FileId>()
                .await
                .map_err(|e| net_err(SERVICE, e))?
                .id);
        }
    }

    /// `None` when Drive answers 404: gone, or not visible to this sign-in (`drive.file`).
    async fn folder_meta(&self, token: &str, folder_id: &str) -> VxResult<Option<FolderMeta>> {
        let resp = self
            .client
            .get(self.url(&format!("drive/v3/files/{}", checked_id(folder_id)?)))
            .bearer_auth(token)
            .query(&[
                ("fields", "trashed,parents,capabilities/canTrash"),
                ("supportsAllDrives", "true"),
            ])
            .send()
            .await
            .map_err(|e| net_err(SERVICE, e))?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let resp = ensure_ok(resp, SERVICE).await?;
        Ok(Some(resp.json().await.map_err(|e| net_err(SERVICE, e))?))
    }

    async fn download_text(&self, token: &str, file_id: &str) -> VxResult<String> {
        let resp = self
            .client
            .get(self.url(&format!("drive/v3/files/{}", checked_id(file_id)?)))
            .bearer_auth(token)
            .query(&[("alt", "media"), ("supportsAllDrives", "true")])
            .send()
            .await
            .map_err(|e| net_err(SERVICE, e))?;
        ensure_ok(resp, SERVICE)
            .await?
            .text()
            .await
            .map_err(|e| net_err(SERVICE, e))
    }
}

impl Default for NativeGoogleDrivePublisher {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
struct FileId {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileList {
    #[serde(default)]
    incomplete_search: bool,
    #[serde(default)]
    files: Vec<DriveFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveFile {
    id: String,
    #[serde(default)]
    app_properties: std::collections::HashMap<String, String>,
}

#[derive(Deserialize)]
struct FolderMeta {
    #[serde(default)]
    trashed: bool,
    #[serde(default)]
    parents: Vec<String>,
    #[serde(default)]
    capabilities: FolderCapabilities,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct FolderCapabilities {
    #[serde(default)]
    can_trash: bool,
}

fn cloud(detail: &str) -> VxError {
    VxError::Cloud {
        service: SERVICE.into(),
        detail: detail.into(),
    }
}

/// Escape a value for a single-quoted Drive `q` string literal.
fn q_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

/// Drive IDs are URL-safe base64-ish; reject anything else before it reaches a URL or `q`.
fn checked_id(id: &str) -> VxResult<&str> {
    if !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(id)
    } else {
        Err(VxError::InvalidInput(format!(
            "invalid Drive file id `{id}`"
        )))
    }
}

/// `04_Recording.<ext>`; Ogg/Opus is named `.opus` so players and Drive previews recognise it.
pub fn recording_name(format: AudioFormat) -> String {
    let ext = match format {
        AudioFormat::OggOpus => "opus",
        other => other.extension(),
    };
    format!("04_Recording.{ext}")
}

/// Upsert one `- [name](url)` line into `INDEX.md`, newest (date-prefixed names) first.
fn merge_index(existing: &str, folder_name: &str, folder_url: &str) -> String {
    let mut entries: Vec<String> = existing
        .lines()
        .filter(|l| l.starts_with("- ["))
        .map(str::to_owned)
        .collect();
    if !entries
        .iter()
        .any(|l| l.ends_with(&format!("({folder_url})")))
    {
        let label = folder_name.replace('[', "\\[").replace(']', "\\]");
        entries.push(format!("- [{label}]({folder_url})"));
    }
    entries.sort_by(|a, b| b.cmp(a));
    entries.dedup();
    format!("{INDEX_HEADER}{}\n", entries.join("\n"))
}

/// `INDEX.md` without the line that links `folder_url` (everything else kept as is).
fn remove_index(existing: &str, folder_url: &str) -> String {
    let link = format!("({folder_url})");
    existing
        .lines()
        .filter(|l| !(l.starts_with("- [") && l.ends_with(&link)))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Drop a meeting folder's line from the local `<root>/INDEX.md` (no index: nothing to do).
pub fn remove_local_index_entry(root: &Path, folder_name: &str) -> VxResult<()> {
    let path = root.join(INDEX_NAME);
    let Ok(existing) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let kept = remove_index(
        &existing,
        &format!("./{}/", folder_name.replace(' ', "%20")),
    );
    if kept != existing {
        std::fs::write(&path, kept)?;
    }
    Ok(())
}

/// Write the same per-meeting layout the Drive publisher uploads into a local `root`:
/// `<root>/<folder>/{01_Summary_and_Notes.md, 02_Transcript.md, 03_Transcript.json,
/// 04_Recording.<ext>}` plus `<root>/INDEX.md`. A folder owned by another meeting is never
/// overwritten: the name gets the meeting id appended instead.
pub fn write_local_meeting_folder(
    root: &Path,
    bundle: &PublishBundle,
) -> VxResult<std::path::PathBuf> {
    let base = bundle.folder_name.trim();
    if base.is_empty() || base.contains(['/', '\\']) || base.starts_with('.') {
        return Err(VxError::InvalidInput(format!(
            "unsafe meeting folder name `{base}`"
        )));
    }
    let id = bundle.meeting_id.to_string();
    let owned_by_us = |dir: &Path| {
        std::fs::read_to_string(dir.join(".vxscribe_meeting_id")).is_ok_and(|s| s.trim() == id)
    };
    let mut name = base.to_owned();
    let mut dir = root.join(&name);
    if dir.exists() && !owned_by_us(&dir) {
        name = format!("{base} [{}]", &id[..8]);
        dir = root.join(&name);
        if dir.exists() && !owned_by_us(&dir) {
            return Err(VxError::InvalidInput(format!(
                "local meeting folder {} belongs to another meeting",
                dir.display()
            )));
        }
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(".vxscribe_meeting_id"), &id)?;
    std::fs::write(dir.join("01_Summary_and_Notes.md"), &bundle.summary_md)?;
    std::fs::write(dir.join("02_Transcript.md"), &bundle.transcript_md)?;
    std::fs::write(dir.join("03_Transcript.json"), &bundle.transcript_json)?;
    let recording = dir.join(recording_name(bundle.recording_format));
    let _ = std::fs::remove_file(&recording); // re-run of the same meeting
    if std::fs::hard_link(&bundle.recording_path, &recording).is_err() {
        std::fs::copy(&bundle.recording_path, &recording)?;
    }
    let index_path = root.join(INDEX_NAME);
    let existing = std::fs::read_to_string(&index_path).unwrap_or_default();
    let link = format!("./{}/", name.replace(' ', "%20"));
    std::fs::write(&index_path, merge_index(&existing, &name, &link))?;
    Ok(dir)
}

#[async_trait]
impl DrivePublisher for NativeGoogleDrivePublisher {
    async fn publish_meeting(
        &self,
        account: &ConnectedAccount,
        bundle: &PublishBundle,
    ) -> VxResult<PublishedMeetingLinks> {
        if bundle.account_id != account.id {
            return Err(VxError::InvalidInput(
                "publish bundle targets a different account".into(),
            ));
        }
        if !account.drive_enabled {
            return Err(VxError::InvalidInput(format!(
                "Drive is disabled for account {}",
                account.label
            )));
        }
        let folder_name = bundle.folder_name.trim();
        if folder_name.is_empty() {
            return Err(VxError::InvalidInput("empty meeting folder name".into()));
        }
        // Fail before touching Drive if the recording is missing.
        tokio::fs::metadata(&bundle.recording_path).await?;

        let token = self.token(account).await?;
        let root = self.root_folder(&token, account).await?;
        let (folder_id, folder_name) = self
            .meeting_folder(&token, &root, folder_name, bundle.meeting_id)
            .await?;
        let folder_url = format!("https://drive.google.com/drive/folders/{folder_id}");

        let summary_file_id = self
            .upload_small(
                &token,
                &folder_id,
                "01_Summary_and_Notes.md",
                "text/markdown",
                bundle.summary_md.as_bytes(),
            )
            .await?;
        let transcript_md_file_id = self
            .upload_small(
                &token,
                &folder_id,
                "02_Transcript.md",
                "text/markdown",
                bundle.transcript_md.as_bytes(),
            )
            .await?;
        let transcript_json_file_id = self
            .upload_small(
                &token,
                &folder_id,
                "03_Transcript.json",
                "application/json",
                bundle.transcript_json.as_bytes(),
            )
            .await?;
        let recording_file_id = self
            .upload_resumable(
                &token,
                &folder_id,
                &recording_name(bundle.recording_format),
                bundle.recording_format.mime_type(),
                &bundle.recording_path,
            )
            .await?;

        let existing_index = match self.find_child_id(&token, &root, INDEX_NAME, false).await? {
            Some(id) => self.download_text(&token, &id).await?,
            None => String::new(),
        };
        let index = merge_index(&existing_index, &folder_name, &folder_url);
        let index_file_id = self
            .upload_small(&token, &root, INDEX_NAME, "text/markdown", index.as_bytes())
            .await?;

        Ok(PublishedMeetingLinks {
            account_id: account.id,
            folder_id,
            folder_url,
            summary_file_id,
            transcript_md_file_id,
            transcript_json_file_id,
            recording_file_id,
            index_file_id: Some(index_file_id),
            published_at: Utc::now(),
        })
    }

    async fn meeting_folder_status(
        &self,
        account: &ConnectedAccount,
        folder_id: &str,
    ) -> VxResult<Option<DriveFolderStatus>> {
        let token = self.token(account).await?;
        Ok(self
            .folder_meta(&token, folder_id)
            .await?
            .map(|meta| DriveFolderStatus {
                trashed: meta.trashed,
                can_trash: meta.capabilities.can_trash,
            }))
    }

    async fn trash_meeting_folder(
        &self,
        account: &ConnectedAccount,
        folder_id: &str,
        folder_url: &str,
    ) -> VxResult<()> {
        let token = self.token(account).await?;
        let meta = self
            .folder_meta(&token, folder_id)
            .await?
            .ok_or_else(|| cloud("Drive does not show this folder to VXScribe (HTTP 404)"))?;
        if !meta.trashed {
            if !meta.capabilities.can_trash {
                return Err(cloud("Drive does not let VXScribe trash this folder"));
            }
            let req = self
                .client
                .patch(self.url(&format!("drive/v3/files/{}", checked_id(folder_id)?)))
                .bearer_auth(&token)
                .query(&[("supportsAllDrives", "true"), ("fields", "id")])
                .json(&json!({ "trashed": true }));
            self.send_json::<FileId>(req).await?;
        }
        // The meeting's parent is the root that holds INDEX.md; a missing index needs no edit.
        for parent in meta.parents.iter().take(1) {
            let Some(index_id) = self
                .find_child_id(&token, parent, INDEX_NAME, false)
                .await?
            else {
                continue;
            };
            let existing = self.download_text(&token, &index_id).await?;
            let kept = remove_index(&existing, folder_url);
            if kept != existing {
                self.upload_small(&token, parent, INDEX_NAME, "text/markdown", kept.as_bytes())
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeCreds, MockServer, account, json, raw};
    use vx_core::{AccountProfile, CloudAccountKind};

    fn publisher(server: &MockServer) -> NativeGoogleDrivePublisher {
        let mut p =
            NativeGoogleDrivePublisher::with_credentials(Arc::new(FakeCreds { secrets: vec![] }))
                .with_api_base(url::Url::parse(&format!("{}/", server.base)).unwrap());
        p.chunk_size = 256 * 1024;
        p
    }

    fn query_of(target: &str) -> Vec<(String, String)> {
        url::Url::parse(&format!("http://x{target}"))
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    #[test]
    fn local_index_loses_only_the_deleted_meetings_line() {
        let root = std::env::temp_dir().join(format!("vx-index-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let a = merge_index("", "2026-11-20 Kept", "./2026-11-20%20Kept/");
        let b = merge_index(&a, "2026-11-25 Gone", "./2026-11-25%20Gone/");
        std::fs::write(root.join(INDEX_NAME), &b).unwrap();
        remove_local_index_entry(&root, "2026-11-25 Gone").unwrap();
        assert_eq!(std::fs::read_to_string(root.join(INDEX_NAME)).unwrap(), a);
        remove_local_index_entry(&root, "2026-11-25 Gone").unwrap(); // again: no change
        assert_eq!(std::fs::read_to_string(root.join(INDEX_NAME)).unwrap(), a);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn helpers() {
        assert_eq!(q_escape("Bob's \\ mtg"), "Bob\\'s \\\\ mtg");
        assert!(checked_id("1AbC-_9").is_ok());
        assert!(checked_id("x' or '1'='1").is_err());
        assert!(checked_id("../etc").is_err());
        assert_eq!(recording_name(AudioFormat::OggOpus), "04_Recording.opus");
        assert_eq!(recording_name(AudioFormat::Flac), "04_Recording.flac");

        let a = merge_index("", "2026-11-20_Old", "https://d/1");
        let b = merge_index(&a, "2026-11-24_New", "https://d/2");
        let c = merge_index(&b, "2026-11-24_New", "https://d/2");
        assert_eq!(b, c, "re-publish must not duplicate");
        assert!(c.starts_with(INDEX_HEADER));
        assert!(
            c.find("New").unwrap() < c.find("Old").unwrap(),
            "newest first"
        );
    }

    #[tokio::test]
    async fn trash_moves_the_meeting_folder_to_drives_trash_and_drops_its_index_line() {
        let url = "https://drive.google.com/drive/folders/MEET";
        let server = MockServer::start(|_| {
            vec![
                json(200, r#"{"trashed":false,"parents":["ROOT"],"capabilities":{"canTrash":true}}"#),
                json(200, r#"{"id":"MEET"}"#),                // PATCH trashed
                json(200, r#"{"files":[{"id":"IDX"}]}"#),    // find INDEX.md
                raw(200, &[], "# VXScribe Meetings\n\n- [2026-11-25 Gone](https://drive.google.com/drive/folders/MEET)\n- [2026-11-20 Kept](https://drive.google.com/drive/folders/OLD)\n"),
                json(200, r#"{"files":[{"id":"IDX"}]}"#),    // find INDEX.md (upload_small)
                json(200, r#"{"id":"IDX"}"#),                // update INDEX.md
            ]
        })
        .await;
        let acct = account(CloudAccountKind::GooglePersonal, AccountProfile::Personal);
        publisher(&server)
            .trash_meeting_folder(&acct, "MEET", url)
            .await
            .unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 6);
        assert_eq!(reqs[1].method, "PATCH");
        assert!(reqs[1].target.starts_with("/drive/v3/files/MEET?"));
        assert!(String::from_utf8_lossy(&reqs[1].body).contains(r#""trashed":true"#));
        assert!(
            reqs[1].method != "DELETE",
            "trash, never a permanent delete"
        );
        let index = String::from_utf8_lossy(&reqs[5].body);
        assert!(!index.contains("folders/MEET)"), "{index}");
        assert!(index.contains("2026-11-20 Kept"), "{index}");
    }

    #[tokio::test]
    async fn trash_is_refused_for_a_folder_this_sign_in_cannot_trash_or_see() {
        let server = MockServer::start(|_| {
            vec![
                json(
                    200,
                    r#"{"trashed":false,"parents":["ROOT"],"capabilities":{"canTrash":false}}"#,
                ),
                json(404, r#"{"error":{"code":404}}"#),
                json(404, r#"{"error":{"code":404}}"#),
            ]
        })
        .await;
        let acct = account(CloudAccountKind::GooglePersonal, AccountProfile::Personal);
        let p = publisher(&server);
        let url = "https://drive.google.com/drive/folders/MEET";
        assert!(p.trash_meeting_folder(&acct, "MEET", url).await.is_err());
        assert!(p.trash_meeting_folder(&acct, "MEET", url).await.is_err());
        assert_eq!(p.meeting_folder_status(&acct, "MEET").await.unwrap(), None);
        assert!(
            server.requests().iter().all(|r| r.method == "GET"),
            "nothing changed"
        );
    }

    #[tokio::test]
    async fn publish_creates_folder_uploads_four_files_and_index() {
        let dir = std::env::temp_dir().join(format!("vx-drive-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("rec.ogg");
        let audio: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&rec, &audio).unwrap();

        let server = MockServer::start(|base| {
            let loc = format!("{base}/upload/drive/v3/files?uploadType=resumable&upload_id=abc");
            vec![
                json(200, r#"{"files":[]}"#),                    // find root
                json(200, r#"{"id":"ROOT"}"#),                   // create root
                json(200, r#"{"files":[]}"#),                    // find meeting folder
                json(200, r#"{"id":"MEET"}"#),                   // create meeting folder
                json(200, r#"{"files":[]}"#),                    // find 01
                json(200, r#"{"id":"F01"}"#),                    // upload 01
                json(200, r#"{"files":[{"id":"F02"}]}"#),        // find 02 (exists -> PATCH)
                json(200, r#"{"id":"F02"}"#),                    // update 02
                json(200, r#"{"files":[]}"#),                    // find 03
                json(200, r#"{"id":"F03"}"#),                    // upload 03
                json(200, r#"{"files":[]}"#),                    // find 04
                raw(200, &[("Location", &loc)], ""),             // init resumable
                raw(308, &[("Range", "bytes=0-262143")], ""),    // chunk 1 committed
                json(201, r#"{"id":"F04"}"#),                    // chunk 2 -> done
                json(200, r#"{"files":[{"id":"IDX"}]}"#),        // find INDEX.md
                raw(200, &[], "# VXScribe Meetings\n\n- [2026-01-01_Old](https://drive.google.com/drive/folders/OLD)\n"),
                json(200, r#"{"files":[{"id":"IDX"}]}"#),        // find INDEX.md (upload_small)
                json(200, r#"{"id":"IDX"}"#),                    // update INDEX.md
            ]
        })
        .await;
        let acct = account(CloudAccountKind::GoogleWorkspace, AccountProfile::Work);
        let bundle = PublishBundle {
            meeting_id: uuid::Uuid::new_v4(),
            account_id: acct.id,
            folder_name: "2026-11-24_14-00_Launch's Review".into(),
            summary_md: "# Summary".into(),
            transcript_md: "# Transcript".into(),
            transcript_json: "{}".into(),
            recording_path: rec.clone(),
            recording_format: AudioFormat::OggOpus,
        };
        let links = publisher(&server)
            .publish_meeting(&acct, &bundle)
            .await
            .unwrap();
        assert_eq!(links.folder_id, "MEET");
        assert_eq!(
            links.folder_url,
            "https://drive.google.com/drive/folders/MEET"
        );
        assert_eq!(
            (
                links.summary_file_id.as_str(),
                links.transcript_md_file_id.as_str(),
                links.transcript_json_file_id.as_str(),
                links.recording_file_id.as_str()
            ),
            ("F01", "F02", "F03", "F04")
        );
        assert_eq!(links.index_file_id.as_deref(), Some("IDX"));

        let reqs = server.requests();
        assert_eq!(reqs.len(), 18);
        assert!(
            reqs.iter()
                .all(|r| r.header("authorization") == Some("Bearer test-access-token"))
        );
        // Root lookup is scoped to My Drive root and folders only.
        let q0 = query_of(&reqs[0].target);
        let q = &q0.iter().find(|(k, _)| k == "q").unwrap().1;
        assert!(
            q.contains("name = 'VXScribe'")
                && q.contains("'root' in parents")
                && q.contains("mimeType = '")
        );
        // Meeting folder name is escaped and parented under root.
        let q2 = query_of(&reqs[2].target);
        assert!(q2.iter().any(|(k, v)| k == "q"
            && v.contains("Launch\\'s Review")
            && v.contains("'ROOT' in parents")));
        assert!(reqs[3].body_str().contains("\"parents\":[\"ROOT\"]"));
        assert!(reqs[3].body_str().contains(&bundle.meeting_id.to_string()));
        // Small files: multipart/related, new -> POST with parent, existing -> PATCH by id.
        assert_eq!(reqs[5].method, "POST");
        assert!(
            reqs[5]
                .header("content-type")
                .unwrap()
                .starts_with("multipart/related; boundary=")
        );
        assert!(
            reqs[5].body_str().contains("01_Summary_and_Notes.md")
                && reqs[5].body_str().contains("# Summary")
        );
        assert_eq!(reqs[7].method, "PATCH");
        assert!(reqs[7].target.starts_with("/upload/drive/v3/files/F02?"));
        // Recording: resumable, two chunks, content-range correct, .opus name, bytes intact.
        assert!(reqs[11].body_str().contains("04_Recording.opus"));
        assert_eq!(reqs[11].header("x-upload-content-length"), Some("300000"));
        assert_eq!(reqs[12].method, "PUT");
        assert_eq!(
            reqs[12].header("content-range"),
            Some("bytes 0-262143/300000")
        );
        assert_eq!(
            reqs[13].header("content-range"),
            Some("bytes 262144-299999/300000")
        );
        let mut sent = reqs[12].body.clone();
        sent.extend_from_slice(&reqs[13].body);
        assert_eq!(sent, audio);
        // INDEX keeps the old entry and adds the new one.
        let idx = reqs[17].body_str();
        assert!(idx.contains("folders/OLD") && idx.contains("folders/MEET"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn meeting_folder_name_collision_gets_suffix_and_reuse_matches_tag() {
        let mine = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let server = MockServer::start(|_| {
            vec![
                // Same name, different meeting -> skip; suffixed name absent -> create.
                json(200, &format!(r#"{{"files":[{{"id":"OTHER","appProperties":{{"vxscribe_meeting_id":"{other}"}}}}]}}"#)),
                json(200, r#"{"files":[]}"#),
                json(200, r#"{"id":"MINE"}"#),
                // Retry of the same meeting -> reuse its tagged folder, no create.
                json(200, &format!(r#"{{"files":[{{"id":"MINE0","appProperties":{{"vxscribe_meeting_id":"{mine}"}}}}]}}"#)),
                // Incomplete search fails closed.
                json(200, r#"{"incompleteSearch":true,"files":[]}"#),
            ]
        })
        .await;
        let p = publisher(&server);
        let (id, name) = p
            .meeting_folder("t", "ROOT", "2026-11-24_Sync", mine)
            .await
            .unwrap();
        assert_eq!(id, "MINE");
        assert_eq!(
            name,
            format!("2026-11-24_Sync [{}]", &mine.to_string()[..8])
        );
        let (id, name) = p
            .meeting_folder("t", "ROOT", "2026-11-24_Sync", mine)
            .await
            .unwrap();
        assert_eq!((id.as_str(), name.as_str()), ("MINE0", "2026-11-24_Sync"));
        assert!(p.meeting_folder("t", "ROOT", "x", mine).await.is_err());
        let reqs = server.requests();
        assert_eq!(reqs.len(), 5);
        assert!(reqs[2].body_str().contains(&mine.to_string()));
    }

    #[tokio::test]
    async fn resumable_session_on_foreign_host_is_refused() {
        let dir = std::env::temp_dir().join(format!("vx-drive-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("rec.flac");
        std::fs::write(&rec, b"abc").unwrap();
        let server = MockServer::start(|_| {
            vec![
                json(200, r#"{"files":[]}"#),
                raw(200, &[("Location", "https://evil.example.com/upload")], ""),
            ]
        })
        .await;
        let err = publisher(&server)
            .upload_resumable("tok", "P", "04_Recording.flac", "audio/flac", &rec)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("foreign host"));
        assert_eq!(server.requests().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn publish_fails_closed_on_bad_input() {
        let acct = account(CloudAccountKind::GooglePersonal, AccountProfile::Personal);
        let mut bundle = PublishBundle {
            meeting_id: uuid::Uuid::new_v4(),
            account_id: uuid::Uuid::new_v4(),
            folder_name: "x".into(),
            summary_md: String::new(),
            transcript_md: String::new(),
            transcript_json: String::new(),
            recording_path: "/nonexistent/rec.flac".into(),
            recording_format: AudioFormat::Flac,
        };
        let p = NativeGoogleDrivePublisher::new();
        assert!(matches!(
            p.publish_meeting(&acct, &bundle).await,
            Err(VxError::InvalidInput(_))
        ));
        bundle.account_id = acct.id;
        assert!(matches!(
            p.publish_meeting(&acct, &bundle).await,
            Err(VxError::Io(_))
        ));
    }

    #[test]
    fn local_folder_matches_drive_layout_and_never_clobbers_another_meeting() {
        let root = std::env::temp_dir().join(format!("vx-local-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let rec = root.join("src.ogg");
        std::fs::write(&rec, b"OggS-test").unwrap();
        let mut bundle = PublishBundle {
            meeting_id: uuid::Uuid::new_v4(),
            account_id: uuid::Uuid::nil(),
            folder_name: "2026-11-24_14-00 — Launch Sync".into(),
            summary_md: "# S".into(),
            transcript_md: "# T".into(),
            transcript_json: "{}".into(),
            recording_path: rec,
            recording_format: AudioFormat::OggOpus,
        };
        let dir = write_local_meeting_folder(&root, &bundle).unwrap();
        for f in [
            "01_Summary_and_Notes.md",
            "02_Transcript.md",
            "03_Transcript.json",
        ] {
            assert!(dir.join(f).is_file(), "{f}");
        }
        assert_eq!(
            std::fs::read(dir.join("04_Recording.opus")).unwrap(),
            b"OggS-test"
        );
        // Same meeting again reuses its folder.
        assert_eq!(write_local_meeting_folder(&root, &bundle).unwrap(), dir);
        // Another meeting with the same smart name gets its own folder.
        bundle.meeting_id = uuid::Uuid::new_v4();
        let other = write_local_meeting_folder(&root, &bundle).unwrap();
        assert_ne!(other, dir);
        assert_eq!(
            std::fs::read_to_string(dir.join("01_Summary_and_Notes.md")).unwrap(),
            "# S"
        );
        let index = std::fs::read_to_string(root.join("INDEX.md")).unwrap();
        assert_eq!(index.matches("- [").count(), 2, "{index}");
        bundle.folder_name = "../escape".into();
        assert!(write_local_meeting_folder(&root, &bundle).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
