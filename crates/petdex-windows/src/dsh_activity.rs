//! Observe the durable session boundaries shared by DeepSeek Harness profiles.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use petdex_core::json::{parse_json, JsonValue};
use petdex_core::{AgentEvent, AttentionCoordinator, CodingAgent, SessionStatus};

use crate::activity_watch::{self, ActivitySource, Monitor};

const ACTIVE_WINDOW: Duration = Duration::from_secs(15 * 60);
const HEARTBEAT: Duration = Duration::from_secs(30);
const MAX_TRACKED: usize = 32;
const MAX_LIFECYCLE_ROW: usize = 16 * 1024;

pub(crate) fn watch(coordinator: Arc<Mutex<AttentionCoordinator>>) -> Option<Monitor> {
    let home = std::env::var_os("DSH_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join(".dsh")))?;
    activity_watch::watch(
        home.join("sessions"),
        "petdex-dsh-activity",
        Reader::default(),
        coordinator,
        None,
    )
}

fn generation(path: &Path) -> Option<(u32, bool)> {
    let name = path.file_name()?.to_str()?;
    let (name, compressed) = match name.strip_suffix(".zstd") {
        Some(name) => (name, true),
        None => (name, false),
    };
    let stem = name.strip_suffix(".jsonl")?;
    let version = if stem == "session" {
        0
    } else {
        let version = stem.strip_prefix("session.v")?;
        if version.starts_with('0') || !version.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        version.parse().ok()?
    };
    Some((version, compressed))
}

fn directories(path: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
}

fn newest_generation(directory: &Path) -> Option<PathBuf> {
    fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let path = entry.path();
            Some((generation(&path)?, path))
        })
        .max_by_key(|(format, _)| *format)
        .map(|(_, path)| path)
}

#[derive(Default)]
struct Reader {
    seen: HashMap<PathBuf, Seen>,
}

impl ActivitySource for Reader {
    fn matches(&self, path: &Path) -> bool {
        generation(path).is_some()
    }

    fn initial_files(&self, root: &Path) -> Vec<PathBuf> {
        let mut recent: Vec<_> = directories(root)
            .flat_map(|project| directories(&project))
            .filter_map(|directory| newest_generation(&directory))
            .filter_map(|path| {
                let modified = fs::metadata(&path).ok()?.modified().ok()?;
                (modified.elapsed().unwrap_or_default() <= ACTIVE_WINDOW)
                    .then_some((modified, path))
            })
            .collect();
        recent.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        recent
            .into_iter()
            .take(MAX_TRACKED)
            .map(|(_, path)| path)
            .collect()
    }

    fn on_change(&mut self, path: &Path, initial: bool) -> Vec<AgentEvent> {
        self.observe(path, initial).into_iter().collect()
    }
}

struct Seen {
    file: PathBuf,
    offset: u64,
    lifecycle: Lifecycle,
    checked: Instant,
    published: Option<Instant>,
}

