//! The GUI and CLI share the same history. Keep the sibling lock across the
//! entire read-modify-rename operation: the history inode itself is replaced.
use super::Dictation;
use anyhow::Result;
use chrono::{DateTime, Local};
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::PathBuf,
};

fn new_audio(dir: &std::path::Path, samples: &[f32]) -> Result<tempfile::TempPath> {
    fs::create_dir_all(dir)?;
    let (file, path) = tempfile::Builder::new()
        .prefix("dictation-")
        .suffix(".wav")
        .tempfile_in(dir)?
        .into_parts();
    let mut sink = crate::audio::WavSink::from_file(file)?;
    sink.write(samples)?;
    sink.finish()?;
    Ok(path)
}

pub(super) fn record_with_audio(
    path: PathBuf,
    mut entry: Dictation,
    samples: &[f32],
    limit: usize,
) -> Result<()> {
    if limit == 0 {
        return Ok(());
    }
    // Keep the uniquely created path guarded through every fallible step,
    // including lock acquisition, parsing, and the final history rename.
    let audio = new_audio(&path.with_file_name("audio"), samples)
        .inspect_err(|_| tracing::warn!("couldn't save dictation audio; saving text only"))
        .ok();
    entry.audio = audio.as_ref().map(|p| p.to_path_buf());
    History::lock(path)?.append(&entry, limit)?;
    if let Some(mut audio) = audio {
        audio.disable_cleanup(true);
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Complete,
    AudioCleanupFailed,
}

pub(super) struct History {
    _lock: File,
    path: PathBuf,
    /// Oldest first, as stored on disk.
    pub(super) entries: Vec<Dictation>,
}

impl History {
    pub(super) fn lock(path: PathBuf) -> Result<Self> {
        fs::create_dir_all(path.parent().expect("history has a parent"))?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        // The display reader can skip damaged rows; a writer must never discard them.
        let entries = match fs::read_to_string(&path) {
            Ok(s) => s
                .lines()
                .map(serde_json::from_str)
                .collect::<serde_json::Result<_>>()?,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            _lock: lock,
            path,
            entries,
        })
    }

    pub(super) fn append(mut self, entry: &Dictation, limit: usize) -> Result<()> {
        self.entries.push(entry.clone());
        self.trim(limit)
    }

    pub(super) fn trim(mut self, limit: usize) -> Result<()> {
        let count = self.entries.len().saturating_sub(limit);
        let removed: Vec<_> = self.entries.drain(..count).collect();
        self.commit()?;
        for entry in removed {
            self.cleanup(entry);
        }
        Ok(())
    }

    pub(super) fn delete(mut self, at: DateTime<Local>) -> Result<DeleteOutcome> {
        let Some(index) = self.entries.iter().position(|d| d.at == at) else {
            return Ok(DeleteOutcome::Complete);
        };
        let removed = self.entries.remove(index);
        self.commit()?;
        Ok(self.cleanup(removed))
    }

    fn cleanup(&self, removed: Dictation) -> DeleteOutcome {
        if let Some(path) = removed.audio
            && !self.entries.iter().any(|d| d.audio.as_ref() == Some(&path))
            && let Err(e) = fs::remove_file(path)
            && e.kind() != ErrorKind::NotFound
        {
            tracing::warn!(kind = ?e.kind(), "history saved but dictation audio cleanup failed");
            return DeleteOutcome::AudioCleanupFailed;
        }
        DeleteOutcome::Complete
    }

    pub(super) fn commit(&self) -> Result<()> {
        let tmp = self.path.with_extension("tmp");
        let mut data = Vec::new();
        for entry in &self.entries {
            serde_json::to_writer(&mut data, entry)?;
            data.push(b'\n');
        }
        fs::write(&tmp, data)?;
        fs::rename(tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(second: i64) -> Dictation {
        Dictation {
            at: DateTime::from_timestamp(second, 0)
                .unwrap()
                .with_timezone(&Local),
            text: format!("Example {second}"),
            duration: 1.,
            enhanced: None,
            audio: None,
            app: None,
        }
    }

    #[test]
    fn failed_append_only_removes_the_uncommitted_recording() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.jsonl");
        let save = |row| record_with_audio(file.clone(), row, &[0.; 160], 1);
        save(entry(1)).unwrap();
        let previous = History::lock(file.clone()).unwrap().entries[0]
            .audio
            .clone()
            .unwrap();
        let original = fs::read(&previous).unwrap();
        let malformed = [fs::read(&file).unwrap(), b"broken\n".to_vec()].concat();
        fs::write(&file, &malformed).unwrap();
        assert!(save(entry(2)).is_err());
        assert_eq!(fs::read(&file).unwrap(), malformed);
        assert_eq!(fs::read(&previous).unwrap(), original);
        assert_eq!(fs::read_dir(previous.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn concurrent_append_and_delete_preserve_both_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.jsonl");
        let lock = || History::lock(file.clone()).unwrap();
        lock().append(&entry(1), 10).unwrap();
        std::thread::scope(|scope| {
            let deleting = lock();
            let appending = scope.spawn(|| lock().append(&entry(2), 10).unwrap());
            deleting.delete(entry(1).at).unwrap();
            appending.join().unwrap();
        });
        assert_eq!(lock().entries, vec![entry(2)]);
    }

    #[test]
    fn failed_read_or_commit_keeps_history_and_audio() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.jsonl");
        let audio = dir.path().join("clip.wav");
        fs::write(&audio, b"synthetic").unwrap();
        let row = Dictation {
            audio: Some(audio.clone()),
            ..entry(1)
        };
        let delete = || History::lock(file.clone())?.delete(row.at);
        History::lock(file.clone())
            .unwrap()
            .append(&row, 10)
            .unwrap();
        let original = fs::read(&file).unwrap();
        fs::create_dir(file.with_extension("tmp")).unwrap();
        assert!(delete().is_err());
        assert_eq!(fs::read(&file).unwrap(), original);
        fs::remove_dir(file.with_extension("tmp")).unwrap();
        for damaged in [b"{broken".as_slice(), b"\xff"] {
            let bytes = [original.as_slice(), damaged].concat();
            fs::write(&file, &bytes).unwrap();
            assert!(delete().is_err());
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }
        assert_eq!(fs::read(audio).unwrap(), b"synthetic");
    }

    #[test]
    fn cleanup_failure_is_distinct_from_history_failure() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.jsonl");
        let lock = || History::lock(file.clone()).unwrap();
        let row = Dictation {
            audio: Some(dir.path().to_owned()),
            ..entry(1)
        };
        lock().append(&row, 10).unwrap();
        assert_eq!(
            lock().delete(row.at).unwrap(),
            DeleteOutcome::AudioCleanupFailed
        );
        assert!(lock().entries.is_empty());
    }
}
