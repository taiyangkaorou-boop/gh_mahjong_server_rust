//! 控制台和文件共用日志格式。按 UTC 日期轮转，保留当天和之前六天的日志。
pub(crate) mod operations;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use time::{Date, Duration, OffsetDateTime, macros::format_description};
use tracing::{Event, Level, Subscriber};
use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::{
    EnvFilter,
    fmt::{
        FmtContext, FormatEvent, FormatFields,
        format::Writer,
        time::{FormatTime, SystemTime},
    },
    registry::LookupSpan,
};

const FATAL_TARGET: &str = "gh_mahjong_server_rust::fatal";

/// 用独立 target 标识进程级故障，使其可独立显示和筛选。
pub fn fatal(error: &anyhow::Error) {
    tracing::error!(target: FATAL_TARGET, error = %format_args!("{error:#}"), "server terminated");
}

struct LogFormat;

impl<S, N> FormatEvent<S, N> for LogFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        let severity = match (*meta.level(), meta.target()) {
            (Level::ERROR, FATAL_TARGET) => "FATAL",
            (Level::ERROR, _) => "ERROR",
            (Level::WARN, _) => "WARNING",
            (Level::INFO, _) => "INFO",
            _ => "TRACE",
        };
        SystemTime.format_time(&mut writer)?;
        write!(writer, " {severity} {} ", meta.target())?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

fn log_filter(value: &str) -> anyhow::Result<EnvFilter> {
    let value = match value.trim().to_ascii_lowercase().as_str() {
        "fatal" => format!("off,{FATAL_TARGET}=error"),
        "warning" => "warn".to_owned(),
        "error" | "info" | "trace" | "debug" | "warn" => value.trim().to_ascii_lowercase(),
        _ => value.to_owned(),
    };
    Ok(EnvFilter::try_new(value)?)
}

struct DailyFile {
    directory: PathBuf,
    day: Date,
    file: File,
}

impl DailyFile {
    fn open(directory: &Path, day: Date) -> io::Result<Self> {
        fs::create_dir_all(directory)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join(format!("gbmj.{day}.log")))?;
        prune_logs(directory, day)?;
        Ok(Self {
            directory: directory.to_owned(),
            day,
            file,
        })
    }

    fn write_on(&mut self, day: Date, data: &[u8]) -> io::Result<()> {
        if self.day != day {
            *self = Self::open(&self.directory, day)?;
        }
        self.file.write_all(data)
    }
}

fn prune_logs(directory: &Path, day: Date) -> io::Result<()> {
    let cutoff = day.saturating_sub(Duration::days(6));
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(date) = name
            .to_str()
            .and_then(|s| s.strip_prefix("gbmj."))
            .and_then(|s| s.strip_suffix(".log"))
            .and_then(|s| Date::parse(s, format_description!("[year]-[month]-[day]")).ok())
        else {
            continue;
        };
        if date < cutoff && entry.file_type()?.is_file() {
            match fs::remove_file(entry.path()) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                result => result?,
            }
        }
    }
    Ok(())
}

// 安静的服务器也要执行保留策略，不能一直等到下一条日志再清理。
async fn maintain_retention(directory: PathBuf) {
    loop {
        let now = OffsetDateTime::now_utc();
        let midnight = (now.date() + Duration::DAY).midnight().assume_utc();
        tokio::time::sleep((midnight - now).unsigned_abs()).await;
        let path = directory.clone();
        match tokio::task::spawn_blocking(move || {
            prune_logs(&path, OffsetDateTime::now_utc().date())
        })
        .await
        {
            Ok(Ok(())) => (),
            Ok(Err(error)) => tracing::error!(%error, "could not expire old log files"),
            Err(error) => tracing::error!(%error, "log retention task failed"),
        }
    }
}

struct Outputs(DailyFile);

impl Write for Outputs {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let console = io::stderr().lock().write_all(data);
        if let Err(e) = self.0.write_on(OffsetDateTime::now_utc().date(), data) {
            // 文件系统故障时仍可从控制台排查，避免递归调用日志器。
            let _ = writeln!(io::stderr().lock(), "ERROR log file write failed: {e}");
            return Err(e);
        }
        console.map(|()| data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.file.flush()?;
        io::stderr().flush()
    }
}

