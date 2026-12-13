use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};

use chordin::pull::{self, PullOptions};
use chordin::record;
use chordin::run::{try_orderings, TryOptions};
use chordin::sql;
use chordin::text::{self, Style};

/// Tries ORDER BY candidates for a ClickHouse table on a local copy of its rows and ranks
/// them by how much of the table your queries have to read.
#[derive(Parser)]
#[command(name = "chordin", version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

// One value of this exists per process, so the size of its largest variant costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// Build the table once per candidate ORDER BY, run the queries, rank the candidates
    ///
    /// The CREATE TABLE statement and the queries run in clickhouse local with your
    /// permissions, and SQL can read and write files. Read a schema or queries file that
    /// someone else wrote before you use it.
    Try(TryArgs),
    /// Print the report of an earlier run from its record, without running anything
    Show(ShowArgs),
    /// Fetch a table's definition, a sample of its rows and its queries from a server
    ///
    /// Runs `clickhouse client` once, with the options after `--`, and writes schema.sql,
    /// sample.parquet and queries.sql to a directory. The queries are the SELECT
    /// statements on the table in system.query_log. chordin only reads from the server.
    ///
    ///   chordin pull db.events -- --host example.clickhouse.cloud --secure --login
    #[command(verbatim_doc_comment)]
    Pull(PullArgs),
}

#[derive(Clone, Copy, ValueEnum)]
enum Color {
    /// Colors when the report goes to a terminal and NO_COLOR is not set
    Auto,
    Always,
    Never,
}

impl Color {
    fn style(self) -> Style {
        let color = match self {
            Color::Always => true,
            Color::Never => false,
            Color::Auto => {
                std::io::stdout().is_terminal()
                    && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
            }
        };
        Style { color }
    }
}

#[derive(Args)]
struct ShowArgs {
    /// A file written by `chordin try --record` or `chordin try --json`
    #[arg(value_name = "RECORD")]
    record: PathBuf,

    /// Rows of the ranking to print
    #[arg(long, default_value_t = 10, value_name = "N")]
    top: usize,

    /// Print the record instead of the report, with its summary worked out again from the
    /// trials by this version of chordin
    #[arg(long)]
    json: bool,

    #[arg(long, value_enum, default_value_t = Color::Auto, value_name = "WHEN")]
    color: Color,
}

#[derive(Args)]
struct PullArgs {
    /// The table on the server
    #[arg(value_name = "[DB.]TABLE")]
    table: String,

    /// Directory to write to, which has to be new or empty. Default: the table's name
    #[arg(long, value_name = "DIR")]
    out: Option<PathBuf>,

    /// Take the queries of the last N days from system.query_log
    #[arg(long, default_value_t = 30, value_name = "N")]
    days: u32,

    /// Rows to aim for in the sample. A table with fewer rows is taken whole
    #[arg(long, default_value_t = 5_000_000, value_name = "N")]
    sample_rows: u64,

    /// Query shapes to take, the most frequent first. Statements that differ only in
    /// their constants are one shape
    #[arg(long, default_value_t = 50, value_name = "N")]
    max_queries: usize,

    /// Leave out query shapes that ran fewer than N times, such as the statements
    /// somebody typed once
    #[arg(long, default_value_t = 1, value_name = "N")]
    min_runs: u64,

    #[arg(long, value_enum, default_value_t = Color::Auto, value_name = "WHEN")]
    color: Color,

    /// The clickhouse binary to run as `clickhouse client`
    #[arg(long, default_value = "clickhouse", value_name = "PATH")]
    clickhouse_path: PathBuf,

    /// Connection options for `clickhouse client`, such as --host, --secure, --login or
    /// --connection. Without any, the client connects to localhost
    #[arg(last = true, value_name = "CLIENT OPTIONS")]
    client: Vec<String>,
}

#[derive(Args)]
struct TryArgs {
    /// SQL file with the CREATE TABLE statement; chordin runs that statement and no other
    #[arg(long, value_name = "FILE")]
    schema: PathBuf,

    /// Sample of the table's rows: any file clickhouse-local reads by its extension
    /// (Parquet, CSV with a header, Native, ...). Columns are matched by name
    #[arg(long, value_name = "FILE")]
    data: PathBuf,

    /// SQL file with the SELECT statements to measure, separated by semicolons.
    /// A `-- weight: N` comment before a statement makes it count N times
    #[arg(long, value_name = "FILE")]
    queries: PathBuf,

    /// Table to use when the schema file has several CREATE TABLE statements
    #[arg(long, value_name = "[DB.]TABLE")]
    table: Option<String>,

    /// Key expressions to permute, comma-separated, e.g. "town, toYYYYMM(date)".
    /// Default: the columns the queries mention
    #[arg(long, value_name = "EXPRS")]
    columns: Option<String>,

    /// Longest ORDER BY to try
    #[arg(long, default_value_t = 3, value_name = "N")]
    depth: usize,

    /// Upper bound for the multi-column orderings. When every ordering up to --depth
    /// does not fit, each length is grown from the best orderings one column shorter
    #[arg(long, default_value_t = 400, value_name = "N")]
    max_trials: u64,

    /// Rows in the real table, when --data is a sample of it. Granules in the trial tables
    /// shrink by the same ratio, so that keys prune on the sample the way they do on the
    /// real table
    #[arg(long, value_name = "N")]
    table_rows: Option<u64>,

