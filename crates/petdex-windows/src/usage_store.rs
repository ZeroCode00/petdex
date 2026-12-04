//! Read CC Switch usage lazily through the copy of SQLite provided by Windows.

use crate::windows_sqlite::{Connection, Sqlite, SqliteError};
use std::ffi::{c_int, c_void};
use std::fmt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const QUERY: &str = include_str!("usage_query.sql");
const WINDOWS_EPOCH: u64 = 116_444_736_000_000_000;
const TICKS_PER_SECOND: u64 = 10_000_000;
const TICKS_PER_DAY: u64 = 86_400 * TICKS_PER_SECOND;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum App {
    Codex,
    Antigravity,
    Dsh,
    ZCode,
}

impl App {
    pub(crate) const ALL: [Self; 4] = [Self::Codex, Self::Antigravity, Self::Dsh, Self::ZCode];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Dsh => "DSH",
            Self::ZCode => "ZCode",
        }
    }

    fn from_database(value: &str) -> Option<Self> {
        match value {
            "codex" => Some(Self::Codex),
            "agy" => Some(Self::Antigravity),
            "dsh" => Some(Self::Dsh),
            "zcode" => Some(Self::ZCode),
            _ => None,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) requests: i64,
    pub(crate) input: i64,
    pub(crate) output: i64,
    pub(crate) cache_read: i64,
    pub(crate) cache_write: i64,
}

impl Counts {
    pub(crate) fn total(self) -> i64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    fn add(&mut self, other: Self) {
        self.requests = self.requests.saturating_add(other.requests);
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }
}

#[derive(Debug)]
pub(crate) struct Model {
    pub(crate) name: String,
    pub(crate) counts: Counts,
}

#[derive(Debug, Default)]
pub(crate) struct AppUsage {
    pub(crate) models: Vec<Model>,
    pub(crate) counts: Counts,
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    pub(crate) first_day: String,
    pub(crate) last_day: String,
    pub(crate) apps: [AppUsage; App::ALL.len()],
}

impl Snapshot {
    pub(crate) fn total(&self) -> i64 {
        self.apps
            .iter()
            .map(|app| app.counts.total())
            .fold(0, i64::saturating_add)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UsageError {
    MissingDatabase,
    InvalidDateRange,
    Unavailable,
    OpenFailed,
    ReadFailed,
}

impl From<SqliteError> for UsageError {
    fn from(error: SqliteError) -> Self {
        match error {
            SqliteError::Unavailable => Self::Unavailable,
            SqliteError::OpenFailed => Self::OpenFailed,
            SqliteError::ReadFailed => Self::ReadFailed,
        }
    }
}

impl fmt::Display for UsageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MissingDatabase => "CC Switch 尚未建立用量数据库",
            Self::InvalidDateRange => "无法确定统计日期",
            Self::Unavailable => "Windows SQLite 暂不可用",
            Self::OpenFailed => "无法打开 CC Switch 用量数据库",
            Self::ReadFailed => "暂时无法读取 CC Switch 用量，请稍后刷新",
        })
    }
}

pub(crate) fn load(days: u32) -> Result<Snapshot, UsageError> {
    let profile = std::env::var_os("USERPROFILE").ok_or(UsageError::MissingDatabase)?;
    let database = Path::new(&profile).join(".cc-switch").join("cc-switch.db");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| UsageError::InvalidDateRange)?;
    let timestamp = i64::try_from(now.as_secs()).map_err(|_| UsageError::InvalidDateRange)?;
    load_from(&database, timestamp, days)
}

fn load_from(path: &Path, timestamp: i64, days: u32) -> Result<Snapshot, UsageError> {
    let dates = DateWindow::new(timestamp, days)?;
    match path.metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(UsageError::MissingDatabase);
        }
        _ => return Err(UsageError::OpenFailed),
    }
    let sqlite = Sqlite::load()?;
    let database = sqlite.open_readonly(path)?;
    read_snapshot(&database, dates)
}

