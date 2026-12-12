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

pub enum Mode {
    /// Stop at the first failing statement and return what the script printed.
    Strict,
    /// Keep going after a failing statement and discard everything the script prints.
    /// Used for the workload: a failed query is found in the query log afterwards.
    Lenient,
}

pub struct Local {
    bin: PathBuf,
    config: PathBuf,
    /// The time zone clickhouse-local runs in. None: the zone of this machine.
    timezone: Option<String>,
}

impl Local {
    /// `work` receives the config file. It has to be a directory nothing else writes to:
    /// clickhouse-local also reads the `conf.d` and `config.d` directories next to its config.
    ///
    /// With a `timezone`, clickhouse-local runs as a server in that zone does: a time
    /// written without a zone, such as `'2026-01-02 03:00:00'`, means that time there.
    pub fn new(bin: &Path, work: &Path, timezone: Option<&str>) -> Result<Local> {
        let config = work.join("clickhouse-local.xml");
        std::fs::write(&config, CONFIG)
            .with_context(|| format!("could not write {}", config.display()))?;
        let local = Local {
            bin: bin.to_path_buf(),
            config,
            timezone: timezone.map(str::to_string),
        };
        local.version()?;
        if let Some(zone) = timezone {
            local.check_timezone(zone, work)?;
        }
        Ok(local)
    }

    /// clickhouse-local takes its time zone from the environment, not from its config file.
    fn check_timezone(&self, zone: &str, work: &Path) -> Result<()> {
        let scratch = work.join("timezone");
        let out = self
            .command()
            .arg("--path")
            .arg(&scratch)
            .arg("--query")
            .arg("SELECT timezone()")
            .stdin(Stdio::null())
            .output()
            .context("could not start clickhouse-local")?;
        let _ = std::fs::remove_dir_all(&scratch);
        if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim().is_empty() {
            bail!(
                "--timezone {}: clickhouse does not know this time zone; use a name from \
                 system.time_zones, such as UTC or Asia/Tokyo",
                zone
            );
        }
        Ok(())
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
        if let Some(zone) = &self.timezone {
            cmd.env("TZ", zone);
        }
        cmd
    }

    pub fn version(&self) -> Result<String> {
        let out = self.command().arg("--version").output().with_context(|| {
            format!(
                "could not run `{} local`; install ClickHouse or pass --clickhouse <path>",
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
    /// The script is written next to the directory as `<data_dir>.sql`.
    pub fn run(&self, data_dir: &Path, script: &str, mode: Mode) -> Result<String> {
        let script_file = data_dir.with_extension("sql");
        std::fs::write(&script_file, script)
            .with_context(|| format!("could not write {}", script_file.display()))?;
        let mut cmd = self.command();
        cmd.arg("--path")
            .arg(data_dir)
            .arg("--config-file")
            .arg(&self.config)
            .arg("--queries-file")
            .arg(&script_file)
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
        }
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let from = lines.len().saturating_sub(n);
    lines[from..].join("\n")
}
