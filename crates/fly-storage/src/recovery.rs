//! Recording self-heal: make a finished recording survive ANY database
//! failure.
//!
//! `stop_recording` writes a `recording.manifest.json` into the meeting's
//! folder BEFORE attempting the database write — the manifest depends on
//! nothing but the filesystem, so it exists even when SQLite is corrupted,
//! locked, or replaced mid-write ("database disk image is malformed").
//! On every startup `self_heal_recordings` scans `recordings/` AND
//! `recordings/_unlinked/` (where the v2 orphan sweep parks folders it
//! doesn't recognize — older builds also ran it on a fresh database) and
//! repairs whatever the manifest proves:
//!
//! - meeting row exists but has no recording attached → attach it
//! - meeting row missing entirely (database was recreated) → move the folder
//!   back out of `_unlinked` if needed, recreate the note + meeting rows
//!   under their ORIGINAL ids, and restore the transcript row from the
//!   folder's `transcript.json` mirror (ids preserved, so provenance keeps
//!   resolving)
//! - already attached → no-op
//!
//! Real incident this encodes (2026-07-13): an externally-replaced database
//! made `end_meeting` fail after a 2.8-hour recording; the WAVs were safe on
//! disk but nothing pointed at them, and a recreated index parked every
//! existing meeting folder.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use fly_core::{Attendee, Meeting, Note, NoteBlock, RecordingRef, Transcript};
use serde::{Deserialize, Serialize};

use crate::{naming, Result, Storage};

/// File name of the manifest inside a meeting's recording folder.
pub const RECORDING_MANIFEST: &str = "recording.manifest.json";

/// File name of the faithful note mirror inside a meeting's recording folder
/// (scratchpad + blocks with provenance — what `notes/<date> <title>.md`
/// flattens away). Written on every note write and restored by self-heal.
pub const NOTE_MIRROR: &str = "note.json";

/// Manifest schema version written by this build. v1 carried only the
/// recording re-attachment core; v2 added the portability payload (title,
/// started_at, attendees, folder path) so a copied folder restores the whole
/// meeting on another machine; v3 added Keep local (the meeting's own flag
/// and each folder's on its path).
///
/// A v2 build's startup backfill leaves a v3 file alone, but its live edits
/// (title, folder, attendees, date) and its heal rebase rewrite the manifest
/// as v2 without the Keep local fields. Heal treats a manifest without them
/// as kept local, so running an older build after this one can only make a
/// recovered meeting more local, never less.
pub const MANIFEST_VERSION: u32 = 3;

/// `note.json` schema version written by this build. Unchanged since v2 (it
/// has its own version so a manifest-only change doesn't make older builds
/// treat the note mirror as a future format).
pub const NOTE_MIRROR_VERSION: u32 = 2;

fn manifest_v1() -> u32 {
    1
}

/// Everything needed to re-attach (or fully resurrect) a finished recording,
/// knowable WITHOUT a working database at stop time.
///
/// The portability fields are all optional: v1 manifests (and manifests
/// stashed while the database was unreadable) parse with them absent, and
/// self-heal falls back to deriving those values exactly as it always did.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordingManifest {
    #[serde(default = "manifest_v1")]
    pub version: u32,
    pub meeting_id: String,
    pub note_id: String,
    pub ended_at: DateTime<Utc>,
    pub recording: RecordingRef,
    /// Exact note/meeting title (folder names sanitize characters away).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Exact start time; without it heal derives `ended_at − duration_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attendees: Option<Vec<Attendee>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attendees_confirmed: Option<bool>,
    /// App folder the note is filed in, as names root → leaf (folder ids are
    /// machine-local; heal finds-or-creates the path by name). Absent =
    /// unfiled or unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_path: Option<Vec<String>>,
    /// The meeting's own "Keep local" flag. Absent = not recorded (a v1/v2
    /// manifest, or one stashed while the database was unreadable): heal
    /// then keeps the meeting local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_local: Option<bool>,
    /// "Keep local" for each folder in `folder_path`, same order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_keep_local: Option<Vec<bool>>,
    /// The meeting's spoken language. Absent = it follows the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl RecordingManifest {
    /// The data-dir-relative folder the manifest's paths live in.
    fn dir_rel(&self) -> Option<String> {
        crate::meetings::recording_dir_rel(&self.recording)
    }

    /// Whether the meeting was kept local where this manifest was written:
    /// its own flag, or any folder on its path. `None` when the manifest
    /// doesn't say (no flag, or a folder path without its flags).
    pub fn recorded_keep_local(&self) -> Option<bool> {
        let own = self.keep_local?;
        let from_folders = match (&self.folder_path, &self.folder_keep_local) {
            (None, _) => false,
            (Some(names), Some(flags)) if flags.len() == names.len() => flags.iter().any(|f| *f),
            (Some(_), _) => return None,
        };
        Some(own || from_folders)
    }
}

/// The faithful on-disk copy of a note's editable content, mirrored into its
/// meeting folder as [`NOTE_MIRROR`]. Unlike the markdown mirror this keeps
/// the scratchpad and the enhanced blocks (with provenance) separately, so a
/// resurrected note is byte-identical to the original.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PortableNote {
    #[serde(default = "manifest_v1")]
    pub version: u32,
    pub note_id: String,
    pub title: String,
    pub scratchpad: String,
    pub blocks: Vec<NoteBlock>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl PortableNote {
    pub fn from_note(note: &Note) -> Self {
        Self {
            version: NOTE_MIRROR_VERSION,
            note_id: note.id.clone(),
            title: note.title.clone(),
            scratchpad: note.scratchpad.clone(),
            blocks: note.blocks.clone(),
            created_at: note.created_at,
            updated_at: note.updated_at,
        }
    }
}

/// Write the note mirror into a meeting folder (pure filesystem; atomic, so
/// a crash mid-write can't leave a torn `note.json` for self-heal to trip on).
pub fn write_note_mirror(dir: &Path, note: &PortableNote) -> std::io::Result<()> {
    crate::atomic::write_atomic(&dir.join(NOTE_MIRROR), serde_json::to_string_pretty(note)?)
}

/// Write the manifest into the recording's folder (pure filesystem — safe to
/// call even when the database is unusable; atomic like the note mirror).
/// `dir` is the meeting folder.
pub fn write_recording_manifest(dir: &Path, manifest: &RecordingManifest) -> std::io::Result<()> {
    crate::atomic::write_atomic(
        &dir.join(RECORDING_MANIFEST),
        serde_json::to_string_pretty(manifest)?,
    )
}

/// What one startup sweep repaired.
#[derive(Debug, Default, PartialEq)]
pub struct HealReport {
    /// Meetings whose recording was re-attached to an existing row.
    pub attached: Vec<String>,
    /// Meetings fully resurrected (note + meeting rows recreated, folder
    /// moved back from `_unlinked` when needed).
    pub resurrected: Vec<String>,
    /// Meetings whose portable artifacts (manifest / note mirror) were
    /// (re)written by the backfill pass. Not a repair — excluded from
    /// [`is_empty`](Self::is_empty).
    pub refreshed: Vec<String>,
    /// Resurrected meetings set to Keep local because their manifest didn't
    /// record the setting (fail closed). The app asks the user to review
    /// them. A subset of `resurrected`.
    pub kept_local_unconfirmed: Vec<String>,
}

impl HealReport {
    pub fn is_empty(&self) -> bool {
        self.attached.is_empty() && self.resurrected.is_empty()
    }
}

