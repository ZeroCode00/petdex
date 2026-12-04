//! Observe Codex's local turn journal without changing Codex hooks or its notify command.

use crate::activity_watch::{self, ActivitySource, Monitor};
use petdex_core::reconcile::parse_codex_lifecycle;
use petdex_core::{AgentEvent, AttentionCoordinator, CodingAgent, SessionStatus};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_TAIL: u64 = 4 * 1024 * 1024;
const ACTIVE_WINDOW: Duration = Duration::from_secs(15 * 60);
const HEARTBEAT: Duration = Duration::from_secs(30);
const MAX_TRACKED: usize = 64;
static WATCHING: AtomicBool = AtomicBool::new(false);

fn sessions_root() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".codex"))
        })?;
    Some(home.join("sessions"))
}

pub(crate) fn watch(coordinator: Arc<Mutex<AttentionCoordinator>>) -> Option<Monitor> {
    activity_watch::watch(
        sessions_root()?,
        "petdex-codex",
        Reader::default(),
        coordinator,
        Some(&WATCHING),
    )
}

pub(crate) fn is_watching() -> bool {
    WATCHING.load(Ordering::Relaxed)
}

impl ActivitySource for Reader {
    fn matches(&self, path: &Path) -> bool {
        session_id(path).is_some()
    }
    fn initial_files(&self, root: &Path) -> Vec<PathBuf> {
        recent_journals(root)
    }
    fn on_change(&mut self, path: &Path, initial: bool) -> Vec<AgentEvent> {
        self.observe(path, initial).into_iter().collect()
    }
}

fn recent_journals(root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    // Codex places rollouts under YYYY/MM/DD. Notifications also cover resumed older rollouts.
    for _ in 0..3 {
        dirs = dirs
            .into_iter()
            .flat_map(|dir| {
                let mut children: Vec<_> = fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|entry| entry.path())
                    .collect();
                children.sort_unstable_by(|a, b| b.cmp(a));
                children.truncate(2);
                children
            })
            .collect();
    }
    let mut paths: Vec<_> = dirs
        .iter()
        .flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten())
        .filter_map(|entry| {
            let path = entry.path();
            session_id(&path)?;
            let time = entry.metadata().ok()?.modified().ok()?;
            (time.elapsed().unwrap_or_default() <= ACTIVE_WINDOW).then_some((time, path))
        })
        .collect();
    paths.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    paths
        .into_iter()
        .take(MAX_TRACKED)
        .map(|(_, path)| path)
        .collect()
}

fn session_id(path: &Path) -> Option<&str> {
    let name = path.file_stem()?.to_str()?.strip_prefix("rollout-")?;
    if path.extension()?.to_str()? != "jsonl" {
        return None;
    }
    let id = name.get(name.len().checked_sub(36)?..)?;
    id.bytes()
        .enumerate()
        .all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
        .then_some(id)
}

struct Seen {
    offset: u64,
    modified: SystemTime,
    status: Option<SessionStatus>,
    checked: Instant,
    published: Option<Instant>,
}

#[derive(Default)]
struct Reader {
    seen: HashMap<PathBuf, Seen>,
    tail: Vec<u8>,
}