impl Reader {
    fn observe(&mut self, path: &Path, initial: bool) -> Option<AgentEvent> {
        let directory = path.parent()?;
        let (_, compressed) = generation(path)?;
        let file = File::open(path).ok()?;
        let length = file.metadata().ok()?.len();
        let now = Instant::now();

        if self.seen.len() >= MAX_TRACKED && !self.seen.contains_key(directory) {
            let oldest = self
                .seen
                .iter()
                .min_by_key(|(_, state)| state.checked)
                .map(|(path, _)| path.clone());
            if let Some(path) = oldest {
                self.seen.remove(&path);
            }
        }
        let seen = self
            .seen
            .entry(directory.to_path_buf())
            .or_insert_with(|| Seen {
                file: path.to_path_buf(),
                offset: 0,
                lifecycle: Lifecycle::default(),
                checked: now,
                published: None,
            });
        let previous = seen.lifecycle.boundary;
        if seen.file != path {
            if newest_generation(directory).as_deref() != Some(path) {
                return None;
            }
            seen.file = path.to_path_buf();
            seen.offset = 0;
            seen.lifecycle = Lifecycle::default();
        }
        if seen.offset > length {
            seen.offset = 0;
            seen.lifecycle = Lifecycle::default();
        }
        seen.checked = now;
        if seen.offset == length || seen.lifecycle.child {
            return None;
        }

        let mut reader = BufReader::new(file);
        reader.seek(SeekFrom::Start(seen.offset)).ok()?;
        let mut row = Vec::new();
        if compressed {
            let mut context = zstd::zstd_safe::DCtx::create();
            while !seen.lifecycle.child && !reader.fill_buf().ok()?.is_empty() {
                let mut candidate = seen.lifecycle.clone();
                let decoder = zstd::stream::read::Decoder::with_context(&mut reader, &mut context)
                    .single_frame();
                if read_rows(&mut BufReader::new(decoder), &mut candidate, &mut row).is_err() {
                    // A notification can arrive before the writer has finished its frame.
                    break;
                }
                let position = reader.stream_position().ok()?;
                if position <= seen.offset {
                    break;
                }
                seen.offset = position;
                seen.lifecycle = candidate;
            }
        } else {
            seen.offset += read_rows(&mut reader, &mut seen.lifecycle, &mut row).ok()?;
        }

        let boundary = seen.lifecycle.boundary?;
        let id = seen.lifecycle.id.as_ref()?;
        let heartbeat = boundary.status == SessionStatus::Running
            && seen
                .published
                .is_some_and(|time| now.duration_since(time) >= HEARTBEAT);
        if (Some(boundary) == previous && !heartbeat)
            || (initial && boundary.status != SessionStatus::Running)
            || (previous.is_none() && boundary.is_old_terminal())
        {
            return None;
        }
        seen.published = Some(now);
        Some(AgentEvent {
            session_id: format!("dsh:{id}"),
            agent: CodingAgent::Dsh,
            status: boundary.status,
            summary: match boundary.status {
                SessionStatus::Running => "DeepSeek Harness 正在处理",
                SessionStatus::Completed => "DeepSeek Harness 已完成",
                SessionStatus::Failed => "DeepSeek Harness 任务失败",
                _ => "",
            }
            .to_owned(),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Boundary {
    seq: u64,
    time_ms: u64,
    status: SessionStatus,
}

impl Boundary {
    fn is_old_terminal(self) -> bool {
        self.status != SessionStatus::Running
            && UNIX_EPOCH
                .checked_add(Duration::from_millis(self.time_ms))
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|elapsed| elapsed > HEARTBEAT)
    }
}

#[derive(Clone, Default)]
struct Lifecycle {
    id: Option<Arc<str>>,
    child: bool,
    boundary: Option<Boundary>,
}

impl Lifecycle {
    fn record(&mut self, row: &[u8]) -> Option<()> {
        let row = std::str::from_utf8(row).ok()?;
        if ![
            "\"session\"",
            "\"session/end-seed\"",
            "\"turn/start\"",
            "\"turn/end\"",
        ]
        .iter()
        .any(|kind| row.contains(kind))
        {
            return None;
        }
        let record = parse_json(row).ok()?;
        let kind = record.get_str("type")?;
        if kind == "session" && self.id.is_none() {
            self.child = integer(record.get("delegationDepth")).unwrap_or(0) > 0;
            if !self.child {
                self.id = Some(Arc::from(record.get_str("id")?));
            }
            return Some(());
        }
        self.id.as_ref()?;
        let data = record.get("data")?;
        let status = match kind {
            "turn/start" => SessionStatus::Running,
            "turn/end" => match data.get("reason")?.get_str("kind")? {
                "completed" => SessionStatus::Completed,
                "error" => SessionStatus::Failed,
                _ => SessionStatus::Idle,
            },
            // Both forms separate replayed history from this live Session instance.
            "session/end-seed" => SessionStatus::Idle,
            _ => return None,
        };
        if kind != "session/end-seed" {
            integer(data.get("turn"))?;
        }
        let seq = integer(record.get("seq"))?;
        let time_ms = integer(record.get("time"))?;
        self.boundary = Some(Boundary {
            seq,
            time_ms,
            status,
        });
        Some(())
    }
}

fn integer(value: Option<&JsonValue>) -> Option<u64> {
    match value? {
        JsonValue::Number(value) if *value >= 0.0 && value.fract() == 0.0 => Some(*value as u64),
        _ => None,
    }
}

fn read_rows(
    reader: &mut impl BufRead,
    lifecycle: &mut Lifecycle,
    row: &mut Vec<u8>,
) -> io::Result<u64> {
    row.clear();
    let mut oversized = false;
    let mut consumed = 0;
    let mut committed = 0;

    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(committed);
        }
        let newline = bytes.iter().position(|&byte| byte == b'\n');
        let length = newline.map_or(bytes.len(), |position| position + 1);
        if !oversized {
            oversized = row.len() + length > MAX_LIFECYCLE_ROW;
            if !oversized {
                row.extend_from_slice(&bytes[..length]);
            }
        }
        reader.consume(length);
        consumed += length as u64;
        if newline.is_some() {
            if !oversized {
                lifecycle.record(row);
            }
            row.clear();
            oversized = false;
            committed = consumed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use petdex_core::{CodingAgent, SessionStatus};
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    struct SessionFile(PathBuf, PathBuf);

    impl SessionFile {
        fn new(compressed: bool) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir()
                .join(format!("petdex-dsh-test-{}-{nanos}", std::process::id()));
            let directory = root.join("project").join("fixture");
            fs::create_dir_all(&directory).unwrap();
            let name = if compressed {
                "session.v4.jsonl.zstd"
            } else {
                "session.v4.jsonl"
            };
            Self(directory.join(name), root)
        }

        fn append(&self, bytes: &[u8]) {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.0)
                .unwrap()
                .write_all(bytes)
                .unwrap();
        }

        fn append_frame(&self, rows: &str) {
            self.append(&zstd_frame(rows));
        }
    }

    impl Drop for SessionFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_dir(self.0.parent().unwrap());
            let _ = fs::remove_dir(self.1.join("project"));
            let _ = fs::remove_dir(&self.1);
        }
    }

    fn zstd_frame(rows: &str) -> Vec<u8> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        encoder.include_checksum(true).unwrap();
        encoder.write_all(rows.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    fn header(depth: u64) -> String {
        format!(
            "{{\"type\":\"session\",\"version\":4,\"id\":\"fixture\",\"createdAt\":0,\"cwd\":\"/fixture\",\"delegationDepth\":{depth},\"isSeeded\":false}}\n"
        )
    }

    fn start(seq: u64) -> String {
        format!("{{\"seq\":{seq},\"time\":0,\"type\":\"turn/start\",\"data\":{{\"turn\":1}}}}\n")
    }

    fn end(seq: u64, reason: &str) -> String {
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        format!("{{\"seq\":{seq},\"time\":{time},\"type\":\"turn/end\",\"data\":{{\"turn\":1,\"reason\":{{\"kind\":\"{reason}\"}}}}}}\n")
    }

    #[test]
    fn a_resume_seed_marker_clears_the_previous_live_turn() {
        let journal = SessionFile::new(true);
        journal.append_frame(&header(0));
        journal.append_frame(&start(0));
        let mut reader = Reader::default();
        assert_eq!(
            reader.on_change(&journal.0, true)[0].status,
            SessionStatus::Running
        );

        journal.append_frame("{\"seq\":1,\"time\":0,\"type\":\"session/end-seed\",\"data\":{}}\n");
        assert_eq!(
            reader.on_change(&journal.0, false)[0].status,
            SessionStatus::Idle
        );
    }

    #[test]
    fn waits_for_committed_compressed_frame_and_emits_each_boundary_once() {
        let journal = SessionFile::new(true);
        journal.append_frame(&header(0));
        journal.append_frame(&start(0));
        let mut reader = Reader::default();
        let start_events = reader.on_change(&journal.0, true);
        assert_eq!(start_events.len(), 1);
        assert_eq!(start_events[0].agent, CodingAgent::Dsh);
        assert_eq!(start_events[0].status, SessionStatus::Running);
        assert!(reader.on_change(&journal.0, false).is_empty());

        let frame = zstd_frame(&end(1, "completed"));
        journal.append(&frame[..frame.len() - 2]);
        assert!(reader.on_change(&journal.0, false).is_empty());
        journal.append(&frame[frame.len() - 2..]);
        assert_eq!(
            reader.on_change(&journal.0, false)[0].status,
            SessionStatus::Completed
        );
        assert!(reader.on_change(&journal.0, false).is_empty());
    }

    #[test]
    fn skips_old_completions_and_subagent_turns() {
        let journal = SessionFile::new(true);
        journal.append_frame(&format!("{}{}{}", header(0), start(0), end(1, "completed")));
        let child = SessionFile::new(true);
        child.append_frame(&format!("{}{}", header(1), start(0)));

        let mut reader = Reader::default();
        assert!(reader.on_change(&journal.0, true).is_empty());
        assert!(reader.on_change(&child.0, false).is_empty());
        journal.append_frame(&start(2));
        assert_eq!(
            reader.on_change(&journal.0, false)[0].status,
            SessionStatus::Running
        );
        journal.append_frame(&end(3, "aborted"));
        assert_eq!(
            reader.on_change(&journal.0, false)[0].status,
            SessionStatus::Idle
        );
    }

    #[test]
    fn waits_for_complete_plain_row_and_maps_error_to_failure() {
        let journal = SessionFile::new(false);
        journal.append(header(0).as_bytes());
        let row = start(0);
        journal.append(row.trim_end().as_bytes());
        let mut reader = Reader::default();
        assert!(reader.on_change(&journal.0, false).is_empty());
        journal.append(b"\n");
        assert_eq!(
            reader.on_change(&journal.0, false)[0].status,
            SessionStatus::Running
        );
        journal.append(end(1, "error").as_bytes());
        assert_eq!(
            reader.on_change(&journal.0, false)[0].status,
            SessionStatus::Failed
        );
    }

    #[test]
    fn windows_notifications_update_the_pet_from_a_compressed_journal() {
        let journal = SessionFile::new(true);
        journal.append_frame(&header(0));
        journal.append_frame(&start(0));

        let coordinator = Arc::new(Mutex::new(AttentionCoordinator::new()));
        let _monitor = activity_watch::watch(
            journal.1.clone(),
            "petdex-dsh-test",
            Reader::default(),
            coordinator.clone(),
            None,
        )
        .unwrap();
        let await_status = |expected| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64;
                if coordinator
                    .lock()
                    .unwrap()
                    .active_bubbles(now)
                    .iter()
                    .any(|entry| entry.agent == CodingAgent::Dsh && entry.status == expected)
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {expected:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        await_status(SessionStatus::Running);
        journal.append_frame(&end(1, "completed"));
        await_status(SessionStatus::Completed);
    }
}