impl Storage {
    /// Scan for recording manifests and repair whatever they prove. Runs at
    /// every startup; a healthy install is a fast no-op. Errors on a single
    /// folder are logged and skipped — one bad manifest must not stop the
    /// rest from healing.
    pub fn self_heal_recordings(&self) -> Result<HealReport> {
        let mut report = HealReport::default();
        let recordings = self.data_dir.join("recordings");
        let mut dirs: Vec<(PathBuf, bool)> = Vec::new(); // (dir, parked)
        for (root, parked) in [
            (recordings.clone(), false),
            (recordings.join("_unlinked"), true),
        ] {
            let Ok(entries) = std::fs::read_dir(&root) else {
                continue;
            };
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() && p.join(RECORDING_MANIFEST).is_file() {
                    dirs.push((p, parked));
                }
            }
        }
        for (dir, parked) in dirs {
            match self.heal_one(&dir, parked) {
                Ok(Some(Healed::Attached(id))) => report.attached.push(id),
                Ok(Some(Healed::Resurrected { id, unconfirmed })) => {
                    if unconfirmed {
                        report.kept_local_unconfirmed.push(id.clone());
                    }
                    report.resurrected.push(id);
                }
                Ok(None) => {}
                Err(e) => {
                    // No folder path: folder names are meeting titles (log hygiene).
                    tracing::warn!(error = %e, "recording self-heal skipped a folder");
                }
            }
        }
        // Healing writes notes and transcripts directly, past the write
        // paths that record citation locators.
        let healed: Vec<String> = report
            .attached
            .iter()
            .chain(&report.resurrected)
            .cloned()
            .collect();
        self.sync_citations_for_meetings(&healed);
        report.refreshed = self.refresh_portable_artifacts();
        // same startup pass: drop pipeline scratch nothing can resume from
        self.sweep_stale_scratch();
        Ok(report)
    }

    /// Backfill pass, run after healing: give every meeting that has a
    /// recording folder a v2 manifest and a note mirror, so folders from
    /// before the portability feature become portable without the user
    /// re-saving each note.
    ///
    /// The backfill never lets the database overwrite something on disk that
    /// may be newer than the database (a restored or forked index, a folder
    /// copied back from another machine, a hand edit). It writes a file only
    /// when it is missing or provably older — see [`backfill_manifest`] and
    /// [`backfill_note_mirror`]. Live edits (title, folder, attendees, date)
    /// rewrite the manifest when they happen, so the backfill isn't what
    /// keeps current files current. A healthy install is a read-only sweep.
    /// Per-meeting errors are logged and skipped.
    fn refresh_portable_artifacts(&self) -> Vec<String> {
        let mut refreshed = Vec::new();
        let ids: Vec<String> = match self
            .conn
            .prepare("SELECT id FROM meetings WHERE recording_json IS NOT NULL")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get(0))?
                    .collect::<std::result::Result<_, _>>()
            }) {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!(error = %e, "portability backfill could not list meetings");
                return refreshed;
            }
        };
        for id in ids {
            match self.refresh_one_portable(&id) {
                Ok(true) => refreshed.push(id),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(meeting_id = id, error = %e, "portability backfill skipped a meeting");
                }
            }
        }
        refreshed
    }

    /// Refresh one meeting's portable artifacts; returns whether anything
    /// was written.
    fn refresh_one_portable(&self, meeting_id: &str) -> Result<bool> {
        let meeting = self.get_meeting(meeting_id)?;
        let Some(manifest) = self.build_portable_manifest(&meeting) else {
            return Ok(false);
        };
        let Some(rel) = manifest.dir_rel() else {
            return Ok(false);
        };
        // Rows healed by older builds may carry unrebased manifest paths;
        // never write outside `recordings/<folder>` because of one.
        let Some(dir) = crate::contained_recordings_dir(&self.data_dir, &rel) else {
            return Ok(false);
        };
        if !dir.is_dir() {
            return Ok(false);
        }
        let mut wrote = false;
        let manifest_path = dir.join(RECORDING_MANIFEST);
        if let Some(next) = backfill_manifest(read_mirror(&manifest_path), manifest) {
            write_recording_manifest(&dir, &next)?;
            wrote = true;
        }
        if let Ok(note) = self.get_note(&meeting.note_id) {
            let mirror_path = dir.join(NOTE_MIRROR);
            if let Some(next) =
                backfill_note_mirror(read_mirror(&mirror_path), PortableNote::from_note(&note))
            {
                write_note_mirror(&dir, &next)?;
                wrote = true;
            }
        }
        Ok(wrote)
    }

    /// Build the full v2 manifest for a meeting from its live rows.
    /// Best-effort on the enrichment: a missing note degrades fields to the
    /// meeting row's values rather than failing.
    pub(crate) fn build_portable_manifest(&self, meeting: &Meeting) -> Option<RecordingManifest> {
        let recording = meeting.recording.clone()?;
        let ended_at = meeting.ended_at.unwrap_or_else(|| {
            meeting.started_at + chrono::Duration::milliseconds(recording.duration_ms as i64)
        });
        let mut manifest = RecordingManifest {
            version: MANIFEST_VERSION,
            meeting_id: meeting.id.clone(),
            note_id: meeting.note_id.clone(),
            ended_at,
            recording,
            title: Some(meeting.title.clone()),
            started_at: Some(meeting.started_at),
            attendees: Some(meeting.attendees.clone()),
            attendees_confirmed: Some(meeting.attendees_confirmed),
            folder_path: None,
            keep_local: self
                .get_meeting_privacy(&meeting.id)
                .ok()
                .map(|p| p.keep_local),
            folder_keep_local: None,
            language: self.meeting_language(&meeting.id).ok().flatten(),
        };
        if let Ok(note) = self.get_note(&meeting.note_id) {
            manifest.title = Some(note.title);
            self.fill_folder_path(&mut manifest, note.folder_id.as_deref());
        }
        Some(manifest)
    }

    /// Put the note's folder path, with each folder's Keep local flag, into
    /// `manifest`. When the note is filed but its path can't be read, Keep
    /// local is left unrecorded too, so heal keeps the meeting local.
    fn fill_folder_path(&self, manifest: &mut RecordingManifest, folder_id: Option<&str>) {
        let Some(folder_id) = folder_id else {
            return;
        };
        let Ok(entries) = self.folder_path_entries(folder_id) else {
            manifest.keep_local = None;
            return;
        };
        let (names, flags) = entries.into_iter().unzip();
        manifest.folder_path = Some(names);
        manifest.folder_keep_local = Some(flags);
    }
}

/// What the backfill found where a mirror file should be.
enum OnDisk<T> {
    Missing,
    /// Present but not something this build can read (torn by a pre-atomic
    /// build, hand-edited, or a format from the future). Never overwritten:
    /// nothing proves the database knows better.
    Unreadable,
    Parsed(T),
}

fn read_mirror<T: serde::de::DeserializeOwned>(path: &Path) -> OnDisk<T> {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => OnDisk::Missing,
        Err(_) => OnDisk::Unreadable,
        Ok(s) => serde_json::from_str(&s).map_or(OnDisk::Unreadable, OnDisk::Parsed),
    }
}

/// Backfill rule for `recording.manifest.json`: the manifest has no clock of
/// its own, so the database may only ADD to it, never replace a value.
///
/// - missing → write the database's manifest;
/// - unreadable, another meeting's, or a newer format → leave it alone;
/// - otherwise fill in only what the file lacks (`None` portability fields —
///   v1 manifests and ones stashed while the database was unreadable) and
///   stamp the current version. Every value already in the file wins, even
///   when the database disagrees: it may be the newer side. Keep local is
///   the exception: `true` from either side wins (fail closed).
///
/// Returns the manifest to write, or `None` to leave the file as it is.
fn backfill_manifest(
    on_disk: OnDisk<RecordingManifest>,
    from_db: RecordingManifest,
) -> Option<RecordingManifest> {
    let cur = match on_disk {
        OnDisk::Missing => return Some(from_db),
        OnDisk::Unreadable => {
            tracing::warn!(
                meeting_id = from_db.meeting_id,
                "backfill left an unreadable recording manifest untouched"
            );
            return None;
        }
        OnDisk::Parsed(cur) => cur,
    };
    if cur.version > MANIFEST_VERSION
        || cur.meeting_id != from_db.meeting_id
        || cur.note_id != from_db.note_id
    {
        tracing::warn!(
            meeting_id = from_db.meeting_id,
            on_disk_version = cur.version,
            "backfill left a recording manifest it doesn't own untouched"
        );
        return None;
    }
    // Keep local is the one exception to "the file wins": true wins from
    // either side, so a refresh that never reached the file can't leave a
    // stale "not kept local" behind for heal to restore.
    let keep_local = match (cur.keep_local, from_db.keep_local) {
        (Some(file), Some(db)) => Some(file || db),
        (file, db) => file.or(db),
    };
    // Folder flags only make sense next to the path they were read with.
    let folder_path = cur.folder_path.clone().or(from_db.folder_path.clone());
    let same_path = folder_path == from_db.folder_path;
    let folder_keep_local = match (cur.folder_keep_local.clone(), from_db.folder_keep_local) {
        (Some(file), Some(db)) if same_path && file.len() == db.len() => {
            Some(file.iter().zip(&db).map(|(f, d)| *f || *d).collect())
        }
        (Some(file), _) => Some(file),
        (None, db) => db.filter(|_| same_path),
    };
    let next = RecordingManifest {
        version: MANIFEST_VERSION,
        title: cur.title.clone().or(from_db.title),
        started_at: cur.started_at.or(from_db.started_at),
        attendees: cur.attendees.clone().or(from_db.attendees),
        attendees_confirmed: cur.attendees_confirmed.or(from_db.attendees_confirmed),
        folder_path,
        keep_local,
        folder_keep_local,
        language: cur.language.clone().or(from_db.language),
        ..cur.clone()
    };
    (next != cur).then_some(next)
}