impl Reader {
    fn observe(&mut self, path: &Path, initial: bool) -> Option<AgentEvent> {
        let id = session_id(path)?;
        let mut file = File::open(path).ok()?;
        let metadata = file.metadata().ok()?;
        let modified = metadata.modified().ok()?;
        let now = Instant::now();
        if self.seen.len() >= MAX_TRACKED && !self.seen.contains_key(path) {
            let oldest = self
                .seen
                .iter()
                .min_by_key(|(_, state)| state.checked)
                .map(|(p, _)| p.clone());
            if let Some(oldest) = oldest {
                self.seen.remove(&oldest);
            }
        }
        let seen = self.seen.entry(path.to_path_buf()).or_insert(Seen {
            offset: 0,
            modified: UNIX_EPOCH,
            status: None,
            checked: now,
            published: None,
        });
        let len = metadata.len();
        if seen.modified == modified && seen.offset == len {
            return None;
        }
        let previous_offset = if seen.offset <= len { seen.offset } else { 0 };
        let start = previous_offset.max(len.saturating_sub(MAX_TAIL));
        file.seek(SeekFrom::Start(start)).ok()?;
        self.tail.clear();
        file.take(len - start).read_to_end(&mut self.tail).ok()?;
        let end = self.tail.iter().rposition(|&b| b == b'\n')? + 1;
        let first = if start > previous_offset {
            self.tail.iter().position(|&b| b == b'\n')? + 1
        } else {
            0
        };
        let latest = self.tail[first..end]
            .split(|&b| b == b'\n')
            .rev()
            .filter_map(|line| std::str::from_utf8(line).ok())
            .find_map(parse_codex_lifecycle);
        seen.offset = start + end as u64;
        seen.modified = modified;
        seen.checked = now;

        let status = latest.or(seen.status)?;
        let changed = Some(status) != seen.status;
        seen.status = Some(status);
        let heartbeat = status == SessionStatus::Running
            && seen
                .published
                .is_some_and(|time| now.duration_since(time) >= HEARTBEAT);
        if (!changed && !heartbeat) || (initial && status != SessionStatus::Running) {
            return None;
        }
        seen.published = Some(now);
        Some(AgentEvent {
            session_id: id.to_owned(),
            agent: CodingAgent::Codex,
            status,
            summary: match status {
                SessionStatus::Running => "Codex 正在处理",
                SessionStatus::Completed => "Codex 已完成",
                SessionStatus::Failed => "Codex 任务失败",
                _ => "",
            }
            .to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::thread;

    const START: &str = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n";
    const COMPLETE: &str = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n";
    const ABORT: &str = "{\"type\":\"event_msg\",\"payload\":{\"type\":\"turn_aborted\"}}\n";
    const JOURNAL: &str = "rollout-2025-01-01T12-00-00-00000000-0000-4000-8000-000000000001.jsonl";

    fn test_root(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "petdex-codex-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    fn append(file: &Path, row: &str) {
        let mut file = fs::OpenOptions::new().append(true).open(file).unwrap();
        file.write_all(row.as_bytes()).unwrap();
    }

    #[test]
    fn tails_complete_records_and_does_not_repeat_old_transitions() {
        let dir = test_root("tail");
        let path = dir.join(JOURNAL);
        fs::write(&path, START).unwrap();
        let mut reader = Reader::default();
        assert_eq!(
            reader.observe(&path, true).unwrap().status,
            SessionStatus::Running
        );
        assert!(reader.observe(&path, false).is_none());

        append(&path, COMPLETE.trim_end());
        assert!(reader.observe(&path, false).is_none());
        append(&path, "\n");
        assert_eq!(
            reader.observe(&path, false).unwrap().status,
            SessionStatus::Completed
        );
        append(&path, START);
        assert_eq!(
            reader.observe(&path, false).unwrap().status,
            SessionStatus::Running
        );
        append(&path, ABORT);
        assert_eq!(
            reader.observe(&path, false).unwrap().status,
            SessionStatus::Idle
        );
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn windows_notifies_for_resumed_sessions_in_old_date_directories() {
        let dir = test_root("notify");
        let dated = dir.join("2025").join("01").join("01");
        fs::create_dir_all(&dated).unwrap();
        let path = dated.join(JOURNAL);
        fs::write(&path, COMPLETE).unwrap();
        let coordinator = Arc::new(Mutex::new(AttentionCoordinator::new()));
        let watcher = activity_watch::watch(
            dir.clone(),
            "petdex-test-codex",
            Reader::default(),
            coordinator.clone(),
            None,
        )
        .unwrap();
        wait_for_state(&coordinator, petdex_core::PetState::Idle);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            append(&path, START);
            thread::sleep(Duration::from_millis(30));
            if current_state(&coordinator) == petdex_core::PetState::Running {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no notification for resumed session"
            );
        }
        append(&path, COMPLETE);
        wait_for_state(&coordinator, petdex_core::PetState::Review);
        drop(watcher);
        fs::remove_file(path).unwrap();
        fs::remove_dir(&dated).unwrap();
        fs::remove_dir(dated.parent().unwrap()).unwrap();
        fs::remove_dir(dir.join("2025")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    fn current_state(coordinator: &Arc<Mutex<AttentionCoordinator>>) -> petdex_core::PetState {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        coordinator.lock().unwrap().active_state(ms)
    }

    fn wait_for_state(
        coordinator: &Arc<Mutex<AttentionCoordinator>>,
        expected: petdex_core::PetState,
    ) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while current_state(coordinator) != expected {
            assert!(Instant::now() < deadline, "never reached {expected:?}");
            thread::sleep(Duration::from_millis(15));
        }
    }
}
