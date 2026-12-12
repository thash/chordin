//! `chordin pull` against a real `clickhouse server`, started for the test on free ports.
//! The test returns early, with a line on stderr, when there is no clickhouse binary.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use chordin::pull::{pull, PullOptions};
use chordin::run::{try_orderings, TryOptions};
use chordin::workload;

fn clickhouse() -> Option<PathBuf> {
    let bin = PathBuf::from(
        std::env::var("CHORDIN_CLICKHOUSE").unwrap_or_else(|_| "clickhouse".to_string()),
    );
    let runs = Command::new(&bin)
        .args(["local", "--version"])
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !runs {
        eprintln!("skipped: no clickhouse binary (set CHORDIN_CLICKHOUSE)");
    }
    runs.then_some(bin)
}

/// A server with a query log, in a scratch directory, stopped when the value is dropped.
struct Server {
    child: Child,
    bin: PathBuf,
    dir: PathBuf,
    port: u16,
}

impl Server {
    fn start(name: &str, bin: PathBuf) -> Server {
        let dir =
            std::env::temp_dir().join(format!("chordin-pull-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        // The server opens these five ports. Each is free at the moment it is picked.
        let ports: Vec<u16> = (0..5)
            .map(|_| TcpListener::bind("127.0.0.1:0").unwrap())
            .collect::<Vec<_>>()
            .iter()
            .map(|l| l.local_addr().unwrap().port())
            .collect();
        let log = std::fs::File::create(dir.join("server.log")).unwrap();
        // Without this the server forks, and killing the process started here leaves the
        // fork running.
        let child = Command::new(&bin)
            .env("CLICKHOUSE_WATCHDOG_ENABLE", "0")
            .current_dir(&dir)
            .args(["server", "--"])
            .arg(format!("--path={}/", dir.join("data").display()))
            .arg(format!("--tcp_port={}", ports[0]))
            .arg(format!("--http_port={}", ports[1]))
            .arg(format!("--mysql_port={}", ports[2]))
            .arg(format!("--postgresql_port={}", ports[3]))
            .arg(format!("--interserver_http_port={}", ports[4]))
            .args([
                "--listen_host=127.0.0.1",
                "--query_log.database=system",
                "--query_log.table=query_log",
                "--query_log.flush_interval_milliseconds=500",
                "--logger.level=warning",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let server = Server {
            child,
            bin,
            dir,
            port: ports[0],
        };
        let started = Instant::now();
        while !server.try_client("SELECT 1").0 {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the server did not start; see {}",
                server.dir.join("server.log").display()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        server
    }

    fn try_client(&self, sql: &str) -> (bool, String) {
        let out = Command::new(&self.bin)
            .arg("client")
            .arg("--port")
            .arg(self.port.to_string())
            .arg("--query")
            .arg(sql)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn client(&self, sql: &str) {
        let (ok, stderr) = self.try_client(sql);
        assert!(ok, "{}\n{}", sql, stderr);
    }

    fn options(&self, table: &str, out: &Path) -> PullOptions {
        PullOptions {
            table: table.to_string(),
            out: Some(out.to_path_buf()),
            days: 30,
            sample_rows: 100_000,
            max_queries: 50,
            min_runs: 1,
            clickhouse: self.bin.clone(),
            client_args: vec!["--port".to_string(), self.port.to_string()],
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A failed test keeps its files, the server's log among them.
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

#[test]
fn pulls_a_table_and_tries_it() {
    let Some(bin) = clickhouse() else { return };
    let server = Server::start("main", bin.clone());
    server.client(
        "CREATE DATABASE shop; \
         CREATE TABLE shop.events (id UInt64, tenant UInt32, day Date, kind LowCardinality(String), value Float64) \
         ENGINE = MergeTree ORDER BY id; \
         INSERT INTO shop.events SELECT number, cityHash64(number) % 500, \
             toDate('2024-01-01') + toUInt16(cityHash64(number, 1) % 365), \
             ['view', 'click', 'buy'][number % 3 + 1], number / 7 \
         FROM numbers(300000)",
    );
    // Three runs of one shape, written against the bare table name, two of another, one
    // that reads a second table, and one statement that is not a SELECT.
    for tenant in [7, 42, 99] {
        server.client(&format!(
            "USE shop; SELECT count(), avg(value) FROM events WHERE tenant = {}",
            tenant
        ));
    }
    for day in ["2024-03-01", "2024-06-15"] {
        server.client(&format!(
            "SELECT kind, count() FROM shop.events WHERE day = '{}' GROUP BY kind;",
            day
        ));
    }
    server.client(
        "SELECT count() FROM shop.events AS e INNER JOIN system.one AS o ON e.id = o.dummy",
    );
    server.client(
        "CREATE TABLE shop.copy ENGINE = Memory AS SELECT * FROM shop.events WHERE tenant = 1",
    );
    server.client("SYSTEM FLUSH LOGS");

    let out = server.dir.join("pulled");
    let pulled = pull(&server.options("shop.events", &out)).unwrap();

    assert_eq!(pulled.info.rows, 300_000);
    assert_eq!(pulled.info.every, 3);
    assert!(
        (95_000..105_000).contains(&pulled.sample_rows),
        "{} rows in the sample",
        pulled.sample_rows
    );
    let schema = std::fs::read_to_string(out.join("schema.sql")).unwrap();
    assert!(schema.starts_with("CREATE TABLE shop.events"), "{}", schema);

    let (queries, notes) = workload::load(&out.join("queries.sql")).unwrap();
    assert!(notes.is_empty(), "{:?}", notes);
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].weight, 3.0);
    assert!(queries[0].sql.contains("FROM events WHERE tenant = "));
    assert_eq!(queries[1].weight, 2.0);
    assert!(
        queries[1].sql.ends_with("GROUP BY kind"),
        "{}",
        queries[1].sql
    );
    // The log also says what the server read: every row here, since `tenant` is not in
    // the key.
    assert_eq!(pulled.shapes[0].read_rows, 300_000);
    assert_eq!(pulled.shapes[0].read_rows_avg, 300_000);
    let left_out: Vec<_> = pulled
        .shapes
        .iter()
        .filter(|s| !s.other_tables.is_empty())
        .collect();
    assert_eq!(left_out.len(), 1);
    assert_eq!(left_out[0].other_tables, vec!["system.one"]);

    // The statements of the first pull read the table too. A second pull leaves them out.
    server.client("SYSTEM FLUSH LOGS");
    let again = pull(&server.options("shop.events", &server.dir.join("again"))).unwrap();
    assert_eq!(again.shapes.len(), pulled.shapes.len());
    assert_eq!(again.sample_rows, pulled.sample_rows);

    // With --min-runs 3, the shape that ran twice and the join that ran once stay out.
    let mut frequent = server.options("shop.events", &server.dir.join("frequent"));
    frequent.min_runs = 3;
    let frequent = pull(&frequent).unwrap();
    assert_eq!(frequent.shapes.len(), 1);
    assert_eq!(frequent.shapes[0].runs, 3);

    // The files are what `chordin try` takes, and the query written against the bare
    // table name runs in the trial tables.
    let command = pulled.next_command();
    let zone = pulled.info.server_timezone.clone();
    assert_eq!(
        command[command.len() - 4..],
        ["--table-rows", "300000", "--timezone", zone.as_str()]
    );
    let outcome = try_orderings(&TryOptions {
        schema: out.join("schema.sql"),
        data: out.join("sample.parquet"),
        queries: out.join("queries.sql"),
        table: None,
        columns: Vec::new(),
        depth: 2,
        max_trials: 400,
        runs: 1,
        table_rows: Some(pulled.info.rows),
        timezone: Some(zone),
        work_dir: Some(server.dir.clone()),
        keep: false,
        clickhouse: bin.clone(),
        quiet: true,
    })
    .unwrap();
    assert_eq!(outcome.queries.len(), 2);
    assert!(
        outcome.notes.iter().all(|n| !n.contains("failed")),
        "{:?}",
        outcome.notes
    );
    let analysis = chordin::report::analyze(&outcome).unwrap();
    assert_eq!(outcome.trials[analysis.best].key[0], "tenant");

    // Nothing that exists is overwritten.
    let error = pull(&server.options("shop.events", &out)).err().unwrap();
    assert!(error.to_string().contains("is not empty"), "{}", error);

    // A table that is not there: the client's message is passed on, and pull fails.
    let error = pull(&server.options("shop.nothing", &server.dir.join("nothing")))
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("clickhouse client failed"),
        "{}",
        error
    );
    // A failed pull leaves nothing behind.
    assert!(!server.dir.join("nothing").exists());

    // A view has no parts to sample by: pull says so before it reads anything.
    server.client("CREATE VIEW shop.recent AS SELECT * FROM shop.events WHERE day >= '2024-12-01'");
    let error = pull(&server.options("shop.recent", &server.dir.join("view")))
        .err()
        .unwrap();
    assert!(error.to_string().contains("MergeTree family"), "{}", error);

    // A table nobody has queried still gives a schema and a sample.
    server.client("CREATE TABLE shop.quiet (a UInt32) ENGINE = MergeTree ORDER BY a; INSERT INTO shop.quiet SELECT number FROM numbers(1000)");
    let quiet = pull(&server.options("shop.quiet", &server.dir.join("quiet"))).unwrap();
    assert!(quiet.shapes.is_empty());
    assert_eq!(quiet.sample_rows, 1000);
    assert!(!quiet.next_command().contains(&"--table-rows".to_string()));
}

#[test]
fn the_command_passes_the_client_options_on() {
    let Some(bin) = clickhouse() else { return };
    let server = Server::start("cli", bin.clone());
    server.client(
        "CREATE TABLE default.t (a UInt32, b UInt32) ENGINE = MergeTree ORDER BY a; \
         INSERT INTO default.t SELECT number, number % 10 FROM numbers(5000)",
    );
    server.client("SELECT count() FROM default.t WHERE b = 3");
    server.client("SYSTEM FLUSH LOGS");

    let out = server.dir.join("out dir");
    let run = Command::new(env!("CARGO_BIN_EXE_chordin"))
        .arg("pull")
        .arg("t")
        .arg("--out")
        .arg(&out)
        .arg("--clickhouse")
        .arg(&bin)
        .args(["--color", "never", "--", "--port"])
        .arg(server.port.to_string())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success(),
        "{}\n{}",
        stdout,
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(stdout.contains("  ·  pull t  ·  ClickHouse "), "{}", stdout);
    assert!(stdout.contains("all 5,000 rows"), "{}", stdout);
    assert!(stdout.contains("1×  WHERE b = 3\n"), "{}", stdout);
    // The directory has a space in its name: the command to copy quotes it.
    assert!(stdout.contains("out dir/schema.sql'"), "{}", stdout);
    assert!(out.join("sample.parquet").is_file());

    // A wrong port: the client's own message reaches stderr, and chordin exits with 1.
    let run = Command::new(env!("CARGO_BIN_EXE_chordin"))
        .arg("pull")
        .arg("t")
        .arg("--out")
        .arg(server.dir.join("unreachable"))
        .arg("--clickhouse")
        .arg(&bin)
        .args(["--", "--port", "1"])
        .output()
        .unwrap();
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("Connection refused"), "{}", stderr);
    assert!(
        stderr.contains("chordin: clickhouse client failed"),
        "{}",
        stderr
    );
}