/// Backfill rule for `note.json`: it carries the note's own clock
/// (`updated_at`, bumped by every note write), so the database may replace
/// it only when the database is provably newer.
///
/// - missing → write;
/// - unreadable, another note's, or a newer format → leave it alone;
/// - `updated_at` older than the database row → refresh (an edit the
///   mirror missed, e.g. a failed write or a folder move);
/// - same age or newer → leave it: the file was written by this app at that
///   edit, or later by someone else (another machine, a hand edit).
///
/// Returns the mirror to write, or `None` to leave the file as it is.
fn backfill_note_mirror(
    on_disk: OnDisk<PortableNote>,
    from_db: PortableNote,
) -> Option<PortableNote> {
    let cur = match on_disk {
        OnDisk::Missing => return Some(from_db),
        OnDisk::Unreadable => {
            tracing::warn!(
                note_id = from_db.note_id,
                "backfill left an unreadable note mirror untouched"
            );
            return None;
        }
        OnDisk::Parsed(cur) => cur,
    };
    if cur.version > NOTE_MIRROR_VERSION || cur.note_id != from_db.note_id {
        tracing::warn!(
            note_id = from_db.note_id,
            on_disk_version = cur.version,
            "backfill left a note mirror it doesn't own untouched"
        );
        return None;
    }
    if cur.updated_at < from_db.updated_at {
        return Some(from_db);
    }
    if cur != from_db && cur.updated_at > from_db.updated_at {
        tracing::info!(
            note_id = from_db.note_id,
            "note mirror on disk is newer than the database; left as is"
        );
    }
    None
}

/// The scanned folder's own name, which must itself be a plain name.
fn folder_name_of(dir: &Path) -> Result<String> {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| {
            crate::safe_path::contained(
                Path::new(""),
                &format!("recordings/{n}"),
                &["recordings"],
                2,
            )
            .is_some()
        })
        .ok_or_else(|| {
            crate::StorageError::Invalid("recording folder name is not a plain name".into())
        })
}

/// Rebase every recording path onto `folder_rel` (`recordings/<folder>`),
/// keeping only each path's final file name. Directory components from the
/// manifest are discarded; a file name that isn't a plain name (empty, `..`,
/// trailing dot/space, `a:stream`, reserved device name) rejects the whole
/// manifest rather than being "fixed up".
fn rebase_recording(data_dir: &Path, rec: &RecordingRef, folder_rel: &str) -> Result<RecordingRef> {
    let one = |p: &Option<String>| -> Result<Option<String>> {
        let Some(p) = p else {
            return Ok(None);
        };
        let file = p.rsplit(['/', '\\']).next().unwrap_or(p);
        let rel = format!("{folder_rel}/{file}");
        if crate::safe_path::contained(data_dir, &rel, &["recordings"], 3).is_none() {
            return Err(crate::StorageError::Invalid(
                "manifest recording path is not a plain file name".into(),
            ));
        }
        Ok(Some(rel))
    };
    Ok(RecordingRef {
        mic_path: one(&rec.mic_path)?,
        system_path: one(&rec.system_path)?,
        mixed_path: one(&rec.mixed_path)?,
        playback_path: one(&rec.playback_path)?,
        duration_ms: rec.duration_ms,
    })
}

enum Healed {
    Attached(String),
    /// `unconfirmed`: Keep local was set because the manifest didn't say.
    Resurrected {
        id: String,
        unconfirmed: bool,
    },
}

