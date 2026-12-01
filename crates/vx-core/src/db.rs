use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::error::{VxError, VxResult};
use crate::types::{
    AccountProfile, AudioFormat, CloudAccountKind, ConnectedAccount, JobKind, JobStatus,
    MeetingRecord, MeetingStatus, ModelCapability, ModelCatalogEntry, PairedDevice, PipelineJob,
    ProviderVendor,
};

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;

CREATE TABLE IF NOT EXISTS meetings (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    folder_name TEXT,
    status TEXT NOT NULL,
    source TEXT NOT NULL,
    profile TEXT NOT NULL,
    target_account_id TEXT,
    audio_path TEXT,
    audio_format TEXT,
    duration_ms INTEGER,
    calendar_event_id TEXT,
    drive_folder_id TEXT,
    drive_folder_url TEXT,
    summary_md TEXT,
    transcript_json TEXT,
    error_message TEXT,
    started_at TEXT NOT NULL,
    ended_at TEXT,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_meetings_started_at ON meetings(started_at DESC);
CREATE INDEX IF NOT EXISTS idx_meetings_status ON meetings(status);

CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    meeting_id TEXT,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    max_attempts INTEGER NOT NULL DEFAULT 3,
    payload_json TEXT NOT NULL,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY(meeting_id) REFERENCES meetings(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_jobs_status_created ON jobs(status, created_at ASC);

CREATE TABLE IF NOT EXISTS model_catalog (
    vendor TEXT NOT NULL,
    model_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    capability TEXT NOT NULL,
    context_length INTEGER,
    supports_diarization INTEGER NOT NULL DEFAULT 0,
    supports_multichannel INTEGER NOT NULL DEFAULT 0,
    is_recommended_newest INTEGER NOT NULL DEFAULT 0,
    released_at TEXT,
    fetched_at TEXT NOT NULL,
    raw_metadata_json TEXT,
    PRIMARY KEY (vendor, model_id, capability)
);

CREATE TABLE IF NOT EXISTS connected_accounts (
    id TEXT PRIMARY KEY,
    label TEXT NOT NULL,
    email TEXT NOT NULL,
    kind TEXT NOT NULL,
    profile TEXT NOT NULL,
    drive_root_folder_id TEXT,
    drive_root_folder_name TEXT,
    calendar_enabled INTEGER NOT NULL DEFAULT 1,
    drive_enabled INTEGER NOT NULL DEFAULT 1,
    mail_invite_lookup_enabled INTEGER NOT NULL DEFAULT 1,
    connected_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS paired_devices (
    id TEXT PRIMARY KEY,
    device_name TEXT NOT NULL,
    platform TEXT NOT NULL,
    token_sha256 TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL,
    last_seen_at TEXT,
    revoked_at TEXT
);
"#;

/// Wait before attempt `attempts + 1`: none for a fresh job, then 30 s, 60 s, 120 s, ...
fn job_running(conn: &Connection, meeting_id: Uuid) -> VxResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE meeting_id = ?1 AND status = 'running')",
        params![meeting_id.to_string()],
        |r| r.get(0),
    )?)
}

pub fn retry_delay(attempts: u32) -> chrono::Duration {
    match attempts {
        0 => chrono::Duration::zero(),
        n => chrono::Duration::seconds(30 << (n - 1).min(10)),
    }
}