fn read_snapshot(database: &Connection<'_>, dates: DateWindow) -> Result<Snapshot, UsageError> {
    let statement = database.prepare(QUERY)?;
    statement.bind_number(1, dates.first_timestamp)?;
    statement.bind_number(2, dates.after_last_timestamp)?;
    statement.bind_number(3, dates.first_nominal)?;
    statement.bind_number(4, dates.after_last_nominal)?;

    let mut snapshot = Snapshot {
        first_day: dates.first_day,
        last_day: dates.last_day,
        apps: Default::default(),
    };
    while statement.next()? {
        let app = statement
            .text(0)
            .as_deref()
            .and_then(App::from_database)
            .ok_or(UsageError::ReadFailed)?;
        let usage = &mut snapshot.apps[app as usize];
        let counts = Counts {
            requests: statement.number(2),
            input: statement.number(3),
            output: statement.number(4),
            cache_read: statement.number(5),
            cache_write: statement.number(6),
        };
        let name = statement.text(1).ok_or(UsageError::ReadFailed)?;
        usage.counts.add(counts);
        usage.models.push(Model { name, counts });
    }

    for app in &mut snapshot.apps {
        app.models.sort_by_cached_key(|model| {
            (
                std::cmp::Reverse(model.counts.total()),
                model.name.to_lowercase(),
            )
        });
    }
    Ok(snapshot)
}

struct DateWindow {
    first_day: String,
    last_day: String,
    first_timestamp: i64,
    after_last_timestamp: i64,
    first_nominal: i64,
    after_last_nominal: i64,
}

impl DateWindow {
    fn new(timestamp: i64, days: u32) -> Result<Self, UsageError> {
        let days_before = days.checked_sub(1).ok_or(UsageError::InvalidDateRange)?;
        let ticks =
            i128::from(timestamp) * i128::from(TICKS_PER_SECOND) + i128::from(WINDOWS_EPOCH);
        let utc_now = u64::try_from(ticks).map_err(|_| UsageError::InvalidDateRange)?;
        let utc_now = SystemDate::from_ticks(utc_now)?;
        let mut local_midnight = SystemDate::default();
        // SAFETY: both dates are valid pointers and null selects the active time zone.
        if unsafe {
            SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc_now, &mut local_midnight)
        } == 0
        {
            return Err(UsageError::InvalidDateRange);
        }
        local_midnight.hour = 0;
        local_midnight.minute = 0;
        local_midnight.second = 0;
        local_midnight.milliseconds = 0;

        // Shift the wall calendar before converting each midnight to UTC. Subtracting
        // 24 hours directly from a real UTC boundary would be off across DST changes.
        let nominal_today = local_midnight.ticks()?;
        let offset = TICKS_PER_DAY
            .checked_mul(u64::from(days_before))
            .ok_or(UsageError::InvalidDateRange)?;
        let first_nominal = nominal_today
            .checked_sub(offset)
            .ok_or(UsageError::InvalidDateRange)?;
        let after_last_nominal = nominal_today
            .checked_add(TICKS_PER_DAY)
            .ok_or(UsageError::InvalidDateRange)?;
        let first = SystemDate::from_ticks(first_nominal)?;
        let after_last = SystemDate::from_ticks(after_last_nominal)?;
        Ok(Self {
            first_day: first.iso_date(),
            last_day: local_midnight.iso_date(),
            first_timestamp: first.utc_timestamp()?,
            after_last_timestamp: after_last.utc_timestamp()?,
            first_nominal: unix_seconds(first_nominal)?,
            after_last_nominal: unix_seconds(after_last_nominal)?,
        })
    }
}

#[repr(C)]
#[derive(Default)]
struct SystemDate {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

impl SystemDate {
    fn from_ticks(ticks: u64) -> Result<Self, UsageError> {
        let file_time = FileTime {
            low: ticks as u32,
            high: (ticks >> 32) as u32,
        };
        let mut system_time = Self::default();
        // SAFETY: these pointers refer to the Win32 FILETIME and SYSTEMTIME layouts.
        if unsafe { FileTimeToSystemTime(&file_time, &mut system_time) } == 0 {
            return Err(UsageError::InvalidDateRange);
        }
        Ok(system_time)
    }

