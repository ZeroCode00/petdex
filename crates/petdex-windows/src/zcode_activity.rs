//! ZCode 0.18.0 writes the desktop and CLI turn lifecycle to the same dated JSONL log.
//! The on-disk events use `sessionId`, `turnId`, and `status` at the top level.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use petdex_core::json::parse_json;
use petdex_core::{AgentEvent, AttentionCoordinator, CodingAgent, SessionStatus};

use crate::activity_watch::{self, ActivitySource, Monitor};

const MAX_LINE_BYTES: u64 = 64 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(60);

pub(crate) fn watch(coordinator: Arc<Mutex<AttentionCoordinator>>) -> Option<Monitor> {
    let root = std::env::var_os("ZCODE_LOG_DIR")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let profile = std::env::var_os("USERPROFILE")?;
            Some(
                PathBuf::from(profile)
                    .join(".zcode")
                    .join("cli")
                    .join("log"),
            )
        })?;
    activity_watch::watch(
        root,
        "petdex-zcode-activity",
        ZCodeActivity::default(),
        coordinator,
        None,
    )
}

#[derive(Default)]
struct ZCodeActivity {
    files: HashMap<PathBuf, FileCursor>,
    active_turns: HashMap<String, ActiveTurn>,
    line: Vec<u8>,
}

#[derive(Default)]
struct FileCursor {
    offset: u64,
    created: Option<SystemTime>,
    skip_line: bool,
}

struct ActiveTurn {
    id: String,
    published: Instant,
}

impl ActivitySource for ZCodeActivity {
    fn matches(&self, path: &Path) -> bool {
        let Some(date) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("zcode-"))
            .and_then(|name| name.strip_suffix(".jsonl"))
        else {
            return false;
        };
        date.len() == 10
            && date.bytes().enumerate().all(|(index, byte)| match index {
                4 | 7 => byte == b'-',
                _ => byte.is_ascii_digit(),
            })
    }

    fn initial_files(&self, root: &Path) -> Vec<PathBuf> {
        let mut files: Vec<_> = fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| self.matches(path) && path.is_file())
            .collect();
        files.sort_unstable();
        files
    }

    fn on_change(&mut self, path: &Path, initial: bool) -> Vec<AgentEvent> {
        let Ok(mut file) = File::open(path) else {
            return Vec::new();
        };
        let Ok(metadata) = file.metadata() else {
            return Vec::new();
        };
        let length = metadata.len();
        let created = metadata.created().ok();

        if self.files.len() >= 16 && !self.files.contains_key(path) {
            self.files.retain(|path, _| path.is_file());
        }
        let cursor = self.files.entry(path.to_path_buf()).or_default();
        if cursor.offset > length || cursor.created != created {
            *cursor = FileCursor {
                created,
                ..FileCursor::default()
            };
        }
        if initial {
            cursor.offset = length;
            let mut last = [0];
            cursor.skip_line = length > 0
                && file.seek(SeekFrom::Start(length - 1)).is_ok()
                && file.read_exact(&mut last).is_ok()
                && last[0] != b'\n';
            return Vec::new();
        }
        if cursor.offset == length || file.seek(SeekFrom::Start(cursor.offset)).is_err() {
            return Vec::new();
        }

        let mut reader = BufReader::new(file.take(length - cursor.offset));
        let now = Instant::now();
        let mut events = Vec::new();
        loop {
            self.line.clear();
            let Ok(consumed) = reader
                .by_ref()
                .take(MAX_LINE_BYTES)
                .read_until(b'\n', &mut self.line)
            else {
                break;
            };
            let complete = self.line.last() == Some(&b'\n');
            if !complete && (consumed as u64) < MAX_LINE_BYTES {
                break;
            }
            cursor.offset += consumed as u64;
            if complete && !cursor.skip_line {
                events.extend(parse_event(&self.line, &mut self.active_turns, now));
            }
            cursor.skip_line = !complete;
        }
        events
    }
}