impl Storage {
    fn heal_one(&self, dir: &Path, parked: bool) -> Result<Option<Healed>> {
        let manifest: RecordingManifest =
            serde_json::from_str(&std::fs::read_to_string(dir.join(RECORDING_MANIFEST))?)?;
        // The ids become row ids, and paths are built from row ids
        // (`attachments/<note_id>/`, the scratch dir). A copied-in manifest
        // is untrusted: anything but a plain id rejects the whole folder,
        // before anything is read, moved or written.
        if !crate::safe_path::is_safe_id(&manifest.meeting_id)
            || !crate::safe_path::is_safe_id(&manifest.note_id)
        {
            return Err(crate::StorageError::Invalid(
                "recording manifest ids are not plain ids".into(),
            ));
        }

        // Meeting already whole → nothing to do (and nothing written).
        let existing = self.get_meeting(&manifest.meeting_id).ok();
        if existing.as_ref().is_some_and(|m| m.recording.is_some()) {
            return Ok(None);
        }

        // Never trust the manifest's directory components: a `manifest.json`
        // copied in from elsewhere could point at another meeting's folder,
        // or outside the data dir, and the backfill pass later WRITES
        // manifest.json / note.json wherever these paths lead. Every path is
        // rebased onto the folder actually being scanned (file name only).
        let manifest = if parked {
            // A parked folder moves back under `recordings/` first.
            self.unpark(dir, manifest)?
        } else {
            self.rebase_onto_scanned(dir, manifest)?
        };

        if existing.is_some() {
            self.attach(&manifest)?;
            // The row knows its own flag; a manifest can only add Keep local.
            if manifest.recorded_keep_local() == Some(true) {
                self.ensure_meeting_kept_local(&manifest.meeting_id)?;
            }
            return Ok(Some(Healed::Attached(manifest.meeting_id)));
        }

        // No meeting row: the database was lost/recreated (or this folder was
        // copied in from another machine). The folder is already in its
        // normal home; resurrect the rows under their ORIGINAL ids so the
        // folder's transcript.json (same meeting_id) still lines up and
        // provenance citations keep resolving. Manifest data wins over
        // derived values; a v1 manifest degrades to exactly the old behavior.
        let folder_name = manifest
            .dir_rel()
            .and_then(|r| {
                Path::new(&r)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let title = manifest
            .title
            .clone()
            .unwrap_or_else(|| naming::strip_date_prefix(&folder_name));
        let started_at = manifest.started_at.unwrap_or_else(|| {
            manifest.ended_at
                - chrono::Duration::milliseconds(manifest.recording.duration_ms as i64)
        });
        // Folders created here get their Keep local flag back; an existing
        // folder reused by name keeps its own.
        let folder_id = match manifest.folder_path.as_deref() {
            Some(names) => self.ensure_folder_path(names, manifest.folder_keep_local.as_deref())?,
            None => None,
        };
        let dir_abs = manifest
            .dir_rel()
            .map(|r| self.data_dir.join(r))
            .unwrap_or_else(|| dir.to_path_buf());
        // The folder's faithful note mirror, when it carries this note.
        let portable: Option<PortableNote> = std::fs::read_to_string(dir_abs.join(NOTE_MIRROR))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .filter(|p: &PortableNote| p.note_id == manifest.note_id);

        if self.get_note(&manifest.note_id).is_err() {
            self.insert_recovered_note(
                &manifest.note_id,
                &title,
                folder_id.as_deref(),
                started_at,
                portable.as_ref(),
            )?;
        }
        // Keep local fails closed: a manifest that doesn't record it (older
        // build, or stashed with the database down) recreates the meeting
        // as kept local; the user can turn it off.
        let own_keep_local = manifest.keep_local.unwrap_or(true);
        self.conn.execute(
            "INSERT INTO meetings (id, title, note_id, attendees_json, attendees_confirmed, started_at, ended_at, recording_json, keep_local, language)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            (
                &manifest.meeting_id,
                &title,
                &manifest.note_id,
                serde_json::to_string(&manifest.attendees.clone().unwrap_or_default())?,
                manifest.attendees_confirmed.unwrap_or(false) as i64,
                started_at.to_rfc3339(),
                manifest.ended_at.to_rfc3339(),
                serde_json::to_string(&manifest.recording)?,
                own_keep_local as i64,
                &manifest.language,
            ),
        )?;
        self.conn.execute(
            "UPDATE notes SET meeting_id = ?1 WHERE id = ?2",
            (&manifest.meeting_id, &manifest.note_id),
        )?;
        // An existing note kept local through its other meetings stays so.
        self.inherit_keep_local(&manifest.meeting_id, &manifest.note_id)?;
        // Kept local through a folder there, but the folder here (reused by
        // name, or the note's own) isn't: the meeting carries the flag.
        let unconfirmed = manifest.recorded_keep_local().is_none();
        if manifest.recorded_keep_local().unwrap_or(true) {
            self.ensure_meeting_kept_local(&manifest.meeting_id)?;
        }
        // Rebuild what's derived (FTS, markdown mirror, note.json) now that
        // the note is whole again.
        if let Ok(note) = self.get_note(&manifest.note_id) {
            self.sync_note_derived(&note)?;
        }

        // Restore the transcript from the folder's own mirror when present.
        let tpath = dir_abs.join("transcript.json");
        if tpath.is_file() {
            if let Ok(t) = serde_json::from_str::<Transcript>(&std::fs::read_to_string(&tpath)?) {
                if t.meeting_id == manifest.meeting_id {
                    self.save_transcript(&t)?;
                }
            }
        }
        Ok(Some(Healed::Resurrected {
            id: manifest.meeting_id,
            unconfirmed,
        }))
    }

    /// Set the meeting's own Keep local flag unless it is already kept
    /// local (by its flag or its note's folder).
    fn ensure_meeting_kept_local(&self, meeting_id: &str) -> Result<()> {
        if !self.meeting_keep_local(meeting_id) {
            self.conn.execute(
                "UPDATE meetings SET keep_local = 1 WHERE id = ?1",
                [meeting_id],
            )?;
        }
        Ok(())
    }

    /// Attach the manifest's recording to its existing meeting row.
    fn attach(&self, manifest: &RecordingManifest) -> Result<()> {
        self.conn.execute(
            "UPDATE meetings SET ended_at = ?1, recording_json = ?2 WHERE id = ?3",
            (
                manifest.ended_at.to_rfc3339(),
                serde_json::to_string(&manifest.recording)?,
                &manifest.meeting_id,
            ),
        )?;
        Ok(())
    }

    /// Rebase a manifest found in `recordings/<name>/` onto that folder and
    /// persist it when the paths changed (e.g. the folder was renamed or
    /// copied in under another name).
    fn rebase_onto_scanned(
        &self,
        dir: &Path,
        manifest: RecordingManifest,
    ) -> Result<RecordingManifest> {
        let rel = format!("recordings/{}", folder_name_of(dir)?);
        let recording = rebase_recording(&self.data_dir, &manifest.recording, &rel)?;
        if recording == manifest.recording {
            return Ok(manifest);
        }
        let healed = RecordingManifest {
            recording,
            ..manifest
        };
        write_recording_manifest(dir, &healed)?;
        Ok(healed)
    }

    /// Move a parked folder back under `recordings/` (deduping the name if
    /// taken), rebase the manifest's paths onto the new home, and persist
    /// the updated manifest. The manifest is validated BEFORE anything
    /// moves, so a hostile one leaves the parked folder where it is.
    fn unpark(&self, dir: &Path, manifest: RecordingManifest) -> Result<RecordingManifest> {
        let name = folder_name_of(dir)?;
        rebase_recording(
            &self.data_dir,
            &manifest.recording,
            &format!("recordings/_unlinked/{name}"),
        )?;
        let recordings = self.data_dir.join("recordings");
        let mut dest = recordings.join(&name);
        if dest.exists() {
            dest = naming::unique_path(&recordings, &name, "", &|_| false);
        }
        std::fs::rename(dir, &dest)?;
        let new_rel = format!("recordings/{}", folder_name_of(&dest)?);
        let recording = rebase_recording(&self.data_dir, &manifest.recording, &new_rel)?;
        let healed = RecordingManifest {
            recording,
            ..manifest
        };
        write_recording_manifest(&dest, &healed)?;
        Ok(healed)
    }

    /// Note row for a resurrected meeting. Body (scratchpad + blocks) comes
    /// from the folder's `note.json` mirror when present; without it the
    /// note is the same empty stub as before the portability feature.
    /// Derived state (FTS, mirrors) is the caller's job via
    /// `sync_note_derived` once the meeting link is in place.
    fn insert_recovered_note(
        &self,
        note_id: &str,
        title: &str,
        folder_id: Option<&str>,
        created_at: DateTime<Utc>,
        portable: Option<&PortableNote>,
    ) -> Result<()> {
        let created_at = portable.map(|p| p.created_at).unwrap_or(created_at);
        let updated_at = portable.map(|p| p.updated_at).unwrap_or(created_at);
        let scratchpad = portable.map(|p| p.scratchpad.as_str()).unwrap_or("");
        let blocks_json = match portable {
            Some(p) => serde_json::to_string(&p.blocks)?,
            None => "[]".to_string(),
        };
        let disk_path = self.allocate_note_path(&naming::disk_label(created_at, title));
        self.conn.execute(
            "INSERT INTO notes (id, title, folder_id, meeting_id, scratchpad, blocks_json, attachments_json, created_at, updated_at, disk_path)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, '[]', ?6, ?7, ?8)",
            (
                note_id,
                title,
                folder_id,
                scratchpad,
                blocks_json,
                created_at.to_rfc3339(),
                updated_at.to_rfc3339(),
                &disk_path,
            ),
        )?;
        Ok(())
    }

    /// Build (and persist) the manifest for a just-finished recording, plus
    /// the note mirror so in-meeting scratchpad text is portable immediately.
    /// The write itself is filesystem-only and the enrichment is best-effort:
    /// with a broken database this still writes a v1-grade manifest, which is
    /// the whole point of stashing before the database write.
    pub fn stash_recording_manifest(
        &self,
        meeting_id: &str,
        note_id: &str,
        recording: &RecordingRef,
    ) -> Result<()> {
        let Some(rel) = crate::meetings::recording_dir_rel(recording) else {
            return Ok(()); // no folder to stash into
        };
        let mut manifest = RecordingManifest {
            version: MANIFEST_VERSION,
            meeting_id: meeting_id.to_string(),
            note_id: note_id.to_string(),
            ended_at: Utc::now(),
            recording: recording.clone(),
            title: None,
            started_at: None,
            attendees: None,
            attendees_confirmed: None,
            folder_path: None,
            keep_local: None,
            folder_keep_local: None,
            language: self.meeting_language(meeting_id).ok().flatten(),
        };
        let Some(dir) = crate::contained_recordings_dir(&self.data_dir, &rel) else {
            return Err(crate::StorageError::Invalid(
                "recording folder is not under recordings/".into(),
            ));
        };
        if let Ok(meeting) = self.get_meeting(meeting_id) {
            manifest.title = Some(meeting.title);
            manifest.started_at = Some(meeting.started_at);
            manifest.attendees = Some(meeting.attendees);
            manifest.attendees_confirmed = Some(meeting.attendees_confirmed);
        }
        if let Ok(note) = self.get_note(note_id) {
            manifest.title = Some(note.title.clone());
            // Recorded only when the note (and so its folder) is readable;
            // otherwise heal keeps the meeting local.
            manifest.keep_local = self
                .get_meeting_privacy(meeting_id)
                .ok()
                .map(|p| p.keep_local);
            self.fill_folder_path(&mut manifest, note.folder_id.as_deref());
            let _ = write_note_mirror(&dir, &PortableNote::from_note(&note));
        }
        write_recording_manifest(&dir, &manifest)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_storage;
    use fly_core::{Speaker, TranscriptSegment};

    fn rec(folder: &str) -> RecordingRef {
        RecordingRef {
            mic_path: Some(format!("recordings/{folder}/recording.mic.wav")),
            system_path: Some(format!("recordings/{folder}/recording.system.wav")),
            mixed_path: Some(format!("recordings/{folder}/recording.mixed.wav")),
            playback_path: None,
            duration_ms: 61_000,
        }
    }

    fn make_folder(data_dir: &Path, under: &str, folder: &str) -> PathBuf {
        let dir = data_dir.join(under).join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        for f in [
            "recording.mic.wav",
            "recording.system.wav",
            "recording.mixed.wav",
        ] {
            std::fs::write(dir.join(f), b"RIFF").unwrap();
        }
        dir
    }

    /// The core disaster: database recreated from scratch, folder parked in
    /// _unlinked by the orphan sweep. Self-heal moves it back, resurrects
    /// note + meeting under the ORIGINAL ids, and restores the transcript.
    #[test]
    fn parked_folder_with_manifest_is_fully_resurrected() {
        let (tmp, s) = test_storage();
        let folder = "2026-07-13 Big meeting";
        let dir = make_folder(tmp.path(), "recordings/_unlinked", folder);
        let manifest = RecordingManifest {
            version: 1,
            meeting_id: "m-orig".into(),
            note_id: "n-orig".into(),
            ended_at: Utc::now(),
            recording: rec(folder),
            title: None,
            started_at: None,
            attendees: None,
            attendees_confirmed: None,
            folder_path: None,
            keep_local: None,
            folder_keep_local: None,
            language: None,
        };
        write_recording_manifest(&dir, &manifest).unwrap();
        let transcript = Transcript {
            meeting_id: "m-orig".into(),
            language: Some("en".into()),
            engine: "whisper.cpp".into(),
            segments: vec![TranscriptSegment {
                id: "seg-1".into(),
                speaker_key: "mic".into(),
                start_ms: 0,
                end_ms: 900,
                text: "the roadmap is approved".into(),
                words: vec![],
            }],
            speakers: vec![Speaker {
                key: "mic".into(),
                label: "You".into(),
            }],
        };
        std::fs::write(
            dir.join("transcript.json"),
            serde_json::to_string(&transcript).unwrap(),
        )
        .unwrap();

        let report = s.self_heal_recordings().unwrap();
        assert_eq!(report.resurrected, vec!["m-orig".to_string()]);

        // folder back in its normal home
        assert!(tmp.path().join("recordings").join(folder).is_dir());
        assert!(!tmp
            .path()
            .join("recordings/_unlinked")
            .join(folder)
            .exists());
        // rows resurrected under the original ids
        let m = s.get_meeting("m-orig").unwrap();
        assert_eq!(m.title, "Big meeting");
        assert_eq!(m.note_id, "n-orig");
        let recng = m.recording.unwrap();
        assert_eq!(
            recng.mic_path.as_deref(),
            Some(format!("recordings/{folder}/recording.mic.wav").as_str())
        );
        // transcript restored and searchable
        let t = s.get_transcript("m-orig").unwrap().unwrap();
        assert_eq!(t.segments[0].text, "the roadmap is approved");
        assert!(s
            .search("roadmap", 10)
            .unwrap()
            .iter()
            .any(|h| h.note_id == "n-orig"));
        // second run is a no-op
        assert!(s.self_heal_recordings().unwrap().is_empty());
    }

    /// Today's simpler failure: the row survived but end_meeting's write was
    /// lost. Self-heal re-attaches the recording.
    #[test]
    fn unattached_meeting_gets_its_recording_back() {
        let (tmp, s) = test_storage();
        let note = s.create_note("Standup", None).unwrap();
        let meeting = s.create_meeting("Standup", &note.id, &[]).unwrap();
        let folder = "2026-07-13 Standup";
        make_folder(tmp.path(), "recordings", folder);
        s.stash_recording_manifest(&meeting.id, &note.id, &rec(folder))
            .unwrap();

        let report = s.self_heal_recordings().unwrap();
        assert_eq!(report.attached, vec![meeting.id.clone()]);
        let m = s.get_meeting(&meeting.id).unwrap();
        assert!(m.ended_at.is_some());
        assert_eq!(m.recording.unwrap().duration_ms, 61_000);
        assert!(s.self_heal_recordings().unwrap().is_empty());
    }

    /// Healthy meetings (manifest present, recording attached) are no-ops.
    #[test]
    fn attached_meeting_is_untouched() {
        let (tmp, s) = test_storage();
        let note = s.create_note("m", None).unwrap();
        let meeting = s.create_meeting("m", &note.id, &[]).unwrap();
        let folder = "2026-07-13 m";
        make_folder(tmp.path(), "recordings", folder);
        s.stash_recording_manifest(&meeting.id, &note.id, &rec(folder))
            .unwrap();
        s.end_meeting(&meeting.id, &rec(folder)).unwrap();
        assert!(s.self_heal_recordings().unwrap().is_empty());
    }

    /// A corrupt manifest is skipped without stopping the sweep.
    #[test]
    fn bad_manifest_is_skipped() {
        let (tmp, s) = test_storage();
        let dir = make_folder(tmp.path(), "recordings", "2026-07-13 bad");
        std::fs::write(dir.join(RECORDING_MANIFEST), b"{not json").unwrap();
        assert!(s.self_heal_recordings().unwrap().is_empty());
    }

    fn copy_dir(src: &Path, dst: &Path) {
        std::fs::create_dir_all(dst).unwrap();
        for e in std::fs::read_dir(src).unwrap().flatten() {
            let to = dst.join(e.file_name());
            if e.path().is_dir() {
                copy_dir(&e.path(), &to);
            } else {
                std::fs::copy(e.path(), &to).unwrap();
            }
        }
    }

    /// The portability contract: copying `recordings/` to a fresh machine
    /// (new database) and healing restores the meeting with FULL fidelity —
    /// title, exact dates, confirmed attendees, nested folder (reusing a
    /// same-named folder that already exists there), scratchpad, and the
    /// enhanced blocks with their provenance.
    #[test]
    fn copied_recordings_dir_restores_full_meeting_on_fresh_machine() {
        use fly_core::{Attendee, NoteBlock};
        let (tmp_a, a) = test_storage();
        let work = a.create_folder("Work", None).unwrap();
        let ones = a.create_folder("1:1s", Some(&work.id)).unwrap();
        let note = a.create_note("Tina 1-1", Some(&ones.id)).unwrap();
        let meeting = a.create_meeting("Tina 1-1", &note.id, &[]).unwrap();
        let dir = a
            .allocate_meeting_dir("Tina 1-1", meeting.started_at)
            .unwrap();
        std::fs::write(dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(format!(
                "recordings/{}/recording.mixed.wav",
                dir.file_name().unwrap().to_string_lossy()
            )),
            playback_path: None,
            duration_ms: 61_000,
        };
        a.stash_recording_manifest(&meeting.id, &note.id, &rec)
            .unwrap();
        a.end_meeting(&meeting.id, &rec).unwrap();
        a.update_attendees(
            &meeting.id,
            &[Attendee {
                name: "Priya Kapoor".into(),
                email: Some("priya@acme.com".into()),
            }],
        )
        .unwrap();
        a.update_note_scratchpad(&note.id, "- budget approved\n- follow up with dana")
            .unwrap();
        a.update_note_blocks(
            &note.id,
            &[
                NoteBlock::user("## Summary"),
                NoteBlock::ai("Decision: ship it", vec!["seg-1".into()]),
            ],
        )
        .unwrap();
        // edited meeting date must port exactly
        let new_start = "2026-06-01T15:30:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        a.set_meeting_started_at(&meeting.id, new_start).unwrap();
        let want_meeting = a.get_meeting(&meeting.id).unwrap();
        let want_note = a.get_note(&note.id).unwrap();

        // fresh machine: new database, copied recordings dir; "Work" already
        // exists there and must be reused, not duplicated
        let tmp_b = tempfile::tempdir().unwrap();
        copy_dir(
            &tmp_a.path().join("recordings"),
            &tmp_b.path().join("recordings"),
        );
        let b = crate::Storage::open(tmp_b.path()).unwrap();
        let work_b = b.create_folder("Work", None).unwrap();

        let report = b.self_heal_recordings().unwrap();
        assert_eq!(report.resurrected, vec![meeting.id.clone()]);

        let m = b.get_meeting(&meeting.id).unwrap();
        assert_eq!(m.title, "Tina 1-1");
        assert_eq!(m.started_at, want_meeting.started_at);
        assert_eq!(m.ended_at, want_meeting.ended_at);
        assert_eq!(m.attendees, want_meeting.attendees);
        assert!(m.attendees_confirmed);

        let n = b.get_note(&note.id).unwrap();
        assert_eq!(n.title, "Tina 1-1");
        assert_eq!(n.scratchpad, want_note.scratchpad);
        assert_eq!(n.blocks, want_note.blocks);

        // folder path recreated by name under the pre-existing root
        let folders = b.list_folders().unwrap();
        assert_eq!(
            folders.iter().filter(|f| f.name == "Work").count(),
            1,
            "existing folder must be reused, not duplicated"
        );
        let ones_b = folders.iter().find(|f| f.name == "1:1s").unwrap();
        assert_eq!(ones_b.parent_id.as_deref(), Some(work_b.id.as_str()));
        assert_eq!(n.folder_id.as_deref(), Some(ones_b.id.as_str()));

        // restored note is searchable by its body
        assert!(b
            .search("budget", 10)
            .unwrap()
            .iter()
            .any(|h| h.note_id == note.id));
        // second run is a no-op
        assert!(b.self_heal_recordings().unwrap().is_empty());
    }

    /// Manifests written before the portability fields existed (v1: only
    /// meeting_id/note_id/ended_at/recording) must heal exactly as today:
    /// title from the folder name, started_at derived from ended − duration,
    /// unfiled, empty attendees, stub note.
    #[test]
    fn legacy_v1_manifest_still_heals_like_today() {
        let (tmp, s) = test_storage();
        let folder = "2026-07-13 Big meeting";
        let dir = make_folder(tmp.path(), "recordings", folder);
        let ended = "2026-07-13T17:00:00Z".parse::<DateTime<Utc>>().unwrap();
        std::fs::write(
            dir.join(RECORDING_MANIFEST),
            format!(
                r#"{{
  "meeting_id": "m-legacy",
  "note_id": "n-legacy",
  "ended_at": "2026-07-13T17:00:00Z",
  "recording": {{
    "mic_path": "recordings/{folder}/recording.mic.wav",
    "system_path": null,
    "mixed_path": "recordings/{folder}/recording.mixed.wav",
    "playback_path": null,
    "duration_ms": 61000
  }}
}}"#
            ),
        )
        .unwrap();

        let report = s.self_heal_recordings().unwrap();
        assert_eq!(report.resurrected, vec!["m-legacy".to_string()]);
        let m = s.get_meeting("m-legacy").unwrap();
        assert_eq!(m.title, "Big meeting");
        assert_eq!(m.started_at, ended - chrono::Duration::milliseconds(61_000));
        assert_eq!(m.ended_at, Some(ended));
        assert!(m.attendees.is_empty());
        assert!(!m.attendees_confirmed);
        let n = s.get_note("n-legacy").unwrap();
        assert_eq!(n.folder_id, None);
        assert_eq!(n.scratchpad, "");
        assert!(n.blocks.is_empty());
        // A manifest that doesn't record Keep local can't prove the meeting
        // was cloud-eligible: it comes back kept local.
        assert!(s.meeting_keep_local("m-legacy"));
        assert!(s.note_keep_local("n-legacy"));
        assert_eq!(report.kept_local_unconfirmed, vec!["m-legacy".to_string()]);
    }

