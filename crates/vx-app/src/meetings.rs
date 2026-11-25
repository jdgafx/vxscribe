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
        };
    };
    let cannot = |why: String| DriveCopy {
        exists: true,
        url: Some(url.clone()),
        can_trash: false,
        why: Some(format!(
            "{why} To remove it, delete it in Drive yourself: {url}"
        )),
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
        },
        Ok(Some(s)) if s.can_trash => DriveCopy {
            exists: true,
            url: Some(url.clone()),
            can_trash: true,
            why: None,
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

/// Every step tolerates "already gone", so pressing Delete again finishes a half-done delete.
pub async fn delete_meeting(
    state: &AppState,
    drive: &dyn DrivePublisher,
    id: Uuid,
    trash_drive: bool,
) -> VxResult<Deleted> {
    let m = state
        .db
        .get_meeting(id)?
        .ok_or_else(|| VxError::NotFound(format!("meeting {id}")))?;
    if m.status == MeetingStatus::Recording || state.capturer.active_session().await == Some(id) {
        return Err(VxError::InvalidInput(
            "This meeting is still recording. Stop the recording first.".into(),
        ));
    }
    let busy = || {
        VxError::InvalidInput(
            "This meeting is being processed right now. Try again when this step finishes.".into(),
        )
    };
    if state.db.meeting_job_running(id)? {
        return Err(busy());
    }
    // Drive first: if its copy cannot be trashed, nothing here changes.
    let mut drive_outcome = if m.drive_folder_url.is_some() {
        "kept"
    } else {
        "none"
    };
    if trash_drive && m.drive_folder_url.is_some() {
        let copy = drive_copy(state, drive, &m).await;
        if copy.exists && !copy.can_trash {
            let why = copy.why.unwrap_or_default();
            return Err(VxError::InvalidInput(format!("Nothing was deleted. {why}")));
        }
        if let (true, Some(account), Some(folder_id), Some(url)) = (
            copy.exists,
            drive_account(state, &m),
            m.drive_folder_id.as_deref(),
            m.drive_folder_url.as_deref(),
        ) {
            drive
                .trash_meeting_folder(&account, folder_id, url)
                .await
                .map_err(|err| {
                    VxError::InvalidInput(format!(
                        "Nothing was deleted: moving the Drive copy to Drive's trash failed ({err})."
                    ))
                })?;
        }
        drive_outcome = "trashed";
    }
    let trash = trash_dir(state);
    let mut trashed = Vec::new();
    // Same root as `Pipeline::meetings_root`.
    let root = state.paths.data_dir.join("meetings");
    if let Some(name) = m
        .folder_name
        .as_deref()
        .filter(|n| !n.is_empty() && !n.contains(['/', '\\']) && !n.starts_with('.'))
    {
        vx_cloud::remove_local_index_entry(&root, name)?;
        let dir = root.join(name);
        let ours = std::fs::read_to_string(dir.join(".vxscribe_meeting_id"))
            .is_ok_and(|s| s.trim() == id.to_string());
        if ours {
            trashed.push(move_to_trash(&trash, &dir)?);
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
        trashed.push(move_to_trash(&trash, &path)?);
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
}
