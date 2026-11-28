//! Delete a meeting: it leaves the list and the job queue, its local folder and audio go to the
//! system trash (freedesktop.org Trash spec), and on request its Drive copy goes to Drive's trash.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;
use uuid::Uuid;
use vx_core::{ConnectedAccount, DrivePublisher, MeetingRecord, MeetingStatus, VxError, VxResult};

use crate::server::AppState;

/// `$XDG_DATA_HOME/Trash`: the folder beside the app's own data folder.
pub fn trash_dir(state: &AppState) -> PathBuf {
    let data = &state.paths.data_dir;
    data.parent().unwrap_or(data).join("Trash")
}

/// Move `path` into `trash` with the `.trashinfo` file that file managers restore it from.
/// shortcut: by rename, so it must be on the same disk as the trash; otherwise it errors and
/// stays where it is (upgrade to the spec's per-disk `.Trash-<uid>` if that ever comes up).
fn move_to_trash(trash: &Path, path: &Path) -> std::io::Result<PathBuf> {
    let (files, info) = (trash.join("files"), trash.join("info"));
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;
    let path = std::path::absolute(path)?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("nothing to trash"))?
        .to_string_lossy()
        .into_owned();
    for n in 1..1000 {
        let entry = if n == 1 {
            name.clone()
        } else {
            format!("{name}.{n}")
        };
        let info_path = info.join(format!("{entry}.trashinfo"));
        let target = files.join(&entry);
        // create_new claims the name, as the spec asks.
        let mut info_file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
        {
            Ok(f) if !target.exists() => f,
            Ok(_) => {
                let _ = std::fs::remove_file(&info_path);
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = write!(
            info_file,
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            trash_path(&path),
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
        );
        if let Err(e) = written.and_then(|()| std::fs::rename(&path, &target)) {
            let _ = std::fs::remove_file(&info_path);
            return Err(e);
        }
        return Ok(target);
    }
    Err(std::io::Error::other(
        "the trash has too many items of this name",
    ))
}

/// The `.trashinfo` `Path=`: percent-encoded bytes.
fn trash_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str()
        .as_bytes()
        .iter()
        .map(|&b| {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// What the confirmation says about the meeting's copy in Google Drive.
#[derive(Debug, Serialize)]
pub struct DriveCopy {
    pub exists: bool,
    pub url: Option<String>,
    /// VXScribe may move it to Drive's trash with this sign-in.
    pub can_trash: bool,
    /// Why not, in plain words, when `exists` but not `can_trash`.
    pub why: Option<String>,
    /// Already in Drive's trash; a delete still removes its line from Drive's INDEX.md.
    pub in_drive_trash: bool,
}

fn drive_account(state: &AppState, m: &MeetingRecord) -> Option<ConnectedAccount> {
    let id = m.target_account_id?;
    let account = state
        .db
        .list_accounts()
        .ok()?
        .into_iter()
        .find(|a| a.id == id)?;
    Some(account)
}

pub async fn drive_copy(
    state: &AppState,
    drive: &dyn DrivePublisher,
    m: &MeetingRecord,
) -> DriveCopy {
    let (Some(folder_id), Some(url)) = (&m.drive_folder_id, &m.drive_folder_url) else {
        return DriveCopy {
            exists: false,
            url: None,
            can_trash: false,
            why: None,
            in_drive_trash: false,
        };
    };
    let cannot = |why: String| DriveCopy {
        exists: true,
        url: Some(url.clone()),
        can_trash: false,
        why: Some(format!(
            "{why} To remove it, delete it in Drive yourself: {url}"
        )),
        in_drive_trash: false,
    };
    let Some(account) = drive_account(state, m) else {
        return cannot("The Google account it was uploaded to is not connected here any more, so VXScribe cannot move the Drive copy to Drive's trash.".into());
    };
    match drive.meeting_folder_status(&account, folder_id).await {
        Ok(Some(s)) if s.trashed => DriveCopy {
            exists: false,
            url: Some(url.clone()),
            can_trash: false,
            why: Some("The Drive copy is already in Drive's trash.".into()),
            in_drive_trash: true,
        },
        Ok(Some(s)) if s.can_trash => DriveCopy {
            exists: true,
            url: Some(url.clone()),
            can_trash: true,
            why: None,
            in_drive_trash: false,
        },
        Ok(Some(_)) => cannot("VXScribe has only the narrow Drive permission: it can trash only what it created with this sign-in, and Drive does not let it trash this folder.".into()),
        Ok(None) => cannot("VXScribe has only the narrow Drive permission, so it sees only what it created with this sign-in, and Drive does not show it this folder (an older version may have made it, or it was already deleted).".into()),
        Err(err) => cannot(format!("VXScribe could not check Google Drive just now ({err}), so it leaves the Drive copy alone.")),
    }
}

#[derive(Debug, Serialize)]
pub struct Deleted {
    /// Where each local file or folder now sits in the system trash.
    pub trashed: Vec<PathBuf>,
    /// `"trashed"`, `"kept"` or `"none"` (there was no Drive copy).
    pub drive: &'static str,
}

/// One thing a delete removes, in the order it removes them.
enum Step {
    Drive {
        account: ConnectedAccount,
        folder_id: String,
        url: String,
        /// Already in Drive's trash (an earlier press, or by hand): only its INDEX.md line is left.
        in_trash: bool,
    },
    LocalIndex(PathBuf, String),
    Folder(PathBuf, String),
    File(PathBuf),
    /// The browser session's live folder (its audio spool and live transcript files).
    Live(PathBuf),
}

impl Step {
    fn label(&self) -> String {
        match self {
            Step::Drive { in_trash: true, .. } => "its line in Drive's INDEX.md".into(),
            Step::Drive { .. } => {
                "the Drive copy (to Drive's trash, and its line in Drive's INDEX.md)".into()
            }
            Step::LocalIndex(..) => "its line in this computer's INDEX.md".into(),
            Step::Folder(_, name) => {
                format!("the meeting folder \"{name}\" (to this computer's trash)")
            }
            Step::File(path) => format!(
                "the recording {} (to this computer's trash)",
                path.file_name().unwrap_or_default().to_string_lossy()
            ),
            Step::Live(_) => "its live transcript files (to this computer's trash)".into(),
        }
    }
}

/// A trash rename across disks fails with EXDEV; say it in words.
fn plain(err: std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::CrossesDevices {
        "it is on a different disk from the trash folder, so it was left where it is".into()
    } else {
        err.to_string()
    }
}

/// Every step tolerates "already gone", so pressing Delete again finishes a half-done delete.
/// Before the first step the meeting's jobs are dropped and it is marked, atomically, so no
/// worker can claim it and nothing can queue it again. A step that fails stops the delete; the
/// error (also saved on the meeting) says exactly what was removed and what is still there.
pub async fn delete_meeting(
    state: &AppState,
    drive: &dyn DrivePublisher,
    id: Uuid,
    trash_drive: bool,
) -> VxResult<Deleted> {
    let mut m = state
        .db
        .get_meeting(id)?
        .ok_or_else(|| VxError::NotFound(format!("meeting {id}")))?;
    if m.status == MeetingStatus::Recording || state.capturer.active_session().await == Some(id) {
        return Err(VxError::Refused(
            "This meeting is still recording. Stop the recording first.".into(),
        ));
    }
    let busy = || {
        VxError::Refused(
            "This meeting is being processed right now. Try again when this step finishes.".into(),
        )
    };
    let mut steps = Vec::new();
    let mut drive_outcome = "none";
    if let (Some(folder_id), Some(url)) = (m.drive_folder_id.clone(), m.drive_folder_url.clone()) {
        drive_outcome = "kept";
        let copy = drive_copy(state, drive, &m).await;
        // Drive will not let us trash it: refuse before anything changes.
        if trash_drive && copy.exists && !copy.can_trash {
            let why = copy.why.unwrap_or_default();
            return Err(VxError::Refused(format!("Nothing was deleted. {why}")));
        }
        let wanted = (trash_drive && copy.exists) || copy.in_drive_trash;
        if let (true, Some(account)) = (wanted, drive_account(state, &m)) {
            steps.push(Step::Drive {
                account,
                folder_id,
                url,
                in_trash: copy.in_drive_trash,
            });
        }
    }
    // Same root as `Pipeline::meetings_root`.
    let root = state.paths.data_dir.join("meetings");
    if let Some(name) = m
        .folder_name
        .clone()
        .filter(|n| !n.is_empty() && !n.contains(['/', '\\']) && !n.starts_with('.'))
    {
        steps.push(Step::LocalIndex(root.clone(), name.clone()));
        let dir = root.join(&name);
        let ours = std::fs::read_to_string(dir.join(".vxscribe_meeting_id"))
            .is_ok_and(|s| s.trim() == id.to_string());
        if ours {
            steps.push(Step::Folder(dir, name));
        }
    }
    let recordings = &state.paths.recordings_dir;
    let audio = [
        m.audio_path.clone(),
        Some(recordings.join(format!(".{id}.pcm.partial"))),
    ];
    // Only files the app itself keeps in its recordings folder.
    for path in audio
        .into_iter()
        .flatten()
        .filter(|p| p.starts_with(recordings) && p.exists())
    {
        steps.push(Step::File(path));
    }
    // A browser (extension) session keeps its live transcript next to its audio spool, named by
    // the meeting id: a deleted meeting must not leave its words behind there.
    let live = state.paths.data_dir.join("live").join(id.to_string());
    if live.is_dir() {
        steps.push(Step::Live(live));
    }

    let note = "Delete did not finish (VXScribe stopped part way). Nothing will process this \
                meeting now; press Delete again to finish.";
    if !state.db.begin_meeting_delete(id, note)? {
        return Err(busy());
    }
    let trash = trash_dir(state);
    let mut trashed = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    let mut failure = None;
    let mut steps = steps.into_iter();
    for step in steps.by_ref() {
        let label = step.label();
        let result = match &step {
            Step::Drive {
                account,
                folder_id,
                url,
                ..
            } => match drive.trash_meeting_folder(account, folder_id, url).await {
                Ok(()) => {
                    drive_outcome = "trashed";
                    Ok(())
                }
                Err(err) => Err(
                    match drive.meeting_folder_status(account, folder_id).await {
                        Ok(Some(s)) if s.trashed => {
                            drive_outcome = "trashed";
                            removed.push("the Drive copy (now in Drive's trash)".into());
                            format!("its line in Drive's INDEX.md was not removed ({err})")
                        }
                        Ok(_) => format!("the Drive copy was not moved to Drive's trash ({err})"),
                        Err(_) => format!(
                            "VXScribe could not tell whether the Drive copy reached Drive's trash ({err})"
                        ),
                    },
                ),
            },
            Step::LocalIndex(root, name) => vx_cloud::remove_local_index_entry(root, name)
                .map_err(|e| format!("its line in this computer's INDEX.md was not removed ({e})")),
            Step::Folder(path, _) | Step::File(path) | Step::Live(path) => {
                move_to_trash(&trash, path)
                    .map(|t| trashed.push(t))
                    .map_err(|e| {
                        let what = match &step {
                            Step::Folder(_, name) => format!("the meeting folder \"{name}\""),
                            Step::Live(_) => "its live transcript files".into(),
                            _ => format!(
                                "the recording {}",
                                path.file_name().unwrap_or_default().to_string_lossy()
                            ),
                        };
                        format!("{what} could not be moved to the trash ({})", plain(e))
                    })
            }
        };
        match result {
            Ok(()) => removed.push(label),
            Err(why) => {
                failure = Some(why);
                break;
            }
        }
    }
    if let Some(why) = failure {
        let mut left: Vec<String> = steps.map(|s| s.label()).collect();
        left.push("the meeting in the list".into());
        let removed = if removed.is_empty() {
            "nothing".into()
        } else {
            removed.join(", ")
        };
        let message = format!(
            "Delete did not finish: {why}. Removed: {removed}. Still here: {}. Nothing will \
             process this meeting now; press Delete again to finish.",
            left.join(", ")
        );
        m.error_message = Some(message.clone());
        m.updated_at = chrono::Utc::now();
        state.db.upsert_meeting(&m)?;
        tracing::warn!(meeting_id = %id, %message, "meeting delete stopped part way");
        return Err(VxError::Refused(message));
    }
    if !state.db.delete_meeting(id)? {
        return Err(busy());
    }
    tracing::info!(meeting_id = %id, drive = drive_outcome, items = trashed.len(), "meeting deleted; its files are in the trash");
    Ok(Deleted {
        trashed,
        drive: drive_outcome,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use chrono::Utc;
    use vx_core::{
        AccountProfile, AudioFormat, CloudAccountKind, DriveFolderStatus, JobKind, PublishBundle,
        PublishedMeetingLinks,
    };

    use super::*;
    use crate::test_support::test_state;

    const FOLDER: &str = "2026-11-25 Made-up standup";

    /// Drive that answers the folder status it is given and records trash calls.
    struct FakeDrive {
        status: Option<DriveFolderStatus>,
        trashed: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl DrivePublisher for FakeDrive {
        async fn publish_meeting(
            &self,
            _: &ConnectedAccount,
            _: &PublishBundle,
        ) -> VxResult<PublishedMeetingLinks> {
            unreachable!("delete never publishes")
        }
        async fn meeting_folder_status(
            &self,
            _: &ConnectedAccount,
            _: &str,
        ) -> VxResult<Option<DriveFolderStatus>> {
            Ok(self.status)
        }
        async fn trash_meeting_folder(
            &self,
            _: &ConnectedAccount,
            folder_id: &str,
            _: &str,
        ) -> VxResult<()> {
            self.trashed.lock().unwrap().push(folder_id.into());
            Ok(())
        }
    }

    fn drive(can_trash: bool) -> FakeDrive {
        FakeDrive {
            status: Some(DriveFolderStatus {
                trashed: false,
                can_trash,
            }),
            trashed: Mutex::default(),
        }
    }

    /// A finished made-up meeting: local folder, audio, INDEX.md line, a queued job.
    fn finished_meeting(state: &AppState) -> MeetingRecord {
        let id = Uuid::new_v4();
        let mut m = crate::recording::new_meeting(
            id,
            "Made-up standup".into(),
            "desktop".into(),
            AccountProfile::Personal,
            Utc::now(),
        );
        m.status = MeetingStatus::Completed;
        m.folder_name = Some(FOLDER.into());
        let recordings = &state.paths.recordings_dir;
        std::fs::create_dir_all(recordings).unwrap();
        let audio = recordings.join(format!("{id}.flac"));
        std::fs::write(&audio, b"made-up audio").unwrap();
        m.audio_path = Some(audio);
        m.audio_format = Some(AudioFormat::Flac);
        let root = state.paths.data_dir.join("meetings");
        let dir = root.join(FOLDER);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".vxscribe_meeting_id"), id.to_string()).unwrap();
        std::fs::write(dir.join("01_Summary_and_Notes.md"), "# Notes").unwrap();
        std::fs::write(
            root.join("INDEX.md"),
            "# VXScribe Meetings\n\n- [2026-11-25 Made-up standup](./2026-11-25%20Made-up%20standup/)\n- [2026-11-20 Other](./2026-11-20%20Other/)\n",
        )
        .unwrap();
        state.db.upsert_meeting(&m).unwrap();
        crate::pipeline::enqueue(&state.db, id, JobKind::Summarize, "{}".into()).unwrap();
        m
    }

    fn on_drive(state: &AppState, m: &mut MeetingRecord) {
        let account = ConnectedAccount {
            id: Uuid::new_v4(),
            label: "Made-up".into(),
            email: "made-up@example.com".into(),
            kind: CloudAccountKind::GooglePersonal,
            profile: AccountProfile::Personal,
            drive_root_folder_id: None,
            drive_root_folder_name: None,
            calendar_enabled: false,
            drive_enabled: true,
            mail_invite_lookup_enabled: false,
            connected_at: Utc::now(),
        };
        state.db.upsert_account(&account).unwrap();
        m.target_account_id = Some(account.id);
        m.drive_folder_id = Some("MEET".into());
        m.drive_folder_url = Some("https://drive.google.com/drive/folders/MEET".into());
        state.db.upsert_meeting(m).unwrap();
    }

    #[tokio::test]
    async fn delete_moves_the_folder_and_audio_to_the_trash_and_forgets_the_meeting() {
        let (state, root) = test_state();
        let m = finished_meeting(&state);
        let trash = trash_dir(&state);
        assert_eq!(
            trash,
            root.join("Trash"),
            "never the real ~/.local/share/Trash"
        );

        let done = delete_meeting(&state, &drive(true), m.id, false)
            .await
            .unwrap();
        assert_eq!(done.drive, "none");
        assert!(state.db.get_meeting(m.id).unwrap().is_none());
        assert!(
            state.db.claim_next_job().unwrap().is_none(),
            "its job is gone"
        );
        let meetings = state.paths.data_dir.join("meetings");
        assert!(!meetings.join(FOLDER).exists());
        assert!(!m.audio_path.as_ref().unwrap().exists());
        let kept = trash.join("files").join(FOLDER);
        assert_eq!(
            std::fs::read_to_string(kept.join("01_Summary_and_Notes.md")).unwrap(),
            "# Notes"
        );
        let info = std::fs::read_to_string(trash.join(format!("info/{FOLDER}.trashinfo"))).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath=/"), "{info}");
        assert!(
            info.contains("2026-11-25%20Made-up%20standup\nDeletionDate="),
            "{info}"
        );
        let audio_name = format!("{}.flac", m.id);
        assert_eq!(
            std::fs::read(trash.join("files").join(&audio_name)).unwrap(),
            b"made-up audio"
        );
        assert!(trash.join(format!("info/{audio_name}.trashinfo")).exists());
        let index = std::fs::read_to_string(meetings.join("INDEX.md")).unwrap();
        assert!(!index.contains("Made-up"), "{index}");
        assert!(index.contains("2026-11-20 Other"), "{index}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn delete_takes_a_browser_sessions_live_transcript_files_too() {
        let (state, root) = test_state();
        let m = finished_meeting(&state);
        let live = state.paths.data_dir.join("live").join(m.id.to_string());
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(
            live.join("transcript.md"),
            "**[00:01] Chris:** made-up words",
        )
        .unwrap();
        std::fs::write(live.join("finals.jsonl"), "{}").unwrap();

        delete_meeting(&state, &drive(true), m.id, false)
            .await
            .unwrap();
        assert!(!live.exists(), "the live folder is gone");
        let kept = trash_dir(&state).join("files").join(m.id.to_string());
        assert_eq!(
            std::fs::read_to_string(kept.join("transcript.md")).unwrap(),
            "**[00:01] Chris:** made-up words"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn delete_waits_while_a_job_is_running_and_changes_nothing() {
        let (state, root) = test_state();
        let m = finished_meeting(&state);
        let _running = state.db.claim_next_job().unwrap().unwrap();
        let err = delete_meeting(&state, &drive(true), m.id, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("being processed"), "{err}");
        assert!(state.db.get_meeting(m.id).is_ok_and(|m| m.is_some()));
        assert!(state.paths.data_dir.join("meetings").join(FOLDER).exists());
        assert!(m.audio_path.unwrap().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn the_drive_copy_goes_to_drives_trash_only_when_asked_and_allowed() {
        let (state, root) = test_state();
        // Asked, and this sign-in created it: Drive's trash.
        let mut m = finished_meeting(&state);
        on_drive(&state, &mut m);
        let fake = drive(true);
        let copy = drive_copy(&state, &fake, &m).await;
        assert!(copy.exists && copy.can_trash, "{copy:?}");
        let done = delete_meeting(&state, &fake, m.id, true).await.unwrap();
        assert_eq!(done.drive, "trashed");
        assert_eq!(*fake.trashed.lock().unwrap(), ["MEET"]);

        // Not asked: the Drive copy is kept.
        let mut m = finished_meeting(&state);
        on_drive(&state, &mut m);
        let fake = drive(true);
        let done = delete_meeting(&state, &fake, m.id, false).await.unwrap();
        assert_eq!(done.drive, "kept");
        assert!(fake.trashed.lock().unwrap().is_empty());

        // Asked, but the narrow permission does not reach it: say so, delete nothing.
        for fake in [
            drive(false),
            FakeDrive {
                status: None,
                trashed: Mutex::default(),
            },
        ] {
            let mut m = finished_meeting(&state);
            on_drive(&state, &mut m);
            let copy = drive_copy(&state, &fake, &m).await;
            let why = copy.why.clone().unwrap();
            assert!(
                copy.exists && !copy.can_trash && why.contains("narrow Drive permission"),
                "{why}"
            );
            assert!(
                why.contains("https://drive.google.com/drive/folders/MEET"),
                "{why}"
            );
            let err = delete_meeting(&state, &fake, m.id, true).await.unwrap_err();
            assert!(err.to_string().contains("Nothing was deleted"), "{err}");
            assert!(state.db.get_meeting(m.id).unwrap().is_some());
            assert!(m.audio_path.unwrap().exists());
            assert!(fake.trashed.lock().unwrap().is_empty());
            let _ = state.db.delete_meeting(m.id);
            let _ = std::fs::remove_dir_all(state.paths.data_dir.join("meetings").join(FOLDER));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Folder trashed by the first call, but its INDEX.md edit fails once.
    #[derive(Default)]
    struct IndexFailsOnce {
        trashed: Mutex<bool>,
        calls: Mutex<u32>,
    }

    #[async_trait]
    impl DrivePublisher for IndexFailsOnce {
        async fn publish_meeting(
            &self,
            _: &ConnectedAccount,
            _: &PublishBundle,
        ) -> VxResult<PublishedMeetingLinks> {
            unreachable!("delete never publishes")
        }
        async fn meeting_folder_status(
            &self,
            _: &ConnectedAccount,
            _: &str,
        ) -> VxResult<Option<DriveFolderStatus>> {
            Ok(Some(DriveFolderStatus {
                trashed: *self.trashed.lock().unwrap(),
                can_trash: true,
            }))
        }
        async fn trash_meeting_folder(
            &self,
            _: &ConnectedAccount,
            _: &str,
            _: &str,
        ) -> VxResult<()> {
            *self.trashed.lock().unwrap() = true;
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                return Err(VxError::Cloud {
                    service: "google_drive".into(),
                    detail: "INDEX.md upload failed".into(),
                });
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_drive_index_failure_says_what_was_removed_and_a_second_press_finishes() {
        let (state, root) = test_state();
        let mut m = finished_meeting(&state);
        on_drive(&state, &mut m);
        let fake = IndexFailsOnce::default();
        let err = delete_meeting(&state, &fake, m.id, true)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("Delete did not finish"), "{err}");
        assert!(
            err.contains("its line in Drive's INDEX.md was not removed (")
                && err.contains("Removed: the Drive copy (now in Drive's trash)."),
            "{err}"
        );
        assert!(
            err.contains(&format!("the meeting folder \"{FOLDER}\""))
                && err.contains("Still here:"),
            "{err}"
        );
        // The same words stay on the meeting; nothing local moved; nothing can queue it.
        let kept = state.db.get_meeting(m.id).unwrap().unwrap();
        assert_eq!(kept.error_message.as_deref(), Some(err.as_str()));
        assert!(m.audio_path.as_ref().unwrap().exists());
        assert!(state.paths.data_dir.join("meetings").join(FOLDER).exists());
        assert!(state.db.claim_next_job().unwrap().is_none());
        assert!(
            crate::pipeline::enqueue(&state.db, m.id, JobKind::Summarize, "{}".into()).is_err()
        );

        // The page no longer offers the Drive box (the copy is in Drive's trash): no ?drive=trash.
        let done = delete_meeting(&state, &fake, m.id, false).await.unwrap();
        assert_eq!(done.drive, "trashed");
        assert_eq!(
            *fake.calls.lock().unwrap(),
            2,
            "the second press cleans Drive's INDEX.md"
        );
        assert!(state.db.get_meeting(m.id).unwrap().is_none());
        assert!(!m.audio_path.unwrap().exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_local_step_that_fails_is_reported_and_a_second_press_finishes() {
        use std::os::unix::fs::PermissionsExt;
        let (state, root) = test_state();
        let m = finished_meeting(&state);
        let recordings = state.paths.recordings_dir.clone();
        // The recording cannot be moved out of a read-only folder.
        std::fs::set_permissions(&recordings, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = delete_meeting(&state, &drive(true), m.id, false)
            .await
            .unwrap_err()
            .to_string();
        std::fs::set_permissions(&recordings, std::fs::Permissions::from_mode(0o755)).unwrap();
        let audio_name = format!("{}.flac", m.id);
        assert!(err.starts_with("Delete did not finish"), "{err}");
        assert!(
            err.contains(&format!(
                "the recording {audio_name} could not be moved to the trash ("
            )),
            "{err}"
        );
        assert!(
            err.contains("Removed: its line in this computer's INDEX.md, the meeting folder")
                && err.contains("Still here: the meeting in the list."),
            "{err}"
        );
        assert!(!state.paths.data_dir.join("meetings").join(FOLDER).exists());
        assert!(m.audio_path.as_ref().unwrap().exists());
        assert!(state.db.get_meeting(m.id).unwrap().is_some());

        let done = delete_meeting(&state, &drive(true), m.id, false)
            .await
            .unwrap();
        assert_eq!(done.trashed.len(), 1, "only the recording was left");
        assert!(state.db.get_meeting(m.id).unwrap().is_none());
        assert!(trash_dir(&state).join("files").join(&audio_name).exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_trash_move_across_disks_is_said_in_words() {
        let exdev = std::io::Error::from_raw_os_error(18);
        assert!(plain(exdev).contains("different disk from the trash folder"));
    }

    /// A worker polls the queue while the delete is moving files.
    struct ClaimsMidDelete {
        state: std::sync::Arc<AppState>,
        claimed: Mutex<Option<bool>>,
        requeued: Mutex<Option<bool>>,
    }

    #[async_trait]
    impl DrivePublisher for ClaimsMidDelete {
        async fn publish_meeting(
            &self,
            _: &ConnectedAccount,
            _: &PublishBundle,
        ) -> VxResult<PublishedMeetingLinks> {
            unreachable!("delete never publishes")
        }
        async fn meeting_folder_status(
            &self,
            _: &ConnectedAccount,
            _: &str,
        ) -> VxResult<Option<DriveFolderStatus>> {
            Ok(Some(DriveFolderStatus {
                trashed: false,
                can_trash: true,
            }))
        }
        async fn trash_meeting_folder(
            &self,
            _: &ConnectedAccount,
            _: &str,
            _: &str,
        ) -> VxResult<()> {
            let job = self.state.db.claim_next_job().unwrap();
            *self.claimed.lock().unwrap() = Some(job.is_some());
            let id = self.state.db.list_meetings(10).unwrap()[0].id;
            let again =
                crate::pipeline::enqueue(&self.state.db, id, JobKind::Summarize, "{}".into());
            *self.requeued.lock().unwrap() = Some(again.is_ok());
            Ok(())
        }
    }

    #[tokio::test]
    async fn no_worker_can_claim_or_queue_a_meeting_while_it_is_being_deleted() {
        let (state, root) = test_state();
        let mut m = finished_meeting(&state);
        on_drive(&state, &mut m);
        let fake = ClaimsMidDelete {
            state: state.clone(),
            claimed: Mutex::default(),
            requeued: Mutex::default(),
        };
        let done = delete_meeting(&state, &fake, m.id, true).await;
        assert_eq!(
            *fake.claimed.lock().unwrap(),
            Some(false),
            "a worker claimed its job mid-delete"
        );
        assert_eq!(
            *fake.requeued.lock().unwrap(),
            Some(false),
            "it was queued again mid-delete"
        );
        assert_eq!(done.unwrap().drive, "trashed");
        assert!(state.db.get_meeting(m.id).unwrap().is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}