fn parse_event(
    line: &[u8],
    active_turns: &mut HashMap<String, ActiveTurn>,
    now: Instant,
) -> Option<AgentEvent> {
    let line = std::str::from_utf8(line).ok()?;
    if !line.contains("\"turn.started\"")
        && !line.contains("\"turn.completed\"")
        && !line.contains("\"turn.failed\"")
        && !line.contains("\"zcode_protocol.session.lifecycle_changed\"")
        && !(line.contains("\"turnId\"")
            && active_turns
                .values()
                .any(|turn| now.duration_since(turn.published) >= HEARTBEAT))
    {
        return None;
    }

    let record = parse_json(line).ok()?;
    let session = record.get_str("sessionId").filter(|id| !id.is_empty())?;
    let context = record.get("context");
    if context
        .and_then(|value| value.get_str("parentSessionId"))
        .is_some()
    {
        return None;
    }

    let status = match record.get_str("event")? {
        "turn.started" => {
            let turn = record.get_str("turnId").filter(|id| !id.is_empty())?;
            if active_turns
                .get(session)
                .is_some_and(|active| active.id == turn)
            {
                return None;
            }
            active_turns.insert(
                session.to_owned(),
                ActiveTurn {
                    id: turn.to_owned(),
                    published: now,
                },
            );
            SessionStatus::Running
        }
        event @ ("turn.completed" | "turn.failed") => {
            let turn = record.get_str("turnId")?;
            if active_turns.get(session).map(|active| active.id.as_str()) != Some(turn) {
                return None;
            }
            active_turns.remove(session);
            match (event, record.get_str("status")) {
                (_, Some("cancelled")) => SessionStatus::Idle,
                ("turn.completed", _) => SessionStatus::Completed,
                _ => SessionStatus::Failed,
            }
        }
        "zcode_protocol.session.lifecycle_changed"
            if context.and_then(|value| value.get_str("state")) == Some("unloaded") =>
        {
            active_turns.remove(session)?;
            SessionStatus::Idle
        }
        _ => {
            let turn = record.get_str("turnId")?;
            let active = active_turns.get_mut(session)?;
            if active.id != turn || now.duration_since(active.published) < HEARTBEAT {
                return None;
            }
            active.published = now;
            SessionStatus::Running
        }
    };

    let summary = match status {
        SessionStatus::Running => "ZCode 正在处理",
        SessionStatus::Completed => "ZCode 已完成",
        SessionStatus::Failed => "ZCode 任务失败",
        _ => "",
    };
    Some(AgentEvent {
        session_id: format!("zcode:{session}"),
        agent: CodingAgent::ZCode,
        status,
        summary: summary.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use petdex_core::PetState;
    use std::fs;
    use std::io::Write;
    use std::thread;
    use std::time::{Duration, UNIX_EPOCH};

    // Lifecycle projection of the installed 0.18.0 desktop log. Identifiers and timestamps are synthetic.
    const START: &str = r#"{"timestamp":"2026-12-03T04:00:01.001Z","level":"info","event":"turn.started","module":"core.runtime","sessionId":"sess_a","turnId":"turn_a","status":"started","context":{"telemetry.inputOrigin":"desktop","turnNumber":0}}"#;
    const COMPLETE: &str = r#"{"timestamp":"2026-12-03T04:00:03.001Z","level":"info","event":"turn.completed","module":"core.runtime","sessionId":"sess_a","turnId":"turn_a","status":"completed","context":{"telemetry.inputOrigin":"desktop","turnNumber":0}}"#;
    const FAILED: &str = r#"{"timestamp":"2026-12-03T04:00:03.001Z","level":"error","event":"turn.failed","module":"core.runtime","sessionId":"sess_a","turnId":"turn_a","status":"failed","error":{"type":"unknown_error","code":"UNKNOWN_ERROR"},"context":{"telemetry.inputOrigin":"desktop","turnPhase":"model_execution"}}"#;
    const CANCELLED: &str = r#"{"timestamp":"2026-12-03T04:00:03.001Z","level":"error","event":"turn.failed","module":"core.runtime","sessionId":"sess_a","turnId":"turn_a","status":"cancelled","error":{"type":"turn_cancelled","code":"TURN_CANCELLED"},"context":{"telemetry.inputOrigin":"desktop","turnPhase":"model_execution"}}"#;
    const UNLOADED: &str = r#"{"timestamp":"2026-12-03T04:00:04.001Z","level":"info","event":"zcode_protocol.session.lifecycle_changed","module":"bootstrap.zcode_protocol","sessionId":"sess_a","context":{"state":"unloaded","generation":1,"revision":4}}"#;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let suffix = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("petdex-zcode-{}-{suffix}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn append(path: &Path, bytes: &[u8]) {
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn append_row(path: &Path, row: &str) {
        append(path, format!("{row}\n").as_bytes());
    }

    #[test]
    fn startup_seeds_existing_files_and_live_partial_records_wait_for_newline() {
        let directory = TestDirectory::new();
        let journal = directory.0.join("zcode-2026-12-03.jsonl");
        append_row(&journal, START);
        append_row(&journal, COMPLETE);
        let mut source = ZCodeActivity::default();
        assert_eq!(source.initial_files(&directory.0), vec![journal.clone()]);
        assert!(source.on_change(&journal, true).is_empty());
        assert!(source.on_change(&journal, false).is_empty());

        append(&journal, START.as_bytes());
        assert!(source.on_change(&journal, false).is_empty());
        append(&journal, b"\n");
        let events = source.on_change(&journal, false);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].agent, CodingAgent::ZCode);
        assert_eq!(events[0].status, SessionStatus::Running);
        assert!(source.on_change(&journal, false).is_empty());

        append_row(&journal, COMPLETE);
        assert_eq!(
            source.on_change(&journal, false)[0].status,
            SessionStatus::Completed
        );
    }

    #[test]
    fn turn_ids_keep_sessions_and_late_failure_records_independent() {
        let directory = TestDirectory::new();
        let journal = directory.0.join("zcode-2026-12-03.jsonl");
        let next_day = directory.0.join("zcode-2026-12-04.jsonl");
        let mut source = ZCodeActivity::default();

        append_row(&journal, START);
        append_row(
            &journal,
            &START
                .replace("sess_a", "sess_b")
                .replace("turn_a", "turn_b"),
        );
        let sessions = source.on_change(&journal, false);
        assert_eq!(sessions.len(), 2);
        assert_ne!(sessions[0].session_id, sessions[1].session_id);
        assert!(sessions
            .iter()
            .all(|event| event.status == SessionStatus::Running));

        append_row(&next_day, &START.replace("turn_a", "turn_retry"));
        append_row(&next_day, FAILED);
        append_row(&next_day, &CANCELLED.replace("turn_a", "turn_retry"));
        append_row(
            &next_day,
            &FAILED
                .replace("sess_a", "sess_b")
                .replace("turn_a", "turn_b"),
        );
        let result = source.on_change(&next_day, false);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].session_id, sessions[0].session_id);
        assert_eq!(result[0].status, SessionStatus::Running);
        assert_eq!(result[1].session_id, sessions[0].session_id);
        assert_eq!(result[1].status, SessionStatus::Idle);
        assert_eq!(result[2].session_id, sessions[1].session_id);
        assert_eq!(result[2].status, SessionStatus::Failed);
        assert!(source.on_change(&next_day, false).is_empty());
    }

    #[test]
    fn ignores_subagents_and_clears_active_state_when_runtime_unloads() {
        let directory = TestDirectory::new();
        let journal = directory.0.join("zcode-2026-12-03.jsonl");
        let mut source = ZCodeActivity::default();

        append_row(
            &journal,
            &START.replace(
                "\"telemetry.inputOrigin\":\"desktop\"",
                "\"parentSessionId\":\"sess_parent\"",
            ),
        );
        append_row(
            &journal,
            &START.replace("turn.started", "turn.phase.started"),
        );
        append_row(&journal, UNLOADED);
        assert!(source.on_change(&journal, false).is_empty());

        append_row(&journal, START);
        assert_eq!(
            source.on_change(&journal, false)[0].status,
            SessionStatus::Running
        );
        append_row(&journal, UNLOADED);
        assert_eq!(
            source.on_change(&journal, false)[0].status,
            SessionStatus::Idle
        );
        append_row(&journal, COMPLETE);
        assert!(source.on_change(&journal, false).is_empty());
    }

    #[test]
    fn ongoing_work_heartbeats_only_for_the_active_turn() {
        let mut active_turns = HashMap::new();
        let start = Instant::now();
        parse_event(START.as_bytes(), &mut active_turns, start).unwrap();

        let model_request = START.replace("turn.started", "model.request.started");
        assert!(parse_event(model_request.as_bytes(), &mut active_turns, start).is_none());
        let minute = start + Duration::from_secs(60);
        let unrelated = model_request.replace("turn_a", "turn_b");
        assert!(parse_event(unrelated.as_bytes(), &mut active_turns, minute).is_none());
        assert_eq!(
            parse_event(model_request.as_bytes(), &mut active_turns, minute)
                .unwrap()
                .status,
            SessionStatus::Running,
        );
        assert!(parse_event(model_request.as_bytes(), &mut active_turns, minute).is_none());
    }

    #[test]
    fn directory_changes_drive_running_and_review_without_polling_the_log() {
        let directory = TestDirectory::new();
        let journal = directory.0.join("zcode-2026-12-03.jsonl");
        fs::write(&journal, "").unwrap();
        let coordinator = Arc::new(Mutex::new(AttentionCoordinator::new()));
        let _monitor = activity_watch::watch(
            directory.0.clone(),
            "zcode-test",
            ZCodeActivity::default(),
            Arc::clone(&coordinator),
            None,
        )
        .unwrap();

        let current_state = || {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            coordinator.lock().unwrap().active_state(now)
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while current_state() != PetState::Running {
            assert!(
                Instant::now() < deadline,
                "ZCode start notification did not reach the coordinator"
            );
            append_row(&journal, START);
            thread::sleep(Duration::from_millis(20));
        }

        append_row(&journal, COMPLETE);
        let deadline = Instant::now() + Duration::from_secs(3);
        while current_state() != PetState::Review {
            assert!(
                Instant::now() < deadline,
                "ZCode terminal notification did not reach the coordinator"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}