    fn ticks(&self) -> Result<u64, UsageError> {
        let mut file_time = FileTime { low: 0, high: 0 };
        // SAFETY: these pointers refer to the Win32 SYSTEMTIME and FILETIME layouts.
        if unsafe { SystemTimeToFileTime(self, &mut file_time) } == 0 {
            return Err(UsageError::InvalidDateRange);
        }
        Ok((u64::from(file_time.high) << 32) | u64::from(file_time.low))
    }

    fn utc_timestamp(&self) -> Result<i64, UsageError> {
        let mut utc = Self::default();
        // SAFETY: null uses the current Windows time zone with per-date DST rules.
        if unsafe { TzSpecificLocalTimeToSystemTimeEx(std::ptr::null(), self, &mut utc) } == 0 {
            return Err(UsageError::InvalidDateRange);
        }
        unix_seconds(utc.ticks()?)
    }

    fn iso_date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

fn unix_seconds(ticks: u64) -> Result<i64, UsageError> {
    let delta = i128::from(ticks) - i128::from(WINDOWS_EPOCH);
    i64::try_from(delta / i128::from(TICKS_PER_SECOND)).map_err(|_| UsageError::InvalidDateRange)
}

#[link(name = "kernel32")]
extern "system" {
    fn SystemTimeToTzSpecificLocalTimeEx(
        zone: *const c_void,
        utc: *const SystemDate,
        local: *mut SystemDate,
    ) -> c_int;
    fn TzSpecificLocalTimeToSystemTimeEx(
        zone: *const c_void,
        local: *const SystemDate,
        utc: *mut SystemDate,
    ) -> c_int;
    fn SystemTimeToFileTime(time: *const SystemDate, file_time: *mut FileTime) -> c_int;
    fn FileTimeToSystemTime(file_time: *const FileTime, time: *mut SystemDate) -> c_int;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_sqlite_returns_grouped_dsh_models_and_cache_counts() {
        let api = Sqlite::load().unwrap();
        let db = api.open_memory().unwrap();
        for sql in [
            "CREATE TABLE proxy_request_logs (
                 app_type, model, request_model, input_tokens, output_tokens, cache_read_tokens,
                 cache_creation_tokens, input_token_semantics, status_code, created_at, data_source
             )",
            "CREATE TABLE usage_daily_rollups (
                 app_type, model, date, request_count, input_tokens, output_tokens,
                 cache_read_tokens, cache_creation_tokens, input_token_semantics
             )",
            "INSERT INTO proxy_request_logs VALUES
                ('dsh', 'glm', NULL, 30, 5, 100, 2, 2, 200, 1796299200, 'dsh_session'),
                ('dsh', 'glm', NULL, 50, 10, 150, 0, 2, 200, 1796299200, 'dsh_session'),
                ('dsh', 'deepseek', NULL, 12, 2, 15, 0, 2, 200, 1796299200, 'dsh_session')",
        ] {
            assert!(!db.prepare(sql).unwrap().next().unwrap());
        }
        let empty = read_snapshot(&db, DateWindow::new(1_796_990_000, 1).unwrap()).unwrap();
        assert_eq!(empty.total(), 0);
        assert_eq!(empty.first_day, empty.last_day);

        let snapshot = read_snapshot(&db, DateWindow::new(1_796_299_200, 7).unwrap()).unwrap();
        let dsh = &snapshot.apps[App::Dsh as usize];
        assert_eq!(dsh.models.len(), 2);
        assert_eq!(dsh.models[0].name, "glm");
        assert_eq!(dsh.models[0].counts.total(), 347);
        assert_eq!(dsh.counts.requests, 3);
        assert_eq!(dsh.counts.cache_read, 265);
        assert_eq!(snapshot.total(), 376);
    }

    #[test]
    fn missing_database_does_not_create_a_file() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let nonexistent = std::env::temp_dir().join(format!("petdex-usage-{nonce}.db"));
        assert_eq!(
            load_from(&nonexistent, 0, 7).unwrap_err(),
            UsageError::MissingDatabase
        );
        assert!(!nonexistent.exists());
    }
}