/// 在 Tokio 运行时内安装全局日志器。主程序保留 guard，退出时排空后台写入队列。
pub fn init() -> anyhow::Result<WorkerGuard> {
    let directory =
        std::env::var_os("GBMJ_LOG_DIR").map_or_else(|| PathBuf::from("logs"), PathBuf::from);
    let level = match std::env::var("GBMJ_LOG_LEVEL") {
        Ok(value) => {
            anyhow::ensure!(
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "trace" | "info" | "warning" | "warn" | "error" | "fatal"
                ),
                "GBMJ_LOG_LEVEL expects trace, info, warning, error or fatal"
            );
            if value.trim().eq_ignore_ascii_case("trace") {
                // 精细排查本服会话时，依赖库仍只写警告和错误。
                "warn,gh_mahjong_server_rust=trace".to_owned()
            } else {
                value
            }
        }
        Err(std::env::VarError::NotPresent) => {
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_owned())
        }
        Err(e) => return Err(e.into()),
    };
    let runtime = tokio::runtime::Handle::try_current()?;
    let filter = log_filter(&level)?;
    let file = DailyFile::open(&directory, OffsetDateTime::now_utc().date())?;
    let (writer, guard) = NonBlockingBuilder::default()
        .buffered_lines_limit(1024)
        .lossy(false)
        .finish(Outputs(file));
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(filter)
        .event_format(LogFormat)
        .with_writer(writer)
        .try_init()
        .map_err(anyhow::Error::msg)?;
    runtime.spawn(maintain_retention(directory));
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use time::macros::date;

    #[derive(Clone)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn capture(filter: &str) -> String {
        let output = Capture(Arc::new(Mutex::new(Vec::new())));
        let sink = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_env_filter(log_filter(filter).unwrap())
            .event_format(LogFormat)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!("trace sample");
            tracing::info!(room_id = 12, "start");
            tracing::warn!("warning sample");
            tracing::error!("error sample");
            fatal(&anyhow::anyhow!("fatal sample"));
        });
        String::from_utf8(output.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn separates_fatal_from_error_and_filters_all_five_levels() {
        for (setting, expected) in [
            ("trace", 5),
            ("info", 4),
            ("warning", 3),
            ("error", 2),
            ("fatal", 1),
        ] {
            let text = capture(setting);
            assert_eq!(text.lines().count(), expected, "{text}");
            assert!(text.contains(" FATAL "));
        }
        let text = capture("trace");
        for level in ["TRACE", "INFO", "WARNING", "ERROR", "FATAL"] {
            assert!(text.contains(&format!(" {level} ")));
        }
        assert!(text.contains("room_id=12"));
        assert!(log_filter("not a valid filter = ???").is_err());
    }

    #[test]
    fn rolls_at_midnight_appends_on_restart_and_removes_only_expired_logs() {
        let dir = std::env::temp_dir().join(format!("gbmj_log_{:016x}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        for name in [
            "gbmj.2025-01-01.log",
            "gbmj.2025-12-31.log",
            "gbmj.2026-01-01.log",
            "custom.log",
        ] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let day = date!(2026 - 01 - 06);
        let mut out = DailyFile::open(&dir, day).unwrap();
        assert!(!dir.join("gbmj.2025-01-01.log").exists());
        assert!(dir.join("gbmj.2025-12-31.log").exists());
        out.write_on(day, b"one").unwrap();
        drop(out);
        let mut out = DailyFile::open(&dir, day).unwrap();
        out.write_on(day, b"two").unwrap();
        out.write_on(date!(2026 - 01 - 07), b"three").unwrap();
        drop(out);
        assert_eq!(
            fs::read(dir.join("gbmj.2026-01-06.log")).unwrap(),
            b"onetwo"
        );
        assert_eq!(fs::read(dir.join("gbmj.2026-01-07.log")).unwrap(), b"three");
        assert!(!dir.join("gbmj.2025-12-31.log").exists());
        assert!(dir.join("gbmj.2026-01-01.log").exists() && dir.join("custom.log").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
