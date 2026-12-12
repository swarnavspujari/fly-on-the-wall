//! Meetings: the bridge between a note, its recording, and (from M3) its
//! transcript. Recording paths are stored relative to the data dir; the
//! folder they share (`recordings/<date> <title>/`) is the meeting's home on
//! disk and also holds the transcript mirrors.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use fly_core::{Attendee, Meeting, RecordingRef};
use rusqlite::OptionalExtension;

use crate::folders::parse_ts;
use crate::{naming, Result, Storage, StorageError};

/// Filters for [`Storage::list_meetings_filtered`]; `None` fields don't
/// constrain.
#[derive(Debug, Default, Clone)]
pub struct MeetingFilter {
    /// Started at/after.
    pub since: Option<DateTime<Utc>>,
    /// Started at/before.
    pub until: Option<DateTime<Utc>>,
    /// The meeting's note is filed directly in this folder.
    pub folder_id: Option<String>,
    /// Drop keep-local meetings (own flag, a sibling meeting's flag, or a
    /// local-only folder chain) BEFORE the limit.
    pub exclude_keep_local: bool,
    pub limit: usize,
}

/// The data-dir-relative folder holding a meeting's recording files (the
/// parent shared by the paths in `recording_json`).
pub fn recording_dir_rel(rec: &RecordingRef) -> Option<String> {
    let path = rec
        .mic_path
        .as_ref()
        .or(rec.system_path.as_ref())
        .or(rec.mixed_path.as_ref())?;
    path.rsplit_once('/').map(|(dir, _)| dir.to_string())
}

/// Settings-key prefix of a staged media import's file list
/// (`import.staged.<meeting_id>`, written by the app's import commands until
/// the meeting has a transcript). Its paths point into the meeting folder.
pub const IMPORT_STAGED_PREFIX: &str = "import.staged.";

/// Resolve a data-dir-relative recordings folder for a recursive delete, or
/// `None` when it isn't strictly `recordings/<folder>[/…]` inside the data
/// dir. Recording paths can come from a `manifest.json` copied in from
/// elsewhere, so an absolute path or `..` must never steer `remove_dir_all`
/// outside the app's own recordings tree.
pub fn contained_recordings_dir(
    data_dir: &std::path::Path,
    rel: &str,
) -> Option<std::path::PathBuf> {
    crate::safe_path::contained(data_dir, rel, &["recordings"], 2)
}

