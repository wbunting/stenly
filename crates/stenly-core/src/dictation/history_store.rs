//! The GUI and CLI share the same history. Keep the sibling lock across the
//! entire read-modify-rename operation: the history inode itself is replaced.
use super::Dictation;
use anyhow::Result;
#[cfg(test)]
use chrono::{DateTime, Local};
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::PathBuf,
};

pub(super) fn last(path: &std::path::Path) -> Option<Dictation> {
    let data = fs::read_to_string(path).ok()?;
    let mut latest = None;
    for line in data.lines() {
        latest = Some(serde_json::from_str(line).ok()?);
    }
    latest
}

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
    entries: Vec<Dictation>,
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

    /// Import is additive, unlike normal recording retention. Never make room
    /// for an import by evicting a saved transcript or its audio.
    pub(super) fn import_newest(
        mut self,
        newest_first: impl Iterator<Item = Dictation>,
        limit: usize,
    ) -> Result<usize> {
        let before = self.entries.len();
        let free = limit.saturating_sub(before);
        if free == 0 {
            return Ok(0);
        }
        let mut have: std::collections::HashSet<_> =
            self.entries.iter().map(|d| d.at.timestamp()).collect();
        self.entries.extend(
            newest_first
                .filter(|d| have.insert(d.at.timestamp()))
                .take(free),
        );
        let added = self.entries.len() - before;
        if added > 0 {
            self.entries.sort_by_key(|d| d.at);
            self.commit()?;
        }
        Ok(added)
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

    // Timestamps can repeat in legacy or imported history. Never guess if a
    // row has changed, disappeared or has an indistinguishable duplicate.
    fn selected_index(&self, selected: &Dictation) -> Result<usize> {
        let mut matches = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, d)| *d == selected);
        let (index, _) = matches
            .next()
            .ok_or_else(|| anyhow::anyhow!("dictation changed or removed"))?;
        anyhow::ensure!(matches.next().is_none(), "ambiguous dictation");
        Ok(index)
    }

    pub(super) fn update(
        mut self,
        selected: &Dictation,
        text: String,
        enhanced: Option<String>,
    ) -> Result<Dictation> {
        anyhow::ensure!(!text.trim().is_empty(), "no words recognized");
        let index = self.selected_index(selected)?;
        let enhanced = enhanced.filter(|s| !s.trim().is_empty());
        let updated = Dictation {
            text,
            enhanced,
            ..selected.clone()
        };
        self.entries[index] = updated.clone();
        self.commit()?;
        Ok(updated)
    }

    pub(super) fn delete(mut self, selected: &Dictation) -> Result<DeleteOutcome> {
        let index = self.selected_index(selected)?;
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

    fn commit(&self) -> Result<()> {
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
    fn import_only_fills_free_slots_and_preserves_existing_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.jsonl");
        let lock = || History::lock(file.clone()).unwrap();
        for second in [1, 4] {
            record_with_audio(file.clone(), entry(second), &[0.; 160], 2).unwrap();
        }
        let original = fs::read(&file).unwrap();
        let rows = lock().entries;
        let wavs = || {
            rows.iter()
                .map(|d| fs::read(d.audio.as_ref().unwrap()).unwrap())
                .collect::<Vec<_>>()
        };
        let audio = wavs();
        let import = |limit| {
            lock()
                .import_newest([6, 6, 4, 3, 2].into_iter().map(entry), limit)
                .unwrap()
        };
        for limit in [2, 1, 0] {
            assert_eq!(import(limit), 0);
            assert_eq!(fs::read(&file).unwrap(), original);
        }
        assert_eq!(import(4), 2);
        assert_eq!(
            lock().entries,
            vec![rows[0].clone(), entry(3), rows[1].clone(), entry(6)]
        );
        assert_eq!(import(5), 1);
        assert_eq!(import(6), 0);
        assert_eq!(wavs(), audio);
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
        let valid = fs::read(&file).unwrap();
        let malformed = [b"broken\n".as_slice(), &valid].concat();
        fs::write(&file, &malformed).unwrap();
        assert!(save(entry(2)).is_err());
        assert_eq!(fs::read(&file).unwrap(), malformed);
        assert_eq!(fs::read(&previous).unwrap(), original);
        assert_eq!(fs::read_dir(previous.parent().unwrap()).unwrap().count(), 1);
        assert!(
            last(&file).is_none(),
            "must not replay the older valid entry"
        );
        fs::write(&file, valid).unwrap();
        save(entry(3)).unwrap();
        assert_eq!(last(&file).unwrap().text, entry(3).text);
    }

    #[test]
    fn equal_timestamps_use_the_exact_selected_entry() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.jsonl");
        let lock = || History::lock(file.clone()).unwrap();
        for text in ["first", "second"] {
            let row = Dictation {
                text: text.into(),
                enhanced: Some(format!("Edited {text}")),
                ..entry(1)
            };
            record_with_audio(file.clone(), row, &[0.; 160], 10).unwrap();
        }
        let rows = lock().entries;
        let selected = rows
            .iter()
            .rev()
            .find(|d| d.output().contains("second"))
            .unwrap();
        let wav = selected.audio.as_ref().unwrap();
        let original = fs::read(wav).unwrap();
        assert!(lock().update(selected, "  ".into(), None).is_err());
        assert_eq!(lock().entries, rows);
        assert_eq!(fs::read(wav).unwrap(), original);
        let changed = lock().update(selected, "Revised".into(), None).unwrap();
        assert!(lock().delete(selected).is_err(), "reject stale selection");
        assert_eq!(lock().entries, vec![rows[0].clone(), changed.clone()]);
        lock().delete(&changed).unwrap();
        assert!(!wav.exists());
        assert!(rows[0].audio.as_ref().unwrap().exists());
        assert_eq!(lock().entries, vec![rows[0].clone()]);
        lock().append(&rows[0], 10).unwrap();
        assert!(lock().delete(&rows[0]).is_err());
        assert!(lock().update(&rows[0], "Revised".into(), None).is_err());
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
            deleting.delete(&entry(1)).unwrap();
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
        let delete = || History::lock(file.clone())?.delete(&row);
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
            lock().delete(&row).unwrap(),
            DeleteOutcome::AudioCleanupFailed
        );
        assert!(lock().entries.is_empty());
    }
}