    fn hostile_manifest(meeting_id: &str, mixed: &str) -> RecordingManifest {
        RecordingManifest {
            version: 2,
            meeting_id: meeting_id.into(),
            note_id: format!("n-{meeting_id}"),
            ended_at: Utc::now(),
            recording: RecordingRef {
                mic_path: None,
                system_path: None,
                mixed_path: Some(mixed.into()),
                playback_path: None,
                duration_ms: 1_000,
            },
            title: Some("hostile".into()),
            started_at: None,
            attendees: None,
            attendees_confirmed: None,
            folder_path: None,
            keep_local: Some(false),
            folder_keep_local: None,
            language: None,
        }
    }

    /// A manifest whose paths point outside the data dir or at another
    /// meeting's folder is rebased onto the folder it was found in: the
    /// resurrected row, and every later manifest/note.json write, stay in
    /// that folder.
    #[test]
    fn hostile_manifest_paths_are_rebased_onto_scanned_folder() {
        let (tmp, s) = test_storage();
        let outside = tempfile::tempdir().unwrap();
        let victim = make_folder(tmp.path(), "recordings", "2026-07-01 Victim");
        let outside_abs = outside.path().join("x.wav").to_string_lossy().into_owned();
        let cases = [
            ("m-abs", outside_abs.as_str()),
            ("m-dotdot", "recordings/../../evil/recording.mixed.wav"),
            (
                "m-other",
                "recordings/2026-07-01 Victim/recording.mixed.wav",
            ),
            ("m-unc", r"\\server\share\recording.mixed.wav"),
        ];
        for (i, (id, path)) in cases.iter().enumerate() {
            let folder = format!("2026-07-1{i} Copied {id}");
            let dir = make_folder(tmp.path(), "recordings", &folder);
            write_recording_manifest(&dir, &hostile_manifest(id, path)).unwrap();
        }

        let report = s.self_heal_recordings().unwrap();
        assert_eq!(report.resurrected.len(), cases.len());
        for (i, (id, _)) in cases.iter().enumerate() {
            let folder = format!("2026-07-1{i} Copied {id}");
            let m = s.get_meeting(id).unwrap();
            let file = match *id {
                "m-abs" => "x.wav",
                _ => "recording.mixed.wav",
            };
            assert_eq!(
                m.recording.unwrap().mixed_path.as_deref(),
                Some(format!("recordings/{folder}/{file}").as_str()),
                "{id} must be rebased onto its own folder"
            );
            // the persisted manifest was rewritten with contained paths
            let on_disk: RecordingManifest = serde_json::from_str(
                &std::fs::read_to_string(
                    tmp.path()
                        .join("recordings")
                        .join(&folder)
                        .join(RECORDING_MANIFEST),
                )
                .unwrap(),
            )
            .unwrap();
            assert!(on_disk
                .recording
                .mixed_path
                .unwrap()
                .starts_with(&format!("recordings/{folder}/")));
        }
        // nothing was written outside, nor into the victim's folder
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(!victim.join(RECORDING_MANIFEST).exists());
        assert!(!victim.join(NOTE_MIRROR).exists());
        assert!(!tmp.path().join("evil").exists());
    }

