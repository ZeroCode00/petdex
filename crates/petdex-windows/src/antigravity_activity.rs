//! Track Antigravity desktop and CLI activity from their local conversation indexes.

use crate::activity_watch::{self, ActivitySource, Monitor};
use crate::windows_sqlite::{Connection, Sqlite, SqliteError};
use petdex_core::{AgentEvent, AttentionCoordinator, CodingAgent, SessionStatus};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const SUMMARY_DB: &str = "conversation_summaries.db";
const ACTIVE_WINDOW_SECONDS: i64 = 15 * 60;
const RUNNING_QUERY: &str = r#"
    SELECT conversation_id, CAST(strftime('%s', last_modified_time) AS INTEGER) AS updated_at
    FROM conversation_summaries
    WHERE status = 'CASCADE_RUN_STATUS_RUNNING'
      AND killed = 0
      AND nesting_depth = 0
      AND parent_conversation_id = ''
      AND conversation_id <> ''
      AND CAST(strftime('%s', last_modified_time) AS INTEGER) >= ?1
      AND (?2 = 0 OR source <> 'CORTEX_TRAJECTORY_SOURCE_CLI')
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Database {
    Desktop,
    Cli,
}

impl Database {
    const ALL: [Self; 2] = [Self::Desktop, Self::Cli];

    fn directory(self) -> &'static str {
        match self {
            Self::Desktop => "antigravity",
            Self::Cli => "antigravity-cli",
        }
    }

    fn path(self, root: &Path) -> PathBuf {
        root.join(self.directory()).join(SUMMARY_DB)
    }

    fn for_notification(root: &Path, path: &Path) -> Option<Self> {
        let relative = path.strip_prefix(root).ok()?;
        match relative.file_name()?.to_str()? {
            SUMMARY_DB | "conversation_summaries.db-wal" | "conversation_summaries.db-journal" => {
                Self::ALL
                    .into_iter()
                    .find(|database| relative.parent() == Some(Path::new(database.directory())))
            }
            _ => None,
        }
    }
}

type Running = BTreeMap<String, i64>;

#[derive(Default)]
struct ActiveSessions {
    sources: [Running; 2],
    visible: Running,
}

impl ActiveSessions {
    fn update(&mut self, source: Database, running: Running) -> Vec<AgentEvent> {
        self.sources[source as usize] = running;
        let mut active: Running = self.sources[Database::Desktop as usize].clone();
        for (id, updated_at) in &self.sources[Database::Cli as usize] {
            let merged = active.entry(id.clone()).or_insert(*updated_at);
            *merged = (*merged).max(*updated_at);
        }

        let mut events = Vec::new();
        for id in self.visible.keys().filter(|id| !active.contains_key(*id)) {
            events.push(activity_event(id, SessionStatus::Idle));
        }
        for (id, updated_at) in &active {
            if self.visible.get(id).is_none_or(|old| updated_at > old) {
                events.push(activity_event(id, SessionStatus::Running));
            }
        }
        self.visible = active;
        events
    }
}

fn activity_event(id: &str, status: SessionStatus) -> AgentEvent {
    AgentEvent {
        session_id: format!("antigravity:{id}"),
        agent: CodingAgent::Antigravity,
        status,
        summary: "Antigravity 正在处理".into(),
    }
}

struct AntigravityActivity {
    root: PathBuf,
    active: ActiveSessions,
}

impl ActivitySource for AntigravityActivity {
    fn matches(&self, path: &Path) -> bool {
        Database::for_notification(&self.root, path).is_some()
    }

    fn initial_files(&self, root: &Path) -> Vec<PathBuf> {
        Database::ALL.into_iter().map(|db| db.path(root)).collect()
    }

    fn on_change(&mut self, path: &Path, _initial: bool) -> Vec<AgentEvent> {
        let Some(source) = Database::for_notification(&self.root, path) else {
            return Vec::new();
        };
        let database = source.path(&self.root);
        // A read-only WAL connection can itself create an empty sidecar. Wait for writes.
        if path != database && path.metadata().is_ok_and(|file| file.len() == 0) {
            return Vec::new();
        }

        let Ok(running) = load_running(&database, source) else {
            // A busy or temporarily unreadable database does not end known sessions.
            return Vec::new();
        };
        self.active.update(source, running)
    }
}

