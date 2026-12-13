# chordin

Try every `ORDER BY` for a ClickHouse table on a local sample, and see which one makes
your queries read the least. The name is pronounced "KOR-din".

![chordin report for the UK price paid table: the current ORDER BY reads 83% of the table, the best one 27%](docs/report.png)

Each percentage is the rows the queries read, out of the rows in the table, averaged over
the queries. 100% is a full scan by every query, and lower is better.

chordin takes a table definition, a sample of the table's rows and the queries you run
against it. It builds the table once per candidate `ORDER BY` in `clickhouse local`, runs
every query against every candidate, and ranks the candidates by that percentage. All of
this runs on your machine.

```
chordin try --schema schema.sql --data sample.parquet --queries queries.sql \
    --table-rows 31791593
```

The image shows the report for the
[UK price paid](https://clickhouse.com/docs/get-started/sample-datasets/uk-price-paid)
table and six queries. Its first lines are:

```
  today  ORDER BY (postcode1, postcode2, addr1, addr2)  83%  ██████████████████████████▋
  best   ORDER BY (county, town, date)                  27%  ████████▊

  The queries read 3.1× less of the table: 27% on average instead of 83%.
  Of the 6 queries: 5 read less, 1 reads more (q6).
```

The whole report is in [docs/example.md](docs/example.md). Runs on four more public
datasets, each checked against the full table, are in [docs/datasets.md](docs/datasets.md).

## Install

chordin runs the `clickhouse` binary. It looks for it on `PATH`, or where `--clickhouse`
or `CHORDIN_CLICKHOUSE` says. Building chordin takes Rust:

```
cargo install --git https://github.com/thash/chordin
```

## Inputs

| Option | Value |
|---|---|
| `--schema FILE` | The table's `CREATE TABLE` statement. The output of `SHOW CREATE TABLE` works. |
| `--data FILE` | A sample of the table's rows: Parquet, CSV with a header, or another format `clickhouse local` knows by the file name. |
| `--queries FILE` | The `SELECT` statements to measure, separated by semicolons. `-- weight: N` before a statement makes it count N times. |
| `--table-rows N` | The number of rows in the real table, when `--data` is a sample of it. |

`chordin try --help` lists the other options. [docs/inputs.md](docs/inputs.md) shows how
to take a sample that gives usable numbers.

`chordin pull` writes the three files from a running server, which it only reads. The
queries are the `SELECT` statements on the table in `system.query_log`, weighted by how
often they ran:

```
chordin pull db.events -- --host abc123.clickhouse.cloud --secure --login
```

The options after `--` go to `clickhouse client`, and without them it connects to
localhost. [docs/pull.md](docs/pull.md) shows what pull runs on the server.

## How it works

1. chordin measures the current `ORDER BY` and the table with no key (`ORDER BY tuple()`).
2. It tries every column the queries mention as a single-column key.
3. It tries every ordering of two or three of the columns that made a query read less
   in step 2. When that is more than 400 orderings, it grows them from the best shorter
   ones.

For each candidate, chordin creates the table, loads the sample, runs the queries and
takes `read_rows` from the query log. One such round is a *trial*. A candidate's score is
the percentage of the table its queries read, averaged over the queries. The same inputs
give the same scores on every run, because the score does not depend on how busy the
machine is.

When the best candidate leaves one query reading most of the table and another candidate
serves that query well, chordin builds the best candidate once more with a
[projection](https://clickhouse.com/docs/reference/statements/alter/projection) for that
query. If ClickHouse reads the query from the projection, the report prints the statements
and what the queries read with it.

[docs/how-it-works.md](docs/how-it-works.md) has the details.

## Output

In the report, `today` is the `ORDER BY` in your schema file and `best` is the candidate
that ranked first. Every percentage is rows read out of rows in the table. For one query, it
is the `read_rows` that ClickHouse logs for the query, divided by the rows in the table:
at 100% the query scanned the whole table, and at 5% ClickHouse skipped 95% of the rows.
For an ordering, it is the average over the queries, in which `-- weight: N` counts a
query N times. It counts rows, not bytes or time, and a query that goes over the table
twice can exceed 100%.
[docs/how-it-works.md](docs/how-it-works.md#how-it-ranks) has the rules.

The report goes to stdout. `--record FILE` also writes the run as JSON: the inputs, every
trial and the conclusions. `--json` prints that JSON in place of the report.

```
chordin show run.json       # prints the report again, without running anything
jq '.summary.best, .summary.current' run.json
```

The record is the format for scripts and coding agents.
[docs/record.md](docs/record.md) describes its fields.

## Limits

- chordin runs your `CREATE TABLE` statement and your queries in `clickhouse local`, with
  your permissions. SQL can read and write files and open network connections. Read a
  schema or queries file that someone else wrote before you use it.
- The ranking counts rows read. A query that reads the whole table under every `ORDER BY`
  still runs faster or slower as the row order changes, and the ranking does not see it.
  Time your queries on the rebuilt table before you switch.
- The trial tables hold the sample. Sizes on disk are those of the sample, and the full
  table can grow or shrink by a different amount under a new `ORDER BY`. Without
  `--table-rows`, a selective query reads a larger share of the sample than it reads of
  the full table.
- The trial tables keep `PARTITION BY`. They leave out the skip indexes and projections
  your table has, `TTL`, `SAMPLE BY` and a `PRIMARY KEY` that is shorter than the
  `ORDER BY`.
- For engines other than plain `MergeTree`, such as `ReplacingMergeTree`, the key also
  decides which rows are the same row. chordin only reorders the existing key columns
  there.
- The queries run on one thread. On a server with many threads, a query with `LIMIT` that
  stops early reads more rows than chordin reports.
- A query that needs a second table or a dictionary fails locally. chordin leaves it out
  and says so.
- A time written without a zone, like `'2026-01-02 03:00:00'`, is read as UTC, the zone
  ClickHouse Cloud runs in. For a server in another zone, a query that compares a time
  with such a constant can read other rows in the trial than it reads on the server.
- `chordin pull` reads the query log through the cluster named `default`, which ClickHouse
  Cloud and the stock server configuration have. Other cluster names are not supported.

## Misc

chordin is named after a protein that helps lay out the body of an early vertebrate
embryo. An `ORDER BY` lays out a table just as early. The name also holds `ch` for
ClickHouse and `ord` for `ORDER BY`.

chordin has no SQL parser. It asks `clickhouse local` whenever something needs an
understanding of SQL, so the syntax your ClickHouse version accepts is the syntax that
works.

The bars in the report are drawn in eighths of a character, which is why 27% and 28% look
different.