    /// A file name that isn't a plain name rejects the manifest outright —
    /// for a parked folder, before the folder is moved.
    #[test]
    fn manifest_with_unsafe_file_name_is_rejected() {
        let (tmp, s) = test_storage();
        for (i, bad) in [
            "recordings/x/recording.mixed.wav.",
            "recordings/x/a:stream",
            "recordings/x/NUL",
            "recordings/x/..",
            "",
        ]
        .iter()
        .enumerate()
        {
            let id = format!("m-bad{i}");
            let dir = make_folder(tmp.path(), "recordings/_unlinked", &format!("bad {i}"));
            write_recording_manifest(&dir, &hostile_manifest(&id, bad)).unwrap();
        }
        let report = s.self_heal_recordings().unwrap();
        assert!(report.is_empty(), "{report:?}");
        for i in 0..5 {
            assert!(s.get_meeting(&format!("m-bad{i}")).is_err());
            assert!(tmp
                .path()
                .join(format!("recordings/_unlinked/bad {i}"))
                .is_dir());
        }
    }

    /// Rows healed by older builds may still carry unrebased paths; the
    /// backfill must not write manifest.json/note.json through them.
    #[test]
    fn backfill_never_writes_through_uncontained_row_paths() {
        let (_tmp, s) = test_storage();
        let outside = tempfile::tempdir().unwrap();
        let note = s.create_note("legacy", None).unwrap();
        let meeting = s.create_meeting("legacy", &note.id, &[]).unwrap();
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(format!("{}/x.wav", outside.path().to_string_lossy())),
            playback_path: None,
            duration_ms: 1_000,
        };
        s.end_meeting(&meeting.id, &rec).unwrap();
        let report = s.self_heal_recordings().unwrap();
        assert!(report.refreshed.is_empty());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    /// Startup backfill: a meeting from before this feature (no manifest at
    /// all, no note mirror) gets a v2 manifest + note.json written on the
    /// next sweep, making its folder portable without re-saving the note.
    /// A second sweep rewrites nothing.
    #[test]
    fn startup_backfill_makes_existing_meetings_portable() {
        let (_tmp, s) = test_storage();
        let clients = s.create_folder("Clients", None).unwrap();
        let note = s.create_note("Acme kickoff", Some(&clients.id)).unwrap();
        let meeting = s.create_meeting("Acme kickoff", &note.id, &[]).unwrap();
        let dir = s
            .allocate_meeting_dir("Acme kickoff", meeting.started_at)
            .unwrap();
        std::fs::write(dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(format!(
                "recordings/{}/recording.mixed.wav",
                dir.file_name().unwrap().to_string_lossy()
            )),
            playback_path: None,
            duration_ms: 5_000,
        };
        s.end_meeting(&meeting.id, &rec).unwrap();
        s.update_note_scratchpad(&note.id, "kickoff notes").unwrap();
        // pre-feature folders have neither file
        std::fs::remove_file(dir.join(NOTE_MIRROR)).ok();
        std::fs::remove_file(dir.join(RECORDING_MANIFEST)).ok();

        let report = s.self_heal_recordings().unwrap();
        assert!(report.is_empty(), "nothing to heal, only to backfill");
        assert_eq!(report.refreshed, vec![meeting.id.clone()]);

        let manifest: RecordingManifest =
            serde_json::from_str(&std::fs::read_to_string(dir.join(RECORDING_MANIFEST)).unwrap())
                .unwrap();
        assert_eq!(manifest.version, MANIFEST_VERSION);
        assert_eq!(manifest.title.as_deref(), Some("Acme kickoff"));
        assert_eq!(manifest.started_at, Some(meeting.started_at));
        assert_eq!(manifest.folder_path, Some(vec!["Clients".to_string()]));
        let mirror = std::fs::read_to_string(dir.join(NOTE_MIRROR)).unwrap();
        assert!(mirror.contains("kickoff notes"));

        let again = s.self_heal_recordings().unwrap();
        assert!(again.refreshed.is_empty(), "backfill must be idempotent");
    }