/// Thread-safe handle to the embedded SQLite database (WAL mode + crash-safe job queue).
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> VxResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA_SQL)?;
        migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open_in_memory() -> VxResult<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA_SQL)?;
        migrate(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock_conn(&self) -> VxResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| VxError::InvalidInput("database mutex poisoned".into()))
    }

    /// Requeue any jobs left in `running` state after a crash or power loss.
    pub fn recover_interrupted_jobs(&self) -> VxResult<usize> {
        let conn = self.lock_conn()?;
        let now = Utc::now().to_rfc3339();
        // A job that died on its last attempt can never be claimed again: fail it and its meeting.
        conn.execute(
            "UPDATE meetings SET status = 'failed', error_message = 'interrupted on its last attempt', \
             updated_at = ?1 WHERE id IN \
             (SELECT meeting_id FROM jobs WHERE status = 'running' AND attempts >= max_attempts)",
            params![now],
        )?;
        conn.execute(
            "UPDATE jobs SET status = 'failed', last_error = 'interrupted on its last attempt', \
             updated_at = ?1 WHERE status = 'running' AND attempts >= max_attempts",
            params![now],
        )?;
        let changed = conn.execute(
            "UPDATE jobs SET status = 'queued', updated_at = ?1 WHERE status = 'running'",
            params![now],
        )?;
        Ok(changed)
    }

    pub fn upsert_meeting(&self, m: &MeetingRecord) -> VxResult<()> {
        let conn = self.lock_conn()?;
        let audio_path = m
            .audio_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        let audio_format = m.audio_format.map(|f| f.extension().to_string());
        conn.execute(
            r#"
            INSERT INTO meetings (
                id, title, folder_name, status, source, profile, target_account_id,
                audio_path, audio_format, duration_ms, calendar_event_id,
                drive_folder_id, drive_folder_url, summary_md, transcript_json,
                error_message, started_at, ended_at, updated_at
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15,
                ?16, ?17, ?18, ?19
            )
            ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                folder_name = excluded.folder_name,
                status = excluded.status,
                source = excluded.source,
                profile = excluded.profile,
                target_account_id = excluded.target_account_id,
                audio_path = excluded.audio_path,
                audio_format = excluded.audio_format,
                duration_ms = excluded.duration_ms,
                calendar_event_id = excluded.calendar_event_id,
                drive_folder_id = excluded.drive_folder_id,
                drive_folder_url = excluded.drive_folder_url,
                summary_md = excluded.summary_md,
                transcript_json = excluded.transcript_json,
                error_message = excluded.error_message,
                ended_at = excluded.ended_at,
                updated_at = excluded.updated_at
            "#,
            params![
                m.id.to_string(),
                m.title,
                m.folder_name,
                m.status.as_str(),
                m.source,
                m.profile.as_str(),
                m.target_account_id.map(|u| u.to_string()),
                audio_path,
                audio_format,
                m.duration_ms.map(|v| v as i64),
                m.calendar_event_id,
                m.drive_folder_id,
                m.drive_folder_url,
                m.summary_md,
                m.transcript_json,
                m.error_message,
                m.started_at.to_rfc3339(),
                m.ended_at.map(|t| t.to_rfc3339()),
                m.updated_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_meetings(&self, limit: usize) -> VxResult<Vec<MeetingRecord>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, title, folder_name, status, source, profile, target_account_id,
                   audio_path, audio_format, duration_ms, calendar_event_id,
                   drive_folder_id, drive_folder_url, summary_md, transcript_json,
                   error_message, started_at, ended_at, updated_at
            FROM meetings
            ORDER BY started_at DESC
            LIMIT ?1
            "#,
        )?;
        let rows = stmt.query_map(params![limit as i64], row_to_meeting)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_meeting(&self, id: Uuid) -> VxResult<Option<MeetingRecord>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, title, folder_name, status, source, profile, target_account_id,
                   audio_path, audio_format, duration_ms, calendar_event_id,
                   drive_folder_id, drive_folder_url, summary_md, transcript_json,
                   error_message, started_at, ended_at, updated_at
            FROM meetings
            WHERE id = ?1
            "#,
        )?;
        stmt.query_row(params![id.to_string()], row_to_meeting)
            .optional()
            .map_err(VxError::from)
    }

    /// Refused for a meeting whose delete has begun ([`Self::begin_meeting_delete`]), so no
    /// path (Retry, a phone re-upload, start-up recovery, a finishing job) can revive it.
    pub fn enqueue_job(&self, job: &PipelineJob) -> VxResult<()> {
        let conn = self.lock_conn()?;
        let added = conn.execute(
            r#"
            INSERT INTO jobs (
                id, meeting_id, kind, status, attempts, max_attempts,
                payload_json, last_error, created_at, updated_at
            ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
            WHERE NOT EXISTS (SELECT 1 FROM meetings WHERE id = ?2 AND deleting IS NOT NULL)
            "#,
            params![
                job.id.to_string(),
                job.meeting_id.map(|u| u.to_string()),
                job.kind.as_str(),
                job.status.as_str(),
                job.attempts,
                job.max_attempts,
                job.payload_json,
                job.last_error,
                job.created_at.to_rfc3339(),
                job.updated_at.to_rfc3339(),
            ],
        )?;
        if added == 0 {
            return Err(VxError::Refused(
                "This meeting is being deleted. Press Delete again to finish.".into(),
            ));
        }
        Ok(())
    }

    /// Whether `meeting_id` has a `kind` job still queued or running.
    pub fn has_open_job(&self, meeting_id: Uuid, kind: JobKind) -> VxResult<bool> {
        let conn = self.lock_conn()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE meeting_id = ?1 AND kind = ?2 \
             AND status IN ('queued', 'waiting', 'running'))",
            params![meeting_id.to_string(), kind.as_str()],
            |r| r.get(0),
        )?)
    }

    pub fn claim_next_job(&self) -> VxResult<Option<PipelineJob>> {
        self.claim_next_job_at(Utc::now())
    }

    /// Claim the oldest queued job whose retry backoff has elapsed at `now`.
    pub fn claim_next_job_at(&self, now: DateTime<Utc>) -> VxResult<Option<PipelineJob>> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        // shortcut: scans every queued job in Rust to apply the backoff; fine for a personal
        // queue, add a `run_after` column if the queue ever holds thousands of jobs.
        let next: Option<PipelineJob> = {
            let mut stmt = tx.prepare(
                r#"
                SELECT id, meeting_id, kind, status, attempts, max_attempts,
                       payload_json, last_error, created_at, updated_at
                FROM jobs
                WHERE status = 'queued' AND attempts < max_attempts
                ORDER BY created_at ASC
                "#,
            )?;
            let rows = stmt.query_map([], row_to_job)?;
            let mut found = None;
            for job in rows {
                let job = job?;
                if job.updated_at + retry_delay(job.attempts) <= now {
                    found = Some(job);
                    break;
                }
            }
            found
        };

        let Some(mut job) = next else {
            tx.commit()?;
            return Ok(None);
        };

        let now = Utc::now();
        job.status = JobStatus::Running;
        job.attempts += 1;
        job.updated_at = now;

        tx.execute(
            "UPDATE jobs SET status = 'running', attempts = ?1, updated_at = ?2 WHERE id = ?3",
            params![job.attempts, now.to_rfc3339(), job.id.to_string()],
        )?;
        tx.commit()?;
        Ok(Some(job))
    }

    pub fn complete_job(
        &self,
        job_id: Uuid,
        error: Option<&str>,
        retry: bool,
    ) -> VxResult<JobStatus> {
        let conn = self.lock_conn()?;
        let now = Utc::now().to_rfc3339();
        let attempts_left: bool = conn
            .query_row(
                "SELECT attempts < max_attempts FROM jobs WHERE id = ?1",
                params![job_id.to_string()],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        let status = match error {
            None => JobStatus::Succeeded,
            Some(_) if retry && attempts_left => JobStatus::Queued,
            Some(_) => JobStatus::Failed,
        };
        // A requeued job's `updated_at` is the start of its backoff (see `retry_delay`).
        conn.execute(
            "UPDATE jobs SET status = ?1, last_error = ?2, updated_at = ?3 WHERE id = ?4",
            params![status.as_str(), error, now, job_id.to_string()],
        )?;
        Ok(status)
    }

    /// Queue a claimed job again after an outage (the provider could not be reached at all). Its
    /// attempts stop one short of the limit, so it keeps retrying at that attempt's backoff (60 s with
    /// the default 3) for as long as the outage lasts, and the meeting never fails because of it.
    pub fn requeue_after_outage(&self, job_id: Uuid, note: &str) -> VxResult<()> {
        self.lock_conn()?.execute(
            "UPDATE jobs SET status = 'queued', attempts = MIN(attempts, MAX(max_attempts - 1, 0)), \
             last_error = ?1, updated_at = ?2 WHERE id = ?3",
            params![note, Utc::now().to_rfc3339(), job_id.to_string()],
        )?;
        Ok(())
    }

    /// Park a claimed job until [`Self::release_waiting_jobs`]: a missing key or sign-in does
    /// not fix itself with time, so waiting must not use up attempts (the claim's is given back).
    pub fn hold_job(&self, job_id: Uuid, note: &str) -> VxResult<()> {
        self.lock_conn()?.execute(
            "UPDATE jobs SET status = 'waiting', attempts = MAX(attempts - 1, 0), last_error = ?1, \
             updated_at = ?2 WHERE id = ?3",
            params![note, Utc::now().to_rfc3339(), job_id.to_string()],
        )?;
        Ok(())
    }

    /// Queue every parked job again; returns how many.
    pub fn release_waiting_jobs(&self) -> VxResult<usize> {
        Ok(self.lock_conn()?.execute(
            "UPDATE jobs SET status = 'queued', updated_at = ?1 WHERE status = 'waiting'",
            params![Utc::now().to_rfc3339()],
        )?)
    }

    pub fn replace_vendor_models(
        &self,
        vendor: ProviderVendor,
        entries: &[ModelCatalogEntry],
    ) -> VxResult<()> {
        let mut conn = self.lock_conn()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM model_catalog WHERE vendor = ?1",
            params![vendor.as_str()],
        )?;
        for entry in entries {
            tx.execute(
                r#"
                INSERT INTO model_catalog (
                    vendor, model_id, display_name, capability, context_length,
                    supports_diarization, supports_multichannel, is_recommended_newest,
                    released_at, fetched_at, raw_metadata_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                "#,
                params![
                    entry.vendor.as_str(),
                    entry.model_id,
                    entry.display_name,
                    entry.capability.as_str(),
                    entry.context_length.map(|v| v as i64),
                    entry.supports_diarization as i32,
                    entry.supports_multichannel as i32,
                    entry.is_recommended_newest as i32,
                    entry.released_at.map(|t| t.to_rfc3339()),
                    entry.fetched_at.to_rfc3339(),
                    entry.raw_metadata_json,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The last good live list saved for one provider, in the order it was stored.
    pub fn list_vendor_models(&self, vendor: ProviderVendor) -> VxResult<Vec<ModelCatalogEntry>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT vendor, model_id, display_name, capability, context_length,
                   supports_diarization, supports_multichannel, is_recommended_newest,
                   released_at, fetched_at, raw_metadata_json
            FROM model_catalog
            WHERE vendor = ?1
            ORDER BY rowid ASC
            "#,
        )?;
        let rows = stmt.query_map(params![vendor.as_str()], row_to_model)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_cached_models(
        &self,
        capability: Option<ModelCapability>,
    ) -> VxResult<Vec<ModelCatalogEntry>> {
        let conn = self.lock_conn()?;
        let mut out = Vec::new();
        if let Some(cap) = capability {
            let mut stmt = conn.prepare(
                r#"
                SELECT vendor, model_id, display_name, capability, context_length,
                       supports_diarization, supports_multichannel, is_recommended_newest,
                       released_at, fetched_at, raw_metadata_json
                FROM model_catalog
                WHERE capability = ?1
                ORDER BY is_recommended_newest DESC, vendor ASC, model_id ASC
                "#,
            )?;
            let rows = stmt.query_map(params![cap.as_str()], row_to_model)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT vendor, model_id, display_name, capability, context_length,
                       supports_diarization, supports_multichannel, is_recommended_newest,
                       released_at, fetched_at, raw_metadata_json
                FROM model_catalog
                ORDER BY capability ASC, is_recommended_newest DESC, vendor ASC, model_id ASC
                "#,
            )?;
            let rows = stmt.query_map([], row_to_model)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn upsert_account(&self, acct: &ConnectedAccount) -> VxResult<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            INSERT INTO connected_accounts (
                id, label, email, kind, profile, drive_root_folder_id,
                drive_root_folder_name, calendar_enabled, drive_enabled,
                mail_invite_lookup_enabled, connected_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(id) DO UPDATE SET
                label = excluded.label,
                email = excluded.email,
                kind = excluded.kind,
                profile = excluded.profile,
                drive_root_folder_id = excluded.drive_root_folder_id,
                drive_root_folder_name = excluded.drive_root_folder_name,
                calendar_enabled = excluded.calendar_enabled,
                drive_enabled = excluded.drive_enabled,
                mail_invite_lookup_enabled = excluded.mail_invite_lookup_enabled
            "#,
            params![
                acct.id.to_string(),
                acct.label,
                acct.email,
                acct.kind.as_str(),
                acct.profile.as_str(),
                acct.drive_root_folder_id,
                acct.drive_root_folder_name,
                acct.calendar_enabled as i32,
                acct.drive_enabled as i32,
                acct.mail_invite_lookup_enabled as i32,
                acct.connected_at.to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_accounts(&self) -> VxResult<Vec<ConnectedAccount>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, label, email, kind, profile, drive_root_folder_id,
                   drive_root_folder_name, calendar_enabled, drive_enabled,
                   mail_invite_lookup_enabled, connected_at
            FROM connected_accounts
            ORDER BY connected_at ASC
            "#,
        )?;
        let rows = stmt.query_map([], row_to_account)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Whether one of the meeting's jobs is running right now.
    pub fn meeting_job_running(&self, id: Uuid) -> VxResult<bool> {
        job_running(&*self.lock_conn()?, id)
    }

    /// First step of a delete, before any file moves: refused (false, nothing changed) while one
    /// of the meeting's jobs runs; otherwise its waiting jobs go and it is marked, in one
    /// transaction, so no worker can claim it and nothing can queue it again.
    /// `note` becomes the meeting's message until the delete ends (it stays if the app stops
    /// part way).
    pub fn begin_meeting_delete(&self, id: Uuid, note: &str) -> VxResult<bool> {
        let conn = self.lock_conn()?;
        let tx = conn.unchecked_transaction()?;
        if job_running(&tx, id)? {
            return Ok(false);
        }
        let id = id.to_string();
        tx.execute("DELETE FROM jobs WHERE meeting_id = ?1", params![id])?;
        tx.execute(
            "UPDATE meetings SET deleting = 1, error_message = ?2 WHERE id = ?1",
            params![id, note],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// A delete has begun for this meeting ([`Self::begin_meeting_delete`]).
    pub fn meeting_being_deleted(&self, id: Uuid) -> VxResult<bool> {
        Ok(self.lock_conn()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM meetings WHERE id = ?1 AND deleting IS NOT NULL)",
            params![id.to_string()],
            |r| r.get(0),
        )?)
    }

    /// Forget a meeting and all its jobs. Refused (false, nothing deleted) while one of its jobs
    /// is running, because that job saves the meeting back when it ends.
    pub fn delete_meeting(&self, id: Uuid) -> VxResult<bool> {
        let conn = self.lock_conn()?;
        let tx = conn.unchecked_transaction()?;
        if job_running(&tx, id)? {
            return Ok(false);
        }
        let id = id.to_string();
        tx.execute("DELETE FROM jobs WHERE meeting_id = ?1", params![id])?;
        tx.execute("DELETE FROM meetings WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(true)
    }

    /// Forget a connected account; false when no such account exists.
    pub fn delete_account(&self, id: Uuid) -> VxResult<bool> {
        let conn = self.lock_conn()?;
        let n = conn.execute(
            "DELETE FROM connected_accounts WHERE id = ?1",
            params![id.to_string()],
        )?;
        Ok(n > 0)
    }

    /// Provider ids (Google `sub`, Graph `id`) of the accounts that have one, by account id.
    /// Accounts saved by older builds have none until they sign in again.
    pub fn account_subjects(&self) -> VxResult<std::collections::HashMap<Uuid, String>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, provider_subject FROM connected_accounts WHERE provider_subject IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| Ok((parse_uuid(r.get(0)?)?, r.get::<_, String>(1)?)))?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (id, subject) = row?;
            out.insert(id, subject);
        }
        Ok(out)
    }

    pub fn set_account_subject(&self, id: Uuid, subject: &str) -> VxResult<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            "UPDATE connected_accounts SET provider_subject = ?2 WHERE id = ?1",
            params![id.to_string(), subject],
        )?;
        Ok(())
    }

    pub fn insert_paired_device(&self, device: &PairedDevice) -> VxResult<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            INSERT INTO paired_devices (
                id, device_name, platform, token_sha256, created_at, last_seen_at, revoked_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
            params![
                device.id.to_string(),
                device.device_name,
                device.platform,
                device.token_sha256,
                device.created_at.to_rfc3339(),
                device.last_seen_at.map(|t| t.to_rfc3339()),
                device.revoked_at.map(|t| t.to_rfc3339()),
            ],
        )?;
        Ok(())
    }

    pub fn find_active_device_by_token_hash(
        &self,
        token_sha256: &str,
    ) -> VxResult<Option<PairedDevice>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, device_name, platform, token_sha256, created_at, last_seen_at, revoked_at
            FROM paired_devices
            WHERE token_sha256 = ?1 AND revoked_at IS NULL
            "#,
        )?;
        stmt.query_row(params![token_sha256], row_to_device)
            .optional()
            .map_err(VxError::from)
    }

    pub fn touch_paired_device(&self, id: Uuid) -> VxResult<()> {
        let conn = self.lock_conn()?;
        conn.execute(
            "UPDATE paired_devices SET last_seen_at = ?1 WHERE id = ?2",
            params![Utc::now().to_rfc3339(), id.to_string()],
        )?;
        Ok(())
    }

    /// Revokes a paired device's token (it stops working at once); false if it was not active.
    pub fn revoke_paired_device(&self, id: Uuid) -> VxResult<bool> {
        let conn = self.lock_conn()?;
        let n = conn.execute(
            "UPDATE paired_devices SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
            params![Utc::now().to_rfc3339(), id.to_string()],
        )?;
        Ok(n > 0)
    }

    pub fn list_paired_devices(&self) -> VxResult<Vec<PairedDevice>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, device_name, platform, token_sha256, created_at, last_seen_at, revoked_at
            FROM paired_devices
            ORDER BY created_at DESC
            "#,
        )?;
        let rows = stmt.query_map([], row_to_device)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn parse_dt(s: String) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
}