    /// Times each query runs per ordering (the duration reported is the fastest run)
    #[arg(long, default_value_t = 1, value_name = "N")]
    runs: usize,

    /// Rows of the ranking to print
    #[arg(long, default_value_t = 10, value_name = "N")]
    top: usize,

    /// Also write the record of the run to this file: every input, every trial and the
    /// conclusions, as JSON. `chordin show FILE` prints the report from it again
    #[arg(long, value_name = "FILE")]
    record: Option<PathBuf>,

    /// Print the record on stdout instead of the report
    #[arg(long)]
    json: bool,

    #[arg(long, value_enum, default_value_t = Color::Auto, value_name = "WHEN")]
    color: Color,

    /// Build the trial tables in a new directory under DIR instead of the system temp
    /// directory. The new directory is removed at the end
    #[arg(long, value_name = "DIR")]
    work_dir: Option<PathBuf>,

    /// Keep the directory of the run: every trial table and the scripts that built it
    #[arg(long)]
    keep: bool,

    /// The clickhouse binary to run as `clickhouse local`
    #[arg(long, default_value = "clickhouse", value_name = "PATH")]
    clickhouse_path: PathBuf,

    /// No progress on stderr (a terminal gets one line that is redrawn, anything else
    /// a line per trial)
    #[arg(short, long)]
    quiet: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Cmd::Try(args) => try_command(args),
        Cmd::Show(args) => show_command(args),
        Cmd::Pull(args) => pull_command(args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // An error can quote the input files and what clickhouse-local printed.
            eprintln!("chordin: {}", sql::printable(&error.to_string()));
            for cause in error.chain().skip(1) {
                eprintln!("  {}", sql::printable(&cause.to_string()));
            }
            ExitCode::FAILURE
        }
    }
}

/// A run takes minutes: a record that cannot be written should be found out before it.
fn check_record_path(path: &Path) -> Result<()> {
    if path.is_dir() {
        bail!("--record {} is a directory", path.display());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.is_dir() {
            bail!("--record: there is no directory {}", parent.display());
        }
    }
    // A link to a file that is not there yet: the file the run will write is at the end
    // of the links.
    let mut target = path.to_path_buf();
    for _ in 0..32 {
        match std::fs::read_link(&target) {
            Ok(link) if !target.exists() => {
                target = target.parent().unwrap_or(Path::new("")).join(link);
            }
            _ => break,
        }
    }
    // Opening the file for writing says whether the run can write it. A file that is there
    // keeps its content until the run is over, and one that is not is not left behind.
    let opened = if target.exists() {
        std::fs::OpenOptions::new().append(true).open(&target)
    } else {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .inspect(|_| {
                let _ = std::fs::remove_file(&target);
            })
    };
    opened
        .map(|_| ())
        .with_context(|| format!("--record: cannot write {}", path.display()))
}

fn pull_command(args: PullArgs) -> Result<()> {
    let opts = PullOptions {
        table: args.table,
        out: args.out,
        days: args.days,
        sample_rows: args.sample_rows,
        max_queries: args.max_queries,
        min_runs: args.min_runs,
        clickhouse: args.clickhouse_path,
        client_args: args.client,
    };
    let pulled = pull::pull(&opts)?;
    print!("{}", pull::render(&pulled, args.color.style()));
    Ok(())
}

fn show_command(args: ShowArgs) -> Result<()> {
    let text = std::fs::read_to_string(&args.record)
        .with_context(|| format!("could not read {}", args.record.display()))?;
    let outcome =
        record::read(&text).with_context(|| format!("could not use {}", args.record.display()))?;
    if args.json {
        print!("{}", record::write(&outcome)?);
    } else {
        print!("{}", text::render(&outcome, args.top, args.color.style())?);
    }
    Ok(())
}

fn try_command(args: TryArgs) -> Result<()> {
    if let Some(path) = &args.record {
        check_record_path(path)?;
    }
    let columns: Vec<String> = match &args.columns {
        Some(list) => sql::split_top_level(list, b',')
            .into_iter()
            .filter(|c| !c.is_empty())
            .collect(),
        None => Vec::new(),
    };
    let opts = TryOptions {
        schema: args.schema,
        data: args.data,
        queries: args.queries,
        table: args.table,
        columns,
        depth: args.depth.max(1),
        max_trials: args.max_trials,
        runs: args.runs.max(1),
        table_rows: args.table_rows,
        work_dir: args.work_dir,
        keep: args.keep,
        clickhouse: args.clickhouse_path,
        quiet: args.quiet,
    };
    let outcome = try_orderings(&opts)?;
    let record = record::write(&outcome)?;
    // The report comes first: a record that cannot be written after all does not cost the
    // run its result.
    if args.json {
        print!("{}", record);
    } else {
        print!("{}", text::render(&outcome, args.top, args.color.style())?);
    }
    if let Some(dir) = &outcome.work_dir {
        eprintln!("work directory left in place: {}", dir.display());
    }
    if let Some(path) = &args.record {
        std::fs::write(path, &record)
            .with_context(|| format!("could not write {}", path.display()))?;
        eprintln!(
            "\nrecord: {}  (chordin show {} prints this report again)",
            path.display(),
            path.display()
        );
    }
    Ok(())
}