fn load_running(path: &Path, source: Database) -> Result<Running, SqliteError> {
    if !path.try_exists().map_err(|_| SqliteError::OpenFailed)? {
        return Ok(Running::new());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| SqliteError::ReadFailed)?;
    let epoch_seconds = i64::try_from(now.as_secs()).map_err(|_| SqliteError::ReadFailed)?;
    let cutoff = epoch_seconds.saturating_sub(ACTIVE_WINDOW_SECONDS);
    let sqlite = Sqlite::load()?;
    let database = sqlite.open_readonly(path)?;
    read_running(&database, source, cutoff)
}

fn read_running(
    database: &Connection<'_>,
    source: Database,
    cutoff: i64,
) -> Result<Running, SqliteError> {
    let statement = database.prepare(RUNNING_QUERY)?;
    statement.bind_number(1, cutoff)?;
    // The app also indexes CLI conversation summaries. The CLI's own copy is authoritative.
    statement.bind_number(2, i64::from(source == Database::Desktop))?;
    let mut running = Running::new();
    while statement.next()? {
        let id = statement.text(0).ok_or(SqliteError::ReadFailed)?;
        running.insert(id, statement.number(1));
    }
    Ok(running)
}

pub(crate) fn watch(coordinator: Arc<Mutex<AttentionCoordinator>>) -> Option<Monitor> {
    let root = PathBuf::from(std::env::var_os("USERPROFILE")?).join(".gemini");
    let source = AntigravityActivity {
        root: root.clone(),
        active: ActiveSessions::default(),
    };
    activity_watch::watch(root, "petdex-antigravity", source, coordinator, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use petdex_core::PetState;
    use std::fs;
    use std::time::{Duration, Instant};

    fn running(id: &str, at: i64) -> Running {
        [(id.to_owned(), at)].into()
    }

    #[test]
    fn reports_lifecycle_and_refreshes_only_changed_activity() {
        let mut sessions = ActiveSessions::default();
        let events = sessions.update(Database::Desktop, running("session", 100));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session_id, "antigravity:session");
        assert_eq!(events[0].agent, CodingAgent::Antigravity);
        assert_eq!(events[0].status, SessionStatus::Running);

        assert!(sessions
            .update(Database::Desktop, running("session", 100))
            .is_empty());
        assert_eq!(
            sessions.update(Database::Desktop, running("session", 101))[0].status,
            SessionStatus::Running
        );
        assert_eq!(
            sessions.update(Database::Desktop, Running::new())[0].status,
            SessionStatus::Idle
        );
        assert!(sessions
            .update(Database::Desktop, Running::new())
            .is_empty());
    }

    #[test]
    fn duplicate_session_stays_running_until_both_databases_go_idle() {
        let mut sessions = ActiveSessions::default();
        assert_eq!(
            sessions.update(Database::Cli, running("shared", 100)).len(),
            1
        );
        assert!(sessions
            .update(Database::Desktop, running("shared", 99))
            .is_empty());
        assert!(sessions.update(Database::Cli, Running::new()).is_empty());
        assert_eq!(
            sessions.update(Database::Desktop, Running::new())[0].status,
            SessionStatus::Idle
        );
    }

    #[test]
    fn sqlite_only_returns_recent_foreground_sessions_from_the_owning_source() {
        let sqlite = Sqlite::load().unwrap();
        let database = sqlite.open_memory().unwrap();
        assert!(!database
            .prepare(
                "CREATE TABLE conversation_summaries (
                conversation_id TEXT, last_modified_time TEXT,
                status TEXT DEFAULT 'CASCADE_RUN_STATUS_RUNNING', killed INTEGER DEFAULT 0,
                nesting_depth INTEGER DEFAULT 0, parent_conversation_id TEXT DEFAULT '',
                source TEXT DEFAULT ''
            )"
            )
            .unwrap()
            .next()
            .unwrap());
        for statement in [
            "INSERT INTO conversation_summaries (conversation_id, last_modified_time) VALUES
                ('foreground', '2026-12-03 09:20:27.1234567+00:00'),
                ('stale', '2026-12-03 08:20:27.1234567+00:00')",
            "INSERT INTO conversation_summaries (conversation_id, last_modified_time, killed) VALUES
                ('killed', '2026-12-03 09:20:27.1234567+00:00', 1)",
            "INSERT INTO conversation_summaries (conversation_id, last_modified_time, nesting_depth, parent_conversation_id) VALUES
                ('child', '2026-12-03 09:20:27.1234567+00:00', 1, 'foreground')",
            "INSERT INTO conversation_summaries (conversation_id, last_modified_time, status) VALUES
                ('idle', '2026-12-03 09:20:27.1234567+00:00', 'CASCADE_RUN_STATUS_IDLE')",
            "INSERT INTO conversation_summaries (conversation_id, last_modified_time, source) VALUES
                ('cli', '2026-12-03 09:20:27.1234567+00:00', 'CORTEX_TRAJECTORY_SOURCE_CLI')",
        ] {
            assert!(!database.prepare(statement).unwrap().next().unwrap());
        }
        let cutoff = 1_796_288_820;
        assert_eq!(
            read_running(&database, Database::Desktop, cutoff).unwrap(),
            running("foreground", 1_796_289_627)
        );
        assert_eq!(
            read_running(&database, Database::Cli, cutoff)
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["cli", "foreground"]
        );
    }

    #[test]
    fn windows_watcher_observes_running_and_idle_commits_in_the_wal() {
        let fixture = WalFixture::new();
        let path = Database::Desktop.path(&fixture.0);
        let sqlite = Sqlite::load().unwrap();
        let database = sqlite.open_memory().unwrap();
        let escaped = path.to_str().unwrap().replace('\'', "''");
        let execute = |sql: &str| {
            let command = database.prepare(sql).unwrap();
            while command.next().unwrap() {}
        };
        execute(&format!("ATTACH DATABASE '{escaped}' AS app"));
        execute("PRAGMA app.journal_mode = WAL");
        execute(
            "CREATE TABLE app.conversation_summaries (
            conversation_id TEXT, last_modified_time TEXT,
            status TEXT DEFAULT 'CASCADE_RUN_STATUS_RUNNING', killed INTEGER DEFAULT 0,
            nesting_depth INTEGER DEFAULT 0, parent_conversation_id TEXT DEFAULT '',
            source TEXT DEFAULT ''
        )",
        );
        execute(
            "INSERT INTO app.conversation_summaries (conversation_id, last_modified_time)
            VALUES ('sample', datetime('now'))",
        );
        execute("PRAGMA app.wal_checkpoint(TRUNCATE)");
        let main_file = fs::read(&path).unwrap();

        let coordinator = Arc::new(Mutex::new(AttentionCoordinator::new()));
        let _monitor = activity_watch::watch(
            fixture.0.clone(),
            "petdex-antigravity-test",
            AntigravityActivity {
                root: fixture.0.clone(),
                active: ActiveSessions::default(),
            },
            coordinator.clone(),
            None,
        )
        .unwrap();
        wait_for_state(&coordinator, PetState::Running);

        execute("UPDATE app.conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE'");
        wait_for_state(&coordinator, PetState::Idle);
        execute("UPDATE app.conversation_summaries SET status = 'CASCADE_RUN_STATUS_RUNNING'");
        wait_for_state(&coordinator, PetState::Running);
        assert_eq!(fs::read(&path).unwrap(), main_file);
    }

    fn wait_for_state(coordinator: &Mutex<AttentionCoordinator>, expected: PetState) {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            let actual = coordinator.lock().unwrap().active_state(0);
            if actual == expected {
                return;
            }
            assert!(
                Instant::now() < until,
                "expected {expected:?}, got {actual:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct WalFixture(PathBuf);

    impl WalFixture {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root =
                std::env::temp_dir().join(format!("petdex-agy-{}-{stamp}", std::process::id()));
            fs::create_dir(&root).unwrap();
            fs::create_dir(root.join(Database::Desktop.directory())).unwrap();
            Self(root)
        }
    }

    impl Drop for WalFixture {
        fn drop(&mut self) {
            let desktop = self.0.join(Database::Desktop.directory());
            for name in [
                SUMMARY_DB,
                "conversation_summaries.db-wal",
                "conversation_summaries.db-shm",
            ] {
                let _ = fs::remove_file(desktop.join(name));
            }
            let _ = fs::remove_dir(desktop);
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn watches_only_the_two_summary_databases_and_commit_sidecars() {
        let root = Path::new(".gemini");
        for (folder, expected) in [
            ("antigravity", Database::Desktop),
            ("antigravity-cli", Database::Cli),
        ] {
            for file in [
                "conversation_summaries.db",
                "conversation_summaries.db-wal",
                "conversation_summaries.db-journal",
            ] {
                assert_eq!(
                    Database::for_notification(root, &root.join(folder).join(file)),
                    Some(expected)
                );
            }
            assert_eq!(
                Database::for_notification(
                    root,
                    &root.join(folder).join("conversation_summaries.db-shm")
                ),
                None
            );
            assert_eq!(
                Database::for_notification(
                    root,
                    &root.join(folder).join("brain/conversation_summaries.db")
                ),
                None
            );
        }
        assert_eq!(
            Database::for_notification(
                root,
                Path::new("elsewhere/antigravity/conversation_summaries.db")
            ),
            None
        );
    }
}