fn parse_uuid(s: String) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(&s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn parse_profile(s: &str) -> AccountProfile {
    match s {
        "work" | "work_pme" => AccountProfile::Work, // work_pme: older builds' name
        "personal" => AccountProfile::Personal,
        _ => AccountProfile::Custom,
    }
}

fn parse_vendor(s: &str) -> ProviderVendor {
    match s {
        "deepgram" => ProviderVendor::Deepgram,
        "openrouter" => ProviderVendor::OpenRouter,
        "openai" => ProviderVendor::OpenAi,
        "anthropic" => ProviderVendor::Anthropic,
        "groq" => ProviderVendor::Groq,
        "assemblyai" => ProviderVendor::AssemblyAi,
        "gemini" => ProviderVendor::Gemini,
        "elevenlabs" => ProviderVendor::ElevenLabs,
        "local_whisper" => ProviderVendor::LocalWhisper,
        _ => ProviderVendor::LocalCli,
    }
}

fn parse_capability(s: &str) -> ModelCapability {
    match s {
        "stt" => ModelCapability::Stt,
        "tts" => ModelCapability::Tts,
        "llm" => ModelCapability::Llm,
        _ => ModelCapability::Other,
    }
}

fn parse_account_kind(s: &str) -> CloudAccountKind {
    match s {
        "google_workspace" => CloudAccountKind::GoogleWorkspace,
        "google_personal" => CloudAccountKind::GooglePersonal,
        "microsoft_365" => CloudAccountKind::Microsoft365,
        "zoom" => CloudAccountKind::Zoom,
        "apple_icloud_caldav" => CloudAccountKind::AppleIcloudCaldav,
        _ => CloudAccountKind::GenericIcsFeed,
    }
}

fn row_to_meeting(row: &rusqlite::Row<'_>) -> rusqlite::Result<MeetingRecord> {
    let id = parse_uuid(row.get(0)?)?;
    let status_s: String = row.get(3)?;
    let profile_s: String = row.get(5)?;
    let target_account_id: Option<String> = row.get(6)?;
    let audio_path: Option<String> = row.get(7)?;
    let audio_format_s: Option<String> = row.get(8)?;
    let duration_ms: Option<i64> = row.get(9)?;
    let started_at = parse_dt(row.get(16)?)?;
    let ended_at: Option<String> = row.get(17)?;
    let updated_at = parse_dt(row.get(18)?)?;

    let audio_format = audio_format_s.as_deref().map(|ext| match ext {
        "wav" => AudioFormat::Wav,
        "ogg" | "opus" => AudioFormat::OggOpus,
        "m4a" => AudioFormat::M4a,
        "webm" => AudioFormat::WebM,
        _ => AudioFormat::Flac,
    });

    Ok(MeetingRecord {
        id,
        title: row.get(1)?,
        folder_name: row.get(2)?,
        status: MeetingStatus::from_db(&status_s),
        source: row.get(4)?,
        profile: parse_profile(&profile_s),
        target_account_id: target_account_id.map(parse_uuid).transpose()?,
        audio_path: audio_path.map(std::path::PathBuf::from),
        audio_format,
        duration_ms: duration_ms.map(|v| v as u64),
        calendar_event_id: row.get(10)?,
        drive_folder_id: row.get(11)?,
        drive_folder_url: row.get(12)?,
        summary_md: row.get(13)?,
        transcript_json: row.get(14)?,
        error_message: row.get(15)?,
        started_at,
        ended_at: ended_at.map(parse_dt).transpose()?,
        updated_at,
    })
}

fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<PipelineJob> {
    let id = parse_uuid(row.get(0)?)?;
    let meeting_id: Option<String> = row.get(1)?;
    let kind_s: String = row.get(2)?;
    let status_s: String = row.get(3)?;
    let kind = match kind_s.as_str() {
        "transcribe" => JobKind::Transcribe,
        "summarize" => JobKind::Summarize,
        "publish_drive" => JobKind::PublishDrive,
        "refresh_models" => JobKind::RefreshModels,
        _ => JobKind::SyncCalendars,
    };
    let status = match status_s.as_str() {
        "queued" => JobStatus::Queued,
        "waiting" => JobStatus::Waiting,
        "running" => JobStatus::Running,
        "succeeded" => JobStatus::Succeeded,
        _ => JobStatus::Failed,
    };
    Ok(PipelineJob {
        id,
        meeting_id: meeting_id.map(parse_uuid).transpose()?,
        kind,
        status,
        attempts: row.get(4)?,
        max_attempts: row.get(5)?,
        payload_json: row.get(6)?,
        last_error: row.get(7)?,
        created_at: parse_dt(row.get(8)?)?,
        updated_at: parse_dt(row.get(9)?)?,
    })
}

fn row_to_model(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelCatalogEntry> {
    let vendor_s: String = row.get(0)?;
    let cap_s: String = row.get(3)?;
    let context_length: Option<i64> = row.get(4)?;
    let released_at: Option<String> = row.get(8)?;
    Ok(ModelCatalogEntry {
        vendor: parse_vendor(&vendor_s),
        model_id: row.get(1)?,
        display_name: row.get(2)?,
        capability: parse_capability(&cap_s),
        context_length: context_length.map(|v| v as u64),
        supports_diarization: row.get::<_, i32>(5)? != 0,
        supports_multichannel: row.get::<_, i32>(6)? != 0,
        is_recommended_newest: row.get::<_, i32>(7)? != 0,
        released_at: released_at.map(parse_dt).transpose()?,
        fetched_at: parse_dt(row.get(9)?)?,
        raw_metadata_json: row.get(10)?,
    })
}

/// Columns added after a table was first shipped; `CREATE TABLE IF NOT EXISTS` never adds them
/// to a database an older build wrote.
fn migrate(conn: &Connection) -> VxResult<()> {
    let has_subject: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('connected_accounts') WHERE name = 'provider_subject'",
        [],
        |r| r.get(0),
    )?;
    if !has_subject {
        conn.execute_batch("ALTER TABLE connected_accounts ADD COLUMN provider_subject TEXT")?;
    }
    let has_deleting: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info('meetings') WHERE name = 'deleting'",
        [],
        |r| r.get(0),
    )?;
    if !has_deleting {
        conn.execute_batch("ALTER TABLE meetings ADD COLUMN deleting INTEGER")?;
    }
    Ok(())
}

fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<ConnectedAccount> {
    let kind_s: String = row.get(3)?;
    let profile_s: String = row.get(4)?;
    Ok(ConnectedAccount {
        id: parse_uuid(row.get(0)?)?,
        label: row.get(1)?,
        email: row.get(2)?,
        kind: parse_account_kind(&kind_s),
        profile: parse_profile(&profile_s),
        drive_root_folder_id: row.get(5)?,
        drive_root_folder_name: row.get(6)?,
        calendar_enabled: row.get::<_, i32>(7)? != 0,
        drive_enabled: row.get::<_, i32>(8)? != 0,
        mail_invite_lookup_enabled: row.get::<_, i32>(9)? != 0,
        connected_at: parse_dt(row.get(10)?)?,
    })
}

fn row_to_device(row: &rusqlite::Row<'_>) -> rusqlite::Result<PairedDevice> {
    let last_seen: Option<String> = row.get(5)?;
    let revoked: Option<String> = row.get(6)?;
    Ok(PairedDevice {
        id: parse_uuid(row.get(0)?)?,
        device_name: row.get(1)?,
        platform: row.get(2)?,
        token_sha256: row.get(3)?,
        created_at: parse_dt(row.get(4)?)?,
        last_seen_at: last_seen.map(parse_dt).transpose()?,
        revoked_at: revoked.map(parse_dt).transpose()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(max_attempts: u32) -> PipelineJob {
        let now = Utc::now();
        PipelineJob {
            id: Uuid::new_v4(),
            meeting_id: None,
            kind: JobKind::Transcribe,
            status: JobStatus::Queued,
            attempts: 0,
            max_attempts,
            payload_json: "{}".into(),
            last_error: None,
            created_at: now,
            updated_at: now,
        }
    }

    fn temp_db() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("vx-core-db-{}.db", Uuid::new_v4()))
    }

    #[test]
    fn failed_job_retries_with_backoff_and_resumes_after_restart() {
        let path = temp_db();
        let db = Database::open(&path).unwrap();
        let j = job(3);
        db.enqueue_job(&j).unwrap();
        let t0 = Utc::now();
        assert_eq!(db.claim_next_job_at(t0).unwrap().unwrap().attempts, 1);
        let status = db.complete_job(j.id, Some("HTTP 503"), true).unwrap();
        assert_eq!(status, JobStatus::Queued, "transient failure must requeue");
        assert!(
            db.claim_next_job_at(t0).unwrap().is_none(),
            "retry must wait out its backoff"
        );

        drop(db); // daemon restart
        let db = Database::open(&path).unwrap();
        db.recover_interrupted_jobs().unwrap();
        let later = t0 + chrono::Duration::hours(1);
        let again = db
            .claim_next_job_at(later)
            .unwrap()
            .expect("resumed after restart");
        assert_eq!((again.id, again.attempts), (j.id, 2));
        assert_eq!(again.last_error.as_deref(), Some("HTTP 503"));
        assert_eq!(
            db.complete_job(j.id, Some("HTTP 503"), true).unwrap(),
            JobStatus::Queued
        );
        let third = db
            .claim_next_job_at(later + chrono::Duration::hours(1))
            .unwrap()
            .unwrap();
        assert_eq!(third.attempts, 3);
        assert_eq!(
            db.complete_job(j.id, Some("HTTP 503"), true).unwrap(),
            JobStatus::Failed,
            "last attempt fails for good"
        );
        assert!(
            db.claim_next_job_at(later + chrono::Duration::days(1))
                .unwrap()
                .is_none()
        );

        let permanent = job(3);
        db.enqueue_job(&permanent).unwrap();
        db.claim_next_job_at(later).unwrap().unwrap();
        assert_eq!(
            db.complete_job(permanent.id, Some("no audio"), false)
                .unwrap(),
            JobStatus::Failed
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn job_interrupted_on_its_last_attempt_is_failed_on_recovery() {
        let db = Database::open_in_memory().unwrap();
        let j = job(1);
        db.enqueue_job(&j).unwrap();
        db.claim_next_job().unwrap().unwrap(); // then the daemon dies
        db.recover_interrupted_jobs().unwrap();
        let conn = db.lock_conn().unwrap();
        let status: String = conn
            .query_row(
                "SELECT status FROM jobs WHERE id = ?1",
                [j.id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "failed");
    }

    /// A database written before accounts kept their provider id opens, lists its accounts,
    /// and can store the id; opening it again changes nothing.
    #[test]
    fn an_older_database_gains_the_provider_id_column() {
        let path = std::env::temp_dir().join(format!("vx-db-old-{}.db", Uuid::new_v4()));
        let id = Uuid::new_v4();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE connected_accounts (
                    id TEXT PRIMARY KEY, label TEXT NOT NULL, email TEXT NOT NULL,
                    kind TEXT NOT NULL, profile TEXT NOT NULL, drive_root_folder_id TEXT,
                    drive_root_folder_name TEXT, calendar_enabled INTEGER NOT NULL DEFAULT 1,
                    drive_enabled INTEGER NOT NULL DEFAULT 1,
                    mail_invite_lookup_enabled INTEGER NOT NULL DEFAULT 1,
                    connected_at TEXT NOT NULL);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO connected_accounts (id, label, email, kind, profile, connected_at)
                 VALUES (?1, 'a@example.com', 'a@example.com', 'google_personal', 'personal', ?2)",
                params![id.to_string(), Utc::now().to_rfc3339()],
            )
            .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.list_accounts().unwrap().len(), 1);
        assert!(db.account_subjects().unwrap().is_empty());
        db.set_account_subject(id, "sub-1").unwrap();
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(db.account_subjects().unwrap()[&id], "sub-1");
        assert_eq!(db.list_accounts().unwrap().len(), 1);
        let _ = std::fs::remove_file(&path);
    }
}