impl Storage {
    /// Create a meeting attached to a note and point the note back at it.
    /// Attendees at creation come from the calendar (or nowhere), so the
    /// list starts unconfirmed.
    pub fn create_meeting(
        &self,
        title: &str,
        note_id: &str,
        attendees: &[Attendee],
    ) -> Result<Meeting> {
        let meeting = Meeting {
            id: fly_core::new_id(),
            title: title.to_string(),
            note_id: note_id.to_string(),
            attendees: attendees.to_vec(),
            attendees_confirmed: false,
            started_at: Utc::now(),
            ended_at: None,
            recording: None,
        };
        self.conn.execute(
            "INSERT INTO meetings (id, title, note_id, attendees_json, started_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                &meeting.id,
                &meeting.title,
                &meeting.note_id,
                serde_json::to_string(&meeting.attendees)?,
                meeting.started_at.to_rfc3339(),
            ),
        )?;
        self.conn.execute(
            "UPDATE notes SET meeting_id = ?1 WHERE id = ?2",
            (&meeting.id, note_id),
        )?;
        // re-recording into a "keep local" note stays local
        self.inherit_keep_local(&meeting.id, note_id)?;
        Ok(meeting)
    }

    /// Replace a meeting's attendee list post-creation (the attendee editor's
    /// Save). Saving is the user's confirmation, so the confirmed flag is set
    /// — from then on the attendee count may drive diarization.
    pub fn update_attendees(&self, id: &str, attendees: &[Attendee]) -> Result<Meeting> {
        let n = self.conn.execute(
            "UPDATE meetings SET attendees_json = ?1, attendees_confirmed = 1 WHERE id = ?2",
            (serde_json::to_string(&attendees)?, id),
        )?;
        if n == 0 {
            return Err(StorageError::NotFound(format!("meeting {id}")));
        }
        // the attendee list travels in the portable manifest
        self.refresh_recording_manifest(id)?;
        self.get_meeting(id)
    }

    /// Remove a meeting and everything derived from it: the transcript row
    /// (raw + cleaned, FTS, embedding chunks), extracted items, its
    /// transcription job, the meeting row, and the recordings folder on
    /// disk (which also holds the transcript mirrors). Used when the owning
    /// note is deleted — a meeting must not survive as an orphan.
    pub fn purge_meeting(&self, id: &str) -> Result<()> {
        // resolve the on-disk folder before the row disappears
        let rec_dir = self
            .get_meeting(id)
            .ok()
            .and_then(|m| m.recording)
            .and_then(|r| recording_dir_rel(&r));
        // All-or-nothing, so a crash can't strand transcript text or extracted
        // items for a meeting that no longer exists.
        let tx = self.conn.unchecked_transaction()?;
        self.conn
            .execute("DELETE FROM transcripts WHERE meeting_id = ?1", [id])?;
        self.conn
            .execute("DELETE FROM transcripts_fts WHERE meeting_id = ?1", [id])?;
        self.delete_chunks("transcript", id)?;
        self.conn
            .execute("DELETE FROM meeting_items WHERE meeting_id = ?1", [id])?;
        self.conn
            .execute("DELETE FROM transcription_jobs WHERE meeting_id = ?1", [id])?;
        self.conn
            .execute("DELETE FROM meetings WHERE id = ?1", [id])?;
        tx.commit()?;
        self.checkpoint_after_delete();
        // derived audio + partial transcripts of a meeting that's gone
        self.remove_meeting_scratch(id);
        if let Some(rel) = rec_dir {
            let Some(dir) = contained_recordings_dir(&self.data_dir, &rel) else {
                tracing::warn!(meeting_id = %id, "refusing to delete a folder outside recordings/");
                return Ok(());
            };
            // best-effort: a locked file only strands the folder, never the delete
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(meeting_id = %id, error = %e, "could not remove recordings folder");
                }
            }
        }
        Ok(())
    }

    /// Mark a meeting finished and store its recording.
    pub fn end_meeting(&self, id: &str, recording: &RecordingRef) -> Result<Meeting> {
        let n = self.conn.execute(
            "UPDATE meetings SET ended_at = ?1, recording_json = ?2 WHERE id = ?3",
            (
                Utc::now().to_rfc3339(),
                serde_json::to_string(recording)?,
                id,
            ),
        )?;
        if n == 0 {
            return Err(StorageError::NotFound(format!("meeting {id}")));
        }
        self.get_meeting(id)
    }

    /// Set a meeting's start date/time (the note header's date editor).
    /// Length is preserved: `ended_at` shifts by the same delta. The date is
    /// then re-mirrored everywhere it already lives: the date-prefixed
    /// `recordings/<date> <title>/` folder is renamed (best-effort, same
    /// policy as title renames) and the folder's `recording.manifest.json`
    /// is rewritten so self-heal on another machine resurrects the meeting
    /// under the edited date.
    pub fn set_meeting_started_at(&self, id: &str, started_at: DateTime<Utc>) -> Result<Meeting> {
        let old = self.get_meeting(id)?;
        let delta = started_at - old.started_at;
        let ended_at = old.ended_at.map(|e| e + delta);
        self.conn.execute(
            "UPDATE meetings SET started_at = ?1, ended_at = ?2 WHERE id = ?3",
            (
                started_at.to_rfc3339(),
                ended_at.map(|e| e.to_rfc3339()),
                id,
            ),
        )?;
        if old.recording.is_some() {
            // Folders carry the note's title (the title-edit policy); the
            // rename pass re-derives each folder name from the meeting's
            // (now updated) started_at, so it moves date prefixes too.
            let title = self
                .get_note(&old.note_id)
                .map(|n| n.title)
                .unwrap_or(old.title.clone());
            self.rename_meeting_dirs_for_note(&old.note_id, &title)?;
            self.refresh_recording_manifest(id)?;
        }
        self.get_meeting(id)
    }

    /// Rewrite a meeting's `recording.manifest.json` from its current rows
    /// (full v2 payload: exact dates, attendees, folder path), so edits made
    /// after the recording stopped port to another machine.
    pub(crate) fn refresh_recording_manifest(&self, id: &str) -> Result<()> {
        let meeting = self.get_meeting(id)?;
        let Some(manifest) = self.build_portable_manifest(&meeting) else {
            return Ok(());
        };
        let Some(rel) = recording_dir_rel(&manifest.recording) else {
            return Ok(());
        };
        // Same guard as the startup backfill: a row healed by an older build
        // may carry unrebased paths — never write outside `recordings/`.
        let Some(dir) = contained_recordings_dir(&self.data_dir, &rel) else {
            return Ok(());
        };
        if !dir.is_dir() {
            return Ok(());
        }
        crate::recovery::write_recording_manifest(&dir, &manifest)?;
        Ok(())
    }

    /// The spoken language chosen for this meeting; `None` when it follows the
    /// default in Settings.
    pub fn meeting_language(&self, id: &str) -> Result<Option<String>> {
        self.conn
            .query_row("SELECT language FROM meetings WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("meeting {id}")))
    }

    /// Set the meeting's spoken language (`None`: follow the default). Its
    /// manifest carries it, so a copied folder keeps it.
    pub fn set_meeting_language(&self, id: &str, language: Option<&str>) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE meetings SET language = ?1 WHERE id = ?2",
            (language, id),
        )?;
        if n == 0 {
            return Err(StorageError::NotFound(format!("meeting {id}")));
        }
        if let Err(e) = self.refresh_recording_manifest(id) {
            tracing::warn!(meeting_id = id, error = %e, "couldn't refresh a meeting's manifest");
        }
        Ok(())
    }

    /// Rewrite the manifest of every recorded meeting attached to these
    /// notes, after an edit that changes what a manifest carries (the note's
    /// title, the folder path it's filed under). The startup backfill only
    /// fills gaps, so edits reach the manifests here, when they happen.
    /// Best-effort like the folder rename: the edit itself is already in the
    /// database, and a failed write only leaves an older manifest behind.
    pub(crate) fn refresh_manifests_for_notes(&self, note_ids: &[String]) {
        for note_id in note_ids {
            let meetings = match self.meetings_for_note(note_id) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(note_id, error = %e, "couldn't list meetings to refresh manifests");
                    continue;
                }
            };
            for meeting in meetings.iter().filter(|m| m.recording.is_some()) {
                if let Err(e) = self.refresh_recording_manifest(&meeting.id) {
                    tracing::warn!(meeting_id = meeting.id, error = %e, "couldn't refresh a meeting's manifest");
                }
            }
        }
    }

    pub fn get_meeting(&self, id: &str) -> Result<Meeting> {
        self.conn
            .query_row(
                "SELECT id, title, note_id, attendees_json, started_at, ended_at, recording_json, attendees_confirmed
                 FROM meetings WHERE id = ?1",
                [id],
                row_to_meeting,
            )
            .optional()?
            .ok_or_else(|| StorageError::NotFound(format!("meeting {id}")))
    }

    pub fn get_meeting_for_note(&self, note_id: &str) -> Result<Option<Meeting>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, title, note_id, attendees_json, started_at, ended_at, recording_json, attendees_confirmed
                 FROM meetings WHERE note_id = ?1 ORDER BY started_at DESC LIMIT 1",
                [note_id],
                row_to_meeting,
            )
            .optional()?)
    }

    /// Meetings newest first, filtered inside the query (see
    /// [`MeetingFilter`]). Under `exclude_keep_local` a meeting whose note
    /// row is missing is dropped: its privacy can't be checked.
    pub fn list_meetings_filtered(&self, filter: &MeetingFilter) -> Result<Vec<Meeting>> {
        let (cte, not_local) = if filter.exclude_keep_local {
            (
                crate::privacy::KEEP_LOCAL_CTE,
                " AND n.id IS NOT NULL AND m.note_id NOT IN (SELECT id FROM local_notes)",
            )
        } else {
            ("", "")
        };
        let mut stmt = self.conn.prepare(&format!(
            "{cte}SELECT m.id, m.title, m.note_id, m.attendees_json, m.started_at, m.ended_at,
                    m.recording_json, m.attendees_confirmed
               FROM meetings m LEFT JOIN notes n ON n.id = m.note_id
              WHERE (?1 IS NULL OR m.started_at >= ?1)
                AND (?2 IS NULL OR m.started_at <= ?2)
                AND (?3 IS NULL OR n.folder_id = ?3){not_local}
              ORDER BY m.started_at DESC LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            rusqlite::params![
                filter.since.map(|t| t.to_rfc3339()),
                filter.until.map(|t| t.to_rfc3339()),
                filter.folder_id.as_deref(),
                filter.limit.max(1) as i64
            ],
            row_to_meeting,
        )?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// All meetings attached to a note, oldest first.
    pub fn meetings_for_note(&self, note_id: &str) -> Result<Vec<Meeting>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, note_id, attendees_json, started_at, ended_at, recording_json, attendees_confirmed
             FROM meetings WHERE note_id = ?1 ORDER BY started_at",
        )?;
        let rows = stmt.query_map([note_id], row_to_meeting)?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Allocate (and create, reserving the name) the disk folder for a
    /// meeting's artifacts: `recordings/<date> <title>/`, deduped when two
    /// same-day meetings share a title. Callers put recordings inside it;
    /// the relative paths stored in `recording_json` are what ties the
    /// meeting to the folder afterwards.
    pub fn allocate_meeting_dir(&self, title: &str, started_at: DateTime<Utc>) -> Result<PathBuf> {
        let base = naming::disk_label(started_at, title);
        let dir = naming::unique_path(&self.data_dir.join("recordings"), &base, "", &|_| false);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Point the note's attachments that sit directly in `old_rel` (a renamed
    /// meeting folder) at `new_rel`. Attachments aren't in the note's
    /// mirrors, so only the row changes.
    fn rebase_note_attachments(&self, note_id: &str, old_rel: &str, new_rel: &str) -> Result<()> {
        let Ok(note) = self.get_note(note_id) else {
            return Ok(());
        };
        let prefix = format!("{old_rel}/");
        let mut changed = false;
        let attachments: Vec<fly_core::Attachment> = note
            .attachments
            .into_iter()
            .map(|mut a| {
                if let Some(file) = a.rel_path.strip_prefix(&prefix) {
                    if !file.is_empty() && !file.contains('/') {
                        a.rel_path = format!("{new_rel}/{file}");
                        changed = true;
                    }
                }
                a
            })
            .collect();
        if changed {
            self.conn.execute(
                "UPDATE notes SET attachments_json = ?1 WHERE id = ?2",
                (serde_json::to_string(&attachments)?, note_id),
            )?;
        }
        Ok(())
    }

    /// Title-edit policy for meeting folders: renaming a note renames the
    /// folders of its meetings too — best-effort. A folder currently in use
    /// (active capture or a pipeline holding files open) fails to rename on
    /// Windows; we keep the old name and `recording_json` stays valid. A
    /// pipeline that raced a successful rename re-resolves paths from
    /// `recording_json` on its retry.
    pub(crate) fn rename_meeting_dirs_for_note(&self, note_id: &str, title: &str) -> Result<()> {
        for meeting in self.meetings_for_note(note_id)? {
            let Some(rec) = &meeting.recording else {
                continue;
            };
            // A staged media import lists its files by their paths inside
            // this folder until it's transcribed; renaming would strand them.
            // Keep the old name: the next title/date edit renames once the
            // import is done (its staged list is removed then).
            if self
                .get_setting(&format!("{IMPORT_STAGED_PREFIX}{}", meeting.id))?
                .is_some()
            {
                tracing::info!(
                    meeting_id = meeting.id,
                    "staged import pending; keeping the meeting folder's old name"
                );
                continue;
            }
            // A running pipeline captured absolute paths at start; renaming
            // under it invalidates hours of ASR. Keep the old name — the
            // next title/date edit renames once the job is over.
            if self
                .transcription_job(&meeting.id)?
                .is_some_and(|j| j.status == crate::jobs::JOB_RUNNING)
            {
                tracing::info!(
                    meeting_id = meeting.id,
                    "transcription running; keeping the meeting folder's old name"
                );
                continue;
            }
            // Recording compression works inside the folder; same policy.
            if self.meeting_folder_leased(&meeting.id) {
                tracing::info!(
                    meeting_id = meeting.id,
                    "recording compression running; keeping the meeting folder's old name"
                );
                continue;
            }
            let Some(old_rel) = recording_dir_rel(rec) else {
                continue;
            };
            let base = naming::disk_label(meeting.started_at, title);
            let old_name = Path::new(&old_rel)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if naming::already_labeled(&old_name, &base) {
                continue; // already carries this title
            }
            // Only ever rename a folder inside `recordings/`.
            let Some(old_abs) = contained_recordings_dir(&self.data_dir, &old_rel) else {
                continue;
            };
            if !old_abs.is_dir() {
                continue;
            }
            let new_abs =
                naming::unique_path(&self.data_dir.join("recordings"), &base, "", &|_| false);
            if let Err(e) = std::fs::rename(&old_abs, &new_abs) {
                tracing::warn!(
                    meeting_id = meeting.id,
                    error = %e,
                    "meeting folder busy; keeping its old name"
                );
                continue;
            }
            let new_rel = format!(
                "recordings/{}",
                new_abs.file_name().unwrap_or_default().to_string_lossy()
            );
            let rebase = |p: &Option<String>| {
                p.as_ref().map(|p| {
                    let file = p.rsplit('/').next().unwrap_or(p);
                    format!("{new_rel}/{file}")
                })
            };
            let updated = RecordingRef {
                mic_path: rebase(&rec.mic_path),
                system_path: rebase(&rec.system_path),
                mixed_path: rebase(&rec.mixed_path),
                playback_path: rebase(&rec.playback_path),
                duration_ms: rec.duration_ms,
            };
            self.conn.execute(
                "UPDATE meetings SET recording_json = ?1 WHERE id = ?2",
                (serde_json::to_string(&updated)?, &meeting.id),
            )?;
            // Files the note lists in place from this folder (imported
            // videos) move with it.
            self.rebase_note_attachments(&meeting.note_id, &old_rel, &new_rel)?;
            // The manifest inside the folder still carries the old relative
            // paths — rewrite it, or a post-rename resurrection resolves to
            // the folder's old (gone) name. Best-effort like the rename.
            if let Err(e) = self.refresh_recording_manifest(&meeting.id) {
                tracing::warn!(
                    meeting_id = meeting.id,
                    error = %e,
                    "renamed meeting folder but couldn't rewrite its manifest"
                );
            }
        }
        Ok(())
    }

    /// Meeting ids with a staged media import that hasn't transcribed yet: an
    /// `import.staged.<id>` setting and no transcript row. (The setting itself
    /// is only cleaned up lazily, when the note reopens after transcription.)
    /// These imports still need the app's media converter.
    pub fn staged_imports_waiting(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT substr(s.key, length(?1) + 1) FROM settings s
             WHERE substr(s.key, 1, length(?1)) = ?1
               AND NOT EXISTS (
                 SELECT 1 FROM transcripts t
                 WHERE t.meeting_id = substr(s.key, length(?1) + 1)
               )
             ORDER BY s.key",
        )?;
        let ids = stmt
            .query_map([IMPORT_STAGED_PREFIX], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(ids)
    }
}

pub(crate) fn row_to_meeting(r: &rusqlite::Row<'_>) -> rusqlite::Result<Meeting> {
    let attendees_json: String = r.get(3)?;
    let recording_json: Option<String> = r.get(6)?;
    Ok(Meeting {
        id: r.get(0)?,
        title: r.get(1)?,
        note_id: r.get(2)?,
        // Attendee's serde accepts both the legacy string form and the
        // struct form, so pre-feature rows parse without a data migration.
        attendees: serde_json::from_str(&attendees_json).unwrap_or_default(),
        attendees_confirmed: r.get::<_, i64>(7)? != 0,
        started_at: parse_ts(r.get::<_, String>(4)?),
        ended_at: r.get::<_, Option<String>>(5)?.map(parse_ts),
        recording: recording_json.and_then(|j| serde_json::from_str(&j).ok()),
    })
}

#[cfg(test)]
mod tests {
    use crate::test_storage;
    use fly_core::{Attendee, RecordingRef};

    /// Purging removes the meeting row, its transcript, its job, and the
    /// recordings folder on disk — nothing of the meeting survives the
    /// owning note's deletion.
    #[test]
    fn purge_meeting_removes_rows_and_the_recordings_folder() {
        let (dir, s) = test_storage();
        let note = s.create_note("Doomed", None).unwrap();
        let meeting = s.create_meeting("Doomed", &note.id, &[]).unwrap();
        let rec_dir = dir.path().join("recordings/doomed");
        std::fs::create_dir_all(&rec_dir).unwrap();
        std::fs::write(rec_dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        s.end_meeting(
            &meeting.id,
            &RecordingRef {
                mic_path: None,
                system_path: None,
                mixed_path: Some("recordings/doomed/recording.mixed.wav".into()),
                playback_path: None,
                duration_ms: 1000,
            },
        )
        .unwrap();
        s.save_transcript(&fly_core::Transcript {
            meeting_id: meeting.id.clone(),
            language: Some("en".into()),
            engine: "whisper.cpp".into(),
            segments: vec![],
            speakers: vec![],
        })
        .unwrap();
        s.enqueue_transcription(&meeting.id).unwrap();

        s.purge_meeting(&meeting.id).unwrap();

        assert!(s.get_meeting(&meeting.id).is_err(), "meeting row must go");
        assert!(s.get_transcript(&meeting.id).unwrap().is_none());
        assert!(s.transcription_job(&meeting.id).unwrap().is_none());
        assert!(!rec_dir.exists(), "recordings folder must go");
        // purging a meeting that never recorded (no folder) is fine too
        let note2 = s.create_note("Doomed 2", None).unwrap();
        let m2 = s.create_meeting("Doomed 2", &note2.id, &[]).unwrap();
        s.purge_meeting(&m2.id).unwrap();
        assert!(s.get_meeting(&m2.id).is_err());
    }

    #[test]
    fn meeting_lifecycle() {
        let (_dir, s) = test_storage();
        let note = s.create_note("Weekly sync", None).unwrap();
        let meeting = s
            .create_meeting(
                "Weekly sync",
                &note.id,
                &[Attendee::from_legacy("dana@example.com")],
            )
            .unwrap();

        // note points back at the meeting
        assert_eq!(
            s.get_note(&note.id).unwrap().meeting_id,
            Some(meeting.id.clone())
        );
        assert!(s.get_meeting(&meeting.id).unwrap().ended_at.is_none());

        let rec = RecordingRef {
            mic_path: Some("recordings/x/recording.mic.wav".into()),
            system_path: Some("recordings/x/recording.system.wav".into()),
            mixed_path: Some("recordings/x/recording.mixed.wav".into()),
            playback_path: Some("recordings/x/recording.playback.wav".into()),
            duration_ms: 61_000,
        };
        let ended = s.end_meeting(&meeting.id, &rec).unwrap();
        assert!(ended.ended_at.is_some());
        let stored = ended.recording.unwrap();
        assert_eq!(stored.duration_ms, 61_000);
        assert_eq!(
            stored.playback_path.as_deref(),
            Some("recordings/x/recording.playback.wav")
        );

        let by_note = s.get_meeting_for_note(&note.id).unwrap().unwrap();
        assert_eq!(by_note.id, meeting.id);
    }

    /// Attendees are mutable post-creation: the editor's Save replaces the
    /// list and marks it user-confirmed. Legacy rows (plain email strings in
    /// attendees_json) keep parsing.
    #[test]
    fn attendees_update_and_legacy_rows() {
        let (_dir, s) = test_storage();
        let note = s.create_note("m", None).unwrap();
        let meeting = s.create_meeting("m", &note.id, &[]).unwrap();
        assert!(!meeting.attendees_confirmed);

        // simulate a pre-feature row: raw email strings
        s.conn
            .execute(
                "UPDATE meetings SET attendees_json = ?1 WHERE id = ?2",
                (r#"["priya@acme.com","jordan@acme.com"]"#, &meeting.id),
            )
            .unwrap();
        let legacy = s.get_meeting(&meeting.id).unwrap();
        assert_eq!(legacy.attendees.len(), 2);
        assert_eq!(legacy.attendees[0].email.as_deref(), Some("priya@acme.com"));
        assert!(!legacy.attendees_confirmed);

        // the editor renames + confirms
        let updated = s
            .update_attendees(
                &meeting.id,
                &[Attendee {
                    name: "Priya Kapoor".into(),
                    email: Some("priya@acme.com".into()),
                }],
            )
            .unwrap();
        assert!(updated.attendees_confirmed);
        assert_eq!(updated.attendees[0].display_name(), "Priya Kapoor");
        // round-trips through the row parser
        let again = s.get_meeting(&meeting.id).unwrap();
        assert_eq!(again.attendees, updated.attendees);
        assert!(again.attendees_confirmed);

        // unknown meeting errors
        assert!(s.update_attendees("nope", &[]).is_err());
    }

    /// Editing the meeting date shifts ended_at by the same delta (length
    /// preserved), renames the date-prefixed folder, rebases recording_json,
    /// and rewrites the manifest so the edited date ports to other machines
    /// (the v2 manifest carries started_at explicitly).
    #[test]
    fn set_started_at_shifts_ended_and_remirrors_disk_names() {
        let (dir, s) = test_storage();
        let note = s.create_note("Board sync", None).unwrap();
        let meeting = s.create_meeting("Board sync", &note.id, &[]).unwrap();
        let rec_dir = s
            .allocate_meeting_dir("Board sync", meeting.started_at)
            .unwrap();
        std::fs::write(rec_dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        let rel = format!(
            "recordings/{}/recording.mixed.wav",
            rec_dir.file_name().unwrap().to_string_lossy()
        );
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(rel),
            playback_path: None,
            duration_ms: 60_000,
        };
        let ended = s.end_meeting(&meeting.id, &rec).unwrap();
        s.stash_recording_manifest(&meeting.id, &note.id, &rec)
            .unwrap();
        let old_span = ended.ended_at.unwrap() - ended.started_at;

        let new_start = "2026-06-01T15:30:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let updated = s.set_meeting_started_at(&meeting.id, new_start).unwrap();
        assert_eq!(updated.started_at, new_start);
        assert_eq!(updated.ended_at.unwrap() - updated.started_at, old_span);

        // folder carries the new date; recording_json follows it
        let label = crate::naming::disk_label(new_start, "Board sync");
        let new_dir = dir.path().join("recordings").join(&label);
        assert!(new_dir.is_dir(), "folder should carry the new date");
        assert!(!rec_dir.exists(), "old folder should be gone");
        let mixed = updated.recording.unwrap().mixed_path.unwrap();
        assert_eq!(mixed, format!("recordings/{label}/recording.mixed.wav"));
        assert!(dir.path().join(&mixed).exists());

        // manifest travelled + rewritten: rebased paths, portable exact dates
        let manifest: crate::RecordingManifest = serde_json::from_str(
            &std::fs::read_to_string(new_dir.join(crate::RECORDING_MANIFEST)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest.recording.mixed_path.as_deref(),
            Some(mixed.as_str())
        );
        assert_eq!(manifest.started_at, Some(new_start));
        assert_eq!(manifest.ended_at, updated.ended_at.unwrap());
    }

    /// A meeting without a recording (no folder, no manifest) still gets its
    /// dates updated.
    #[test]
    fn set_started_at_without_recording_updates_row_only() {
        let (_dir, s) = test_storage();
        let note = s.create_note("m", None).unwrap();
        let meeting = s.create_meeting("m", &note.id, &[]).unwrap();
        let new_start = "2026-05-05T09:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let updated = s.set_meeting_started_at(&meeting.id, new_start).unwrap();
        assert_eq!(updated.started_at, new_start);
        assert_eq!(updated.ended_at, None);
        assert!(s.set_meeting_started_at("nope", new_start).is_err());
    }

    /// recording_json rows written before playback_path existed must keep
    /// deserializing (players fall back to the mixed track).
    #[test]
    fn legacy_recording_json_without_playback_path_still_parses() {
        let legacy = r#"{
            "mic_path": "recordings/x/recording.mic.wav",
            "system_path": null,
            "mixed_path": "recordings/x/recording.mixed.wav",
            "duration_ms": 5000
        }"#;
        let rec: RecordingRef = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.playback_path, None);
        assert_eq!(
            rec.mixed_path.as_deref(),
            Some("recordings/x/recording.mixed.wav")
        );
    }

    /// A meeting whose transcription job is RUNNING keeps its folder name:
    /// the pipeline captured absolute paths at start, and a mid-run rename
    /// invalidates them after hours of ASR (observed: a 586-minute import
    /// lost ~9 h of decoding when diarization couldn't find its input). The
    /// rename applies on the next title/date edit once the job ends.
    #[test]
    fn rename_skips_meetings_with_a_running_transcription_job() {
        let (dir, s) = test_storage();
        let note = s.create_note("Untitled", None).unwrap();
        let meeting = s.create_meeting("Untitled", &note.id, &[]).unwrap();
        let rec_dir = s
            .allocate_meeting_dir("Untitled", meeting.started_at)
            .unwrap();
        std::fs::write(rec_dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        let rel = format!(
            "recordings/{}/recording.mixed.wav",
            rec_dir.file_name().unwrap().to_string_lossy()
        );
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(rel.clone()),
            playback_path: None,
            duration_ms: 1_000,
        };
        s.end_meeting(&meeting.id, &rec).unwrap();

        s.enqueue_transcription(&meeting.id).unwrap();
        s.mark_transcription_running(&meeting.id).unwrap();
        s.update_note_title(&note.id, "Power Writing Course")
            .unwrap();
        assert!(rec_dir.is_dir(), "folder must keep its name mid-pipeline");
        assert_eq!(
            s.get_meeting(&meeting.id)
                .unwrap()
                .recording
                .unwrap()
                .mixed_path
                .as_deref(),
            Some(rel.as_str()),
            "stored paths must stay untouched mid-pipeline"
        );

        // job over → the next edit renames as usual
        s.mark_transcription_done(&meeting.id).unwrap();
        s.update_note_title(&note.id, "Power Writing Course v2")
            .unwrap();
        let label = crate::naming::disk_label(meeting.started_at, "Power Writing Course v2");
        assert!(dir.path().join("recordings").join(&label).is_dir());
        assert!(!rec_dir.exists());
    }

    /// Only staged imports whose meeting has no transcript yet count as
    /// waiting; other settings that merely share a prefix-like name don't.
    #[test]
    fn staged_imports_waiting_skips_transcribed_meetings() {
        let (_dir, s) = test_storage();
        assert!(s.staged_imports_waiting().unwrap().is_empty());
        let note = s.create_note("Imported", None).unwrap();
        let waiting = s.create_meeting("Imported", &note.id, &[]).unwrap();
        let done = s.create_meeting("Imported 2", &note.id, &[]).unwrap();
        for m in [&waiting, &done] {
            s.set_setting(&format!("{}{}", super::IMPORT_STAGED_PREFIX, m.id), "{}")
                .unwrap();
        }
        s.set_setting("import.stagedX", "{}").unwrap();
        s.save_transcript(&fly_core::Transcript {
            meeting_id: done.id.clone(),
            language: Some("en".into()),
            engine: "whisper.cpp".into(),
            segments: vec![],
            speakers: vec![],
        })
        .unwrap();
        assert_eq!(
            s.staged_imports_waiting().unwrap(),
            vec![waiting.id.clone()]
        );
    }

    /// A meeting with a staged media import keeps its folder name: the
    /// import's file list points into the folder by path. Once the list is
    /// gone (the import finished), the next edit renames as usual.
    #[test]
    fn rename_skips_meetings_with_a_staged_import() {
        let (dir, s) = test_storage();
        let note = s.create_note("Kickoff part 1", None).unwrap();
        let meeting = s.create_meeting("Kickoff part 1", &note.id, &[]).unwrap();
        let rec_dir = s
            .allocate_meeting_dir("Kickoff part 1", meeting.started_at)
            .unwrap();
        std::fs::write(rec_dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(format!(
                "recordings/{}/recording.mixed.wav",
                rec_dir.file_name().unwrap().to_string_lossy()
            )),
            playback_path: None,
            duration_ms: 1_000,
        };
        s.end_meeting(&meeting.id, &rec).unwrap();
        let key = format!("{}{}", super::IMPORT_STAGED_PREFIX, meeting.id);
        s.set_setting(&key, "{}").unwrap();

        s.update_note_title(&note.id, "Kickoff part 2").unwrap();
        assert!(rec_dir.is_dir(), "folder keeps its name while staged");
        s.set_meeting_started_at(&meeting.id, meeting.started_at + chrono::Duration::hours(1))
            .unwrap();
        assert!(rec_dir.is_dir(), "a date edit doesn't rename it either");

        s.delete_setting(&key).unwrap();
        s.update_note_title(&note.id, "Customer kickoff").unwrap();
        assert!(!rec_dir.exists());
        let moved = s.get_meeting(&meeting.id).unwrap().recording.unwrap();
        assert!(dir.path().join(moved.mixed_path.unwrap()).is_file());
    }

    /// A video listed in place from the meeting folder (an import) follows
    /// the folder when a title or date edit renames it; copied attachments
    /// under `attachments/` are untouched, and the title edit returns the
    /// note with the new paths.
    #[test]
    fn folder_rename_moves_attachments_listed_in_place() {
        let (dir, s) = test_storage();
        let note = s.create_note("Design review", None).unwrap();
        let meeting = s.create_meeting("Design review", &note.id, &[]).unwrap();
        let rec_dir = s
            .allocate_meeting_dir("Design review", meeting.started_at)
            .unwrap();
        let old_rel = format!(
            "recordings/{}",
            rec_dir.file_name().unwrap().to_string_lossy()
        );
        std::fs::write(rec_dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        std::fs::write(rec_dir.join("screen share.mp4"), b"ftyp").unwrap();
        s.end_meeting(
            &meeting.id,
            &RecordingRef {
                mic_path: None,
                system_path: None,
                mixed_path: Some(format!("{old_rel}/recording.mixed.wav")),
                playback_path: None,
                duration_ms: 1_000,
            },
        )
        .unwrap();
        s.add_attachment_in_place(&note.id, &format!("{old_rel}/screen share.mp4"))
            .unwrap();
        let doc = dir.path().join("agenda.txt");
        std::fs::write(&doc, b"agenda").unwrap();
        let copied = s.add_attachment(&note.id, &doc).unwrap().attachments[1]
            .rel_path
            .clone();

        let renamed = s.update_note_title(&note.id, "Launch review").unwrap();
        let video = &renamed.attachments[0].rel_path;
        assert_ne!(video, &format!("{old_rel}/screen share.mp4"));
        assert!(video.ends_with("/screen share.mp4"), "{video}");
        assert!(dir.path().join(video).is_file(), "{video}");
        assert_eq!(renamed.attachments[1].rel_path, copied);
        assert_eq!(
            s.get_note(&note.id).unwrap().attachments,
            renamed.attachments
        );

        // a date edit renames the folder again; the video follows
        s.set_meeting_started_at(&meeting.id, meeting.started_at - chrono::Duration::days(3))
            .unwrap();
        let after = s.get_note(&note.id).unwrap().attachments;
        assert_ne!(&after[0].rel_path, video);
        assert!(dir.path().join(&after[0].rel_path).is_file());
        let folder = s
            .get_meeting(&meeting.id)
            .unwrap()
            .recording
            .as_ref()
            .and_then(super::recording_dir_rel)
            .unwrap();
        assert_eq!(after[0].rel_path, format!("{folder}/screen share.mp4"));
        assert_eq!(after[1].rel_path, copied);
    }

    /// A title rename must also rewrite the manifest inside the renamed
    /// folder: its relative paths otherwise keep the old folder name, and a
    /// post-rename resurrection (database lost) would restore broken paths.
    #[test]
    fn note_rename_rewrites_manifest_paths() {
        let (dir, s) = test_storage();
        let note = s.create_note("Untitled", None).unwrap();
        let meeting = s.create_meeting("Untitled", &note.id, &[]).unwrap();
        let rec_dir = s
            .allocate_meeting_dir("Untitled", meeting.started_at)
            .unwrap();
        std::fs::write(rec_dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        let rel = format!(
            "recordings/{}/recording.mixed.wav",
            rec_dir.file_name().unwrap().to_string_lossy()
        );
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(rel),
            playback_path: None,
            duration_ms: 1000,
        };
        s.end_meeting(&meeting.id, &rec).unwrap();
        s.stash_recording_manifest(&meeting.id, &note.id, &rec)
            .unwrap();

        s.update_note_title(&note.id, "Vendor call").unwrap();

        let renamed = crate::naming::disk_label(meeting.started_at, "Vendor call");
        let manifest: crate::RecordingManifest = serde_json::from_str(
            &std::fs::read_to_string(
                dir.path()
                    .join("recordings")
                    .join(&renamed)
                    .join(crate::RECORDING_MANIFEST),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest.recording.mixed_path.as_deref(),
            Some(format!("recordings/{renamed}/recording.mixed.wav").as_str())
        );
    }

    /// Renaming a note renames its meeting folder and rewrites the
    /// recording paths (the title-edit policy).
    #[test]
    fn note_rename_cascades_to_meeting_folder() {
        let (dir, s) = test_storage();
        let note = s.create_note("Untitled", None).unwrap();
        let meeting = s.create_meeting("Untitled", &note.id, &[]).unwrap();
        let rec_dir = s
            .allocate_meeting_dir("Untitled", meeting.started_at)
            .unwrap();
        std::fs::write(rec_dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        std::fs::write(rec_dir.join("transcript.md"), "# t").unwrap();
        let rel = format!(
            "recordings/{}/recording.mixed.wav",
            rec_dir.file_name().unwrap().to_string_lossy()
        );
        s.end_meeting(
            &meeting.id,
            &RecordingRef {
                mic_path: None,
                system_path: None,
                mixed_path: Some(rel),
                playback_path: None,
                duration_ms: 1000,
            },
        )
        .unwrap();

        s.update_note_title(&note.id, "Tina 1-1").unwrap();

        let renamed = crate::naming::disk_label(meeting.started_at, "Tina 1-1");
        let new_dir = dir.path().join("recordings").join(&renamed);
        assert!(new_dir.is_dir(), "folder should carry the new title");
        assert!(!rec_dir.exists(), "old folder should be gone");
        // transcript mirror travelled with the folder
        assert!(new_dir.join("transcript.md").exists());
        // recording_json rewritten and resolvable
        let rec = s.get_meeting(&meeting.id).unwrap().recording.unwrap();
        let mixed = rec.mixed_path.unwrap();
        assert_eq!(mixed, format!("recordings/{renamed}/recording.mixed.wav"));
        assert!(dir.path().join(mixed).exists());
    }
}

#[cfg(test)]
mod containment_tests {
    use super::contained_recordings_dir;

    #[test]
    fn recursive_delete_target_must_stay_in_recordings() {
        let base = std::path::Path::new("data");
        assert!(contained_recordings_dir(base, "recordings/doomed").is_some());
        for bad in [
            "",
            "recordings",
            "attachments/x",
            "recordings/../../Documents",
            "../../Documents",
            "/home/victim/Documents",
            r"C:\Users\victim\Documents",
            r"\server\share\dir",
        ] {
            assert!(
                contained_recordings_dir(base, bad).is_none(),
                "{bad:?} must be rejected"
            );
        }
    }
}
