//! Runs scripts through `clickhouse local`, the only engine chordin uses.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

/// clickhouse-local keeps no query log unless a config asks for one. The query log is where
/// the rows and bytes each query read come from.
const CONFIG: &str = r#"<clickhouse>
    <query_log>
        <database>system</database>
        <table>query_log</table>
        <flush_interval_milliseconds>7500</flush_interval_milliseconds>
    </query_log>
</clickhouse>
"#;

/// What a ClickHouse server writes to `metadata/system.sql` in its data directory.
/// Before 26.11, clickhouse-local kept the `system` database in memory unless this file was
/// already there: the rows of the query log reached the disk, the definition of the table
/// did not, and the next process failed with "Unknown table expression identifier
/// 'system.query_log'" (https://github.com/ClickHouse/ClickHouse/pull/130960).
/// From 26.11 on clickhouse-local writes the file itself, with a UUID of its own.
const SYSTEM_DATABASE: &str =
    "ATTACH DATABASE _ UUID '90519538-2585-49dd-a639-17b6ad9135db'\nENGINE = Atomic\n";

pub enum Mode {
    /// Stop at the first failing statement and return what the script printed.
    Strict,
    /// Keep going after a failing statement and discard everything the script prints.
    /// Used for the workload: a failed query is found in the query log afterwards.
    Lenient,
    /// Keep going after a failing statement and return what the others printed.
    Collect,
}

pub struct Local {
    bin: PathBuf,
    config: PathBuf,
}

impl Local {
    /// `work` receives the config file. It has to be a directory nothing else writes to:
    /// clickhouse-local also reads the `conf.d` and `config.d` directories next to its config.
    pub fn new(bin: &Path, work: &Path) -> Result<Local> {
        let config = work.join("clickhouse-local.xml");
        std::fs::write(&config, CONFIG)
            .with_context(|| format!("could not write {}", config.display()))?;
        let local = Local {
            bin: bin.to_path_buf(),
            config,
        };
        local.version()?;
        Ok(local)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        let name = self
            .bin
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !name.ends_with("-local") {
            cmd.arg("local");
        }
        // A time written without a zone, such as '2026-01-02 03:00:00', is read in the zone
        // of the process. UTC is the zone ClickHouse Cloud runs in, and a run does not change
        // with the zone of the machine. clickhouse-local takes its zone from the environment,
        // not from its config file.
        cmd.env("TZ", "UTC");
        cmd
    }

    pub fn version(&self) -> Result<String> {
        let out = self.command().arg("--version").output().with_context(|| {
            format!(
                "could not run `{} local`; install ClickHouse or pass --clickhouse-path <path>",
                self.bin.display()
            )
        })?;
        if !out.status.success() {
            bail!(
                "`{} local --version` failed:\n{}",
                self.bin.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Runs `script` against the database stored in `data_dir` (created on first use).
    /// `<data_dir>.sql`, next to the directory, collects every script that ran against it,
    /// in the order they ran: with `--keep` that file shows how a trial table was built
    /// and measured.
    pub fn run(&self, data_dir: &Path, script: &str, mode: Mode) -> Result<String> {
        let history = data_dir.with_extension("sql");
        let earlier = std::fs::read_to_string(&history).unwrap_or_default();
        let separator = if earlier.is_empty() { "" } else { "\n" };
        std::fs::write(&history, format!("{}{}{}", earlier, separator, script))
            .with_context(|| format!("could not write {}", history.display()))?;
        // clickhouse-local runs the one script; the file goes away once it has.
        let script_file = data_dir.with_extension("run.sql");
        std::fs::write(&script_file, script)
            .with_context(|| format!("could not write {}", script_file.display()))?;
        let result = self.run_file(data_dir, &script_file, mode);
        let _ = std::fs::remove_file(&script_file);
        result
    }

    fn run_file(&self, data_dir: &Path, script_file: &Path, mode: Mode) -> Result<String> {
        let metadata = data_dir.join("metadata");
        let system = metadata.join("system.sql");
        if !system.exists() {
            std::fs::create_dir_all(&metadata)
                .and_then(|_| std::fs::write(&system, SYSTEM_DATABASE))
                .with_context(|| format!("could not write {}", system.display()))?;
        }
        let mut cmd = self.command();
        cmd.arg("--path")
            .arg(data_dir)
            .arg("--config-file")
            .arg(&self.config)
            .arg("--queries-file")
            .arg(script_file)
            .stdin(Stdio::null());
        match mode {
            Mode::Strict => {
                let out = cmd.output().context("could not start clickhouse-local")?;
                if !out.status.success() {
                    bail!("{}", last_lines(&String::from_utf8_lossy(&out.stderr), 12));
                }
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            }
            Mode::Lenient => {
                cmd.arg("--ignore-error")
                    .arg("--output-format")
                    .arg("Null")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                cmd.status().context("could not start clickhouse-local")?;
                Ok(String::new())
            }
            Mode::Collect => {
                cmd.arg("--ignore-error").stderr(Stdio::null());
                let out = cmd.output().context("could not start clickhouse-local")?;
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            }
        }
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let from = lines.len().saturating_sub(n);
    lines[from..].join("\n")
}