    /// A meeting's language travels with its folder; a manifest from before
    /// it existed leaves the meeting following the default.
    #[test]
    fn language_survives_a_move_to_another_computer() {
        let (tmp, s) = test_storage();
        let made = |title: &str| {
            let note = s.create_note(title, None).unwrap();
            let m = s.create_meeting(title, &note.id, &[]).unwrap();
            let dir = s.allocate_meeting_dir(title, m.started_at).unwrap();
            let folder = dir.file_name().unwrap().to_string_lossy().into_owned();
            std::fs::write(dir.join("recording.mixed.wav"), b"RIFF").unwrap();
            let rec = rec(&folder);
            s.stash_recording_manifest(&m.id, &note.id, &rec).unwrap();
            s.end_meeting(&m.id, &rec).unwrap();
            (m.id, dir)
        };
        let (mixed, dir) = made("Mixed");
        let (older, older_dir) = made("Older");
        let on_disk = |dir: &Path| std::fs::read_to_string(dir.join(RECORDING_MANIFEST)).unwrap();
        s.set_meeting_language(&mixed, Some("hi-en")).unwrap();
        assert!(on_disk(&dir).contains(r#""language": "hi-en""#));
        // nothing chosen: the manifest is what earlier builds wrote
        assert!(!on_disk(&older_dir).contains("language"));

        let (tmp2, s2) = test_storage();
        copy_dir(
            &tmp.path().join("recordings"),
            &tmp2.path().join("recordings"),
        );
        assert_eq!(s2.self_heal_recordings().unwrap().resurrected.len(), 2);
        assert_eq!(
            s2.meeting_language(&mixed).unwrap().as_deref(),
            Some("hi-en")
        );
        assert_eq!(s2.meeting_language(&older).unwrap(), None);
    }

    /// A copied-in manifest whose note or meeting id isn't a plain id is
    /// rejected outright: no rows, nothing moved, nothing outside touched.
    #[test]
    fn manifest_with_unsafe_ids_is_rejected() {
        let (tmp, s) = test_storage();
        let outside = tempfile::tempdir().unwrap();
        let canary = outside.path().join("canary");
        std::fs::create_dir_all(&canary).unwrap();
        std::fs::write(canary.join("keep.txt"), b"x").unwrap();
        let abs = canary.to_string_lossy().into_owned();
        let bad_ids = [
            "..",
            "../canary",
            "../../../canary",
            r"..\..\canary",
            abs.as_str(),
            r"\\server\share",
            "a/b",
            "",
            "n.1",
        ];
        let mut parked = Vec::new();
        for (i, bad) in bad_ids.iter().enumerate() {
            for (j, field) in ["note_id", "meeting_id"].iter().enumerate() {
                let folder = format!("2026-07-2{j} Copied {i}");
                let under = if i % 2 == 0 {
                    "recordings"
                } else {
                    "recordings/_unlinked"
                };
                let dir = make_folder(tmp.path(), under, &folder);
                let mut m = hostile_manifest(
                    &format!("m-{i}-{j}"),
                    &format!("recordings/{folder}/recording.mixed.wav"),
                );
                match *field {
                    "note_id" => m.note_id = (*bad).to_string(),
                    _ => m.meeting_id = (*bad).to_string(),
                }
                write_recording_manifest(&dir, &m).unwrap();
                if under.ends_with("_unlinked") {
                    parked.push(dir);
                }
            }
        }

        let report = s.self_heal_recordings().unwrap();
        assert!(report.is_empty(), "{report:?}");
        let rows = |table: &str| -> i64 {
            s.conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(rows("notes"), 0);
        assert_eq!(rows("meetings"), 0);
        for dir in parked {
            assert!(dir.is_dir(), "a rejected parked folder stays parked");
        }
        assert!(canary.join("keep.txt").is_file());
    }

    /// Whatever a stored note id holds, deletes and attachment writes stay
    /// inside the app's own folders.
    #[test]
    fn unsafe_note_ids_never_reach_outside_the_app_folders() {
        let (tmp, s) = test_storage();
        let outside = tempfile::tempdir().unwrap();
        let canary_out = outside.path().join("canary");
        std::fs::create_dir_all(&canary_out).unwrap();
        std::fs::write(canary_out.join("keep.txt"), b"x").unwrap();
        let canary_in = tmp.path().join("canary");
        std::fs::create_dir_all(&canary_in).unwrap();
        std::fs::write(canary_in.join("keep.txt"), b"x").unwrap();
        let src = outside.path().join("report.pdf");
        std::fs::write(&src, b"%PDF").unwrap();
        let abs = canary_out.to_string_lossy().into_owned();

        for id in ["..", "../canary", r"..\canary", abs.as_str()] {
            s.insert_recovered_note(id, "Old heal", None, Utc::now(), None)
                .unwrap();
            assert!(s.note_attachments_dir(id).is_none(), "{id:?}");
            assert!(s.add_attachment(id, &src).is_err(), "{id:?}");
            assert!(s
                .add_attachment_in_place(id, "attachments/x/y.mp4")
                .is_err());
            s.delete_note(id).unwrap();
            assert!(canary_out.join("keep.txt").is_file(), "{id:?}");
            assert!(canary_in.join("keep.txt").is_file(), "{id:?}");
            assert!(tmp.path().join("recordings").is_dir(), "{id:?}");
            assert!(tmp.path().join(crate::Storage::DB_FILE).is_file(), "{id:?}");
        }
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 2);
    }

    /// One recorded meeting in `folder`: folder on disk, stashed manifest,
    /// recording attached.
    fn recorded(s: &crate::Storage, title: &str, folder: Option<&str>) -> (String, String) {
        let note = s.create_note(title, folder).unwrap();
        let meeting = s.create_meeting(title, &note.id, &[]).unwrap();
        let dir = s.allocate_meeting_dir(title, meeting.started_at).unwrap();
        std::fs::write(dir.join("recording.mixed.wav"), b"RIFF").unwrap();
        let rec = RecordingRef {
            mic_path: None,
            system_path: None,
            mixed_path: Some(format!(
                "recordings/{}/recording.mixed.wav",
                dir.file_name().unwrap().to_string_lossy()
            )),
            playback_path: None,
            duration_ms: 1_000,
        };
        s.stash_recording_manifest(&meeting.id, &note.id, &rec)
            .unwrap();
        s.end_meeting(&meeting.id, &rec).unwrap();
        (note.id, meeting.id)
    }

    /// A fresh store holding a copy of `from`'s `recordings/`, after
    /// `prepare` ran on its (empty) database.
    fn copy_to_fresh_store(
        from: &Path,
        prepare: impl FnOnce(&crate::Storage),
    ) -> (tempfile::TempDir, crate::Storage) {
        let tmp = tempfile::tempdir().unwrap();
        let s = crate::Storage::open(tmp.path()).unwrap();
        prepare(&s);
        copy_dir(&from.join("recordings"), &tmp.path().join("recordings"));
        (tmp, s)
    }

    /// Keep local travels with a copied folder: set on the note, or on a
    /// folder above it (turned on after the recording, so the manifest was
    /// rewritten), it is still set after healing into a fresh store. A
    /// meeting that wasn't kept local stays cloud-eligible.
    #[test]
    fn keep_local_survives_heal_into_a_fresh_store() {
        let (tmp_a, a) = test_storage();
        let clients = a.create_folder("Clients", None).unwrap();
        let acme = a.create_folder("Acme", Some(&clients.id)).unwrap();
        let (n_folder, m_folder) = recorded(&a, "Acme sync", Some(&acme.id));
        let (n_own, m_own) = recorded(&a, "Private 1-1", None);
        let (n_open, m_open) = recorded(&a, "All hands", None);
        a.set_folder_keep_local(&clients.id, true).unwrap();
        a.set_note_keep_local(&n_own, true).unwrap();

        // a store where the folders don't exist yet: recreated, flagged
        let (_tmp_b, b) = copy_to_fresh_store(tmp_a.path(), |_| {});
        let report = b.self_heal_recordings().unwrap();
        assert_eq!(report.resurrected.len(), 3);
        assert!(report.kept_local_unconfirmed.is_empty(), "{report:?}");
        assert!(b.meeting_keep_local(&m_folder) && b.note_keep_local(&n_folder));
        assert!(b.meeting_keep_local(&m_own) && b.note_keep_local(&n_own));
        assert!(!b.meeting_keep_local(&m_open) && !b.note_keep_local(&n_open));
        let folders = b.list_folders().unwrap();
        let clients_b = folders.iter().find(|f| f.name == "Clients").unwrap();
        assert_eq!(b.local_only_folders().unwrap(), vec![clients_b.id.clone()]);
        // carried by the recreated folder, not stamped on the meeting
        assert!(!b.get_meeting_privacy(&m_folder).unwrap().keep_local);

        // a store where "Clients" already exists, not kept local: the folder
        // is reused as it is, and the meeting carries the flag itself
        let (_tmp_c, c) = copy_to_fresh_store(tmp_a.path(), |c| {
            c.create_folder("Clients", None).unwrap();
        });
        c.self_heal_recordings().unwrap();
        assert!(c.local_only_folders().unwrap().is_empty());
        assert!(c.meeting_keep_local(&m_folder) && c.note_keep_local(&n_folder));
        assert!(c.get_meeting_privacy(&m_folder).unwrap().keep_local);
        assert!(c.meeting_keep_local(&m_own));
        assert!(!c.meeting_keep_local(&m_open));
    }

    /// A manifest that records the folder path but not the folder flags
    /// (an older v2 file) can't prove the meeting was cloud-eligible.
    #[test]
    fn unrecorded_folder_flags_heal_kept_local() {
        let (tmp, s) = test_storage();
        let folder = "2026-07-13 Board prep";
        let dir = make_folder(tmp.path(), "recordings", folder);
        let mut m = hostile_manifest("m-v2", &format!("recordings/{folder}/recording.mixed.wav"));
        m.version = 2;
        m.folder_path = Some(vec!["Board".into()]);
        m.keep_local = Some(false);
        m.folder_keep_local = None;
        write_recording_manifest(&dir, &m).unwrap();
        s.self_heal_recordings().unwrap();
        assert!(s.meeting_keep_local("m-v2"));
    }

    /// Toggling Keep local rewrites the manifests it affects, and the
    /// startup backfill adds the flags to a manifest that lacks them.
    #[test]
    fn manifests_follow_keep_local_changes() {
        let (tmp, s) = test_storage();
        let team = s.create_folder("Team", None).unwrap();
        let (note_id, meeting_id) = recorded(&s, "Weekly", Some(&team.id));
        let dir = s
            .get_meeting(&meeting_id)
            .unwrap()
            .recording
            .as_ref()
            .and_then(crate::meetings::recording_dir_rel)
            .map(|r| tmp.path().join(r))
            .unwrap();
        let read = || -> RecordingManifest {
            serde_json::from_str(&std::fs::read_to_string(dir.join(RECORDING_MANIFEST)).unwrap())
                .unwrap()
        };
        assert_eq!(read().keep_local, Some(false));
        assert_eq!(read().folder_keep_local, Some(vec![false]));
        s.set_note_keep_local(&note_id, true).unwrap();
        assert_eq!(read().keep_local, Some(true));
        s.set_note_keep_local(&note_id, false).unwrap();
        s.set_folder_keep_local(&team.id, true).unwrap();
        assert_eq!(read().keep_local, Some(false));
        assert_eq!(read().folder_keep_local, Some(vec![true]));
        assert_eq!(read().recorded_keep_local(), Some(true));

        // an older manifest without the flags gets them from the database
        let mut old = read();
        old.version = 2;
        old.keep_local = None;
        old.folder_keep_local = None;
        write_recording_manifest(&dir, &old).unwrap();
        let report = s.self_heal_recordings().unwrap();
        assert_eq!(report.refreshed, vec![meeting_id]);
        let back = read();
        assert_eq!(back.version, MANIFEST_VERSION);
        assert_eq!(back.keep_local, Some(false));
        assert_eq!(back.folder_keep_local, Some(vec![true]));
    }

    /// Ids are lowercase only, so an id that differs from another only in
    /// letter case never gets a folder of its own: on a file system that
    /// ignores case it would be the other note's folder.
    #[test]
    fn ids_that_differ_only_in_case_never_share_a_folder() {
        let (tmp, s) = test_storage();
        let real = s.create_note("Real", None).unwrap();
        let src = tmp.path().join("r.pdf");
        std::fs::write(&src, b"x").unwrap();
        s.add_attachment(&real.id, &src).unwrap();
        let real_dir = s.note_attachments_dir(&real.id).unwrap();
        assert!(real_dir.is_dir());

        let upper = real.id.to_ascii_uppercase();
        assert_ne!(upper, real.id);
        assert!(!crate::safe_path::is_safe_id(&upper));
        assert!(s.note_attachments_dir(&upper).is_none());
        s.insert_recovered_note(&upper, "Other", None, Utc::now(), None)
            .unwrap();
        assert!(s.add_attachment(&upper, &src).is_err());
        s.delete_note(&upper).unwrap();
        assert!(real_dir.is_dir(), "the real note's attachments stay");
        assert_eq!(std::fs::read_dir(&real_dir).unwrap().count(), 1);

        // the scratch dir and the legacy transcript name keep them apart too
        assert_ne!(
            crate::scratch::meeting_scratch_dir(tmp.path(), &upper),
            crate::scratch::meeting_scratch_dir(tmp.path(), &real.id)
        );
        assert_ne!(
            crate::scratch::id_component(&upper),
            crate::scratch::id_component(&real.id)
        );
    }

    /// A manifest whose ids are upper case or a reserved device name is
    /// rejected like any other unsafe id.
    #[test]
    fn manifest_ids_must_be_lowercase_plain_names() {
        let (tmp, s) = test_storage();
        let ids = ["M-ORIG", "N-Orig", "con", "nul", "com1"];
        for (i, bad) in ids.iter().enumerate() {
            let folder = format!("2026-07-1{i} Upper {i}");
            let dir = make_folder(tmp.path(), "recordings", &folder);
            let mut m = hostile_manifest(
                &format!("m-ok-{i}"),
                &format!("recordings/{folder}/recording.mixed.wav"),
            );
            if i % 2 == 0 {
                m.meeting_id = (*bad).to_string();
            } else {
                m.note_id = (*bad).to_string();
            }
            write_recording_manifest(&dir, &m).unwrap();
        }
        let report = s.self_heal_recordings().unwrap();
        assert!(report.is_empty(), "{report:?}");
        let notes: i64 = s
            .conn
            .query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(notes, 0);
    }

    /// Keep local turned on while the manifest still says "not kept local"
    /// (its refresh never landed): the startup backfill brings the file up
    /// to date, so a copy of the folder heals kept local.
    #[test]
    fn keep_local_in_the_database_reaches_a_stale_manifest() {
        let (tmp, s) = test_storage();
        let team = s.create_folder("Team", None).unwrap();
        let (note_id, meeting_id) = recorded(&s, "Weekly", Some(&team.id));
        // flags changed behind the manifest's back
        s.conn
            .execute(
                "UPDATE meetings SET keep_local = 1 WHERE note_id = ?1",
                [&note_id],
            )
            .unwrap();
        s.conn
            .execute(
                "UPDATE folders SET keep_local = 1 WHERE id = ?1",
                [&team.id],
            )
            .unwrap();
        let report = s.self_heal_recordings().unwrap();
        assert_eq!(report.refreshed, vec![meeting_id.clone()]);

        let (_tmp_b, b) = copy_to_fresh_store(tmp.path(), |_| {});
        b.self_heal_recordings().unwrap();
        assert!(b.meeting_keep_local(&meeting_id));
        assert!(b.get_meeting_privacy(&meeting_id).unwrap().keep_local);
        assert_eq!(b.local_only_folders().unwrap().len(), 1);
    }

    /// Heal reports the meetings it kept local only because their manifest
    /// didn't say, and not the ones whose manifest recorded it.
    #[test]
    fn heal_reports_meetings_kept_local_without_a_recorded_setting() {
        let (tmp_a, a) = test_storage();
        let (_, m_recorded) = recorded(&a, "Recorded", None);
        let (n_local, m_local) = recorded(&a, "Local", None);
        a.set_note_keep_local(&n_local, true).unwrap();
        let (_tmp_b, b) = copy_to_fresh_store(tmp_a.path(), |_| {});
        // one manifest from an older build: no Keep local fields
        let dir = b.data_dir.join("recordings").join(
            std::fs::read_dir(b.data_dir.join("recordings"))
                .unwrap()
                .flatten()
                .find(|e| {
                    std::fs::read_to_string(e.path().join(RECORDING_MANIFEST))
                        .is_ok_and(|t| t.contains(&m_recorded))
                })
                .unwrap()
                .file_name(),
        );
        let mut old: RecordingManifest =
            serde_json::from_str(&std::fs::read_to_string(dir.join(RECORDING_MANIFEST)).unwrap())
                .unwrap();
        old.version = 2;
        old.keep_local = None;
        old.folder_keep_local = None;
        write_recording_manifest(&dir, &old).unwrap();

        let report = b.self_heal_recordings().unwrap();
        assert_eq!(report.resurrected.len(), 2);
        assert_eq!(report.kept_local_unconfirmed, vec![m_recorded.clone()]);
        assert!(b.meeting_keep_local(&m_recorded));
        assert!(b.meeting_keep_local(&m_local));
    }

    /// `note.json` keeps its own version: a manifest-only schema change
    /// doesn't make it look like a future format to an older build.
    #[test]
    fn note_mirror_version_is_independent_of_the_manifest() {
        let (_tmp, s) = test_storage();
        let note = s.create_note("n", None).unwrap();
        assert_eq!(PortableNote::from_note(&note).version, NOTE_MIRROR_VERSION);
        assert_eq!(NOTE_MIRROR_VERSION, 2);
        assert_eq!(MANIFEST_VERSION, 3);
    }
}
