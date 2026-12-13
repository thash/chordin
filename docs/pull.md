# Pulling the inputs from a server

`chordin pull` fetches the three inputs of `chordin try` from a running server: the table
definition, a sample of the rows, and the `SELECT` statements the table gets, taken from
`system.query_log`.

```
$ chordin pull default.uk_prices_3 -- --host abc123.ap-northeast-1.aws.clickhouse.cloud --secure --login
chordin 0.1.0  ·  pull default.uk_prices_3  ·  ClickHouse 26.8.1.969

  schema.sql      CREATE TABLE statement
  sample.parquet  5,006,016 of 30,033,202 rows, 1 in 6  ·  128.9 MiB
  queries.sql     8 queries, 57 runs in the last 30 days
  in default.uk_prices_3

queries  how often each one ran
  20×  WHERE postcode1 = 'RG1'
  12×  WHERE town = 'BATH'
   8×  WHERE district = 'GREENWICH' AND date >= '2020-01-01'
   6×  WHERE county = 'SURREY' AND date >= '2022-01-01'
   5×  WHERE town = 'READING' AND type = 'flat' AND date >= '2021-01-01'
   4×  WHERE date BETWEEN '2023-10-01' AND '2023-12-31'
   1×  SELECT count() FROM default.uk_prices_3
   1×  WHERE cityHash64(_part, _part_offset) % (SELECT greatest(1, intDiv(count(), 5000000…

next
  chordin try \
      --schema default.uk_prices_3/schema.sql \
      --data default.uk_prices_3/sample.parquet \
      --queries default.uk_prices_3/queries.sql \
      --table-rows 30033202
```

That pull took about 7 seconds. chordin only reads from the server.

## Connecting

Everything after `--` goes to
[`clickhouse client`](https://clickhouse.com/docs/concepts/features/connect-to-clickhouse/native-tools/clickhouse-client)
as it is. chordin does not look at it, and a password never passes through chordin.

| Server | Command |
|---|---|
| localhost | `chordin pull db.events` |
| ClickHouse Cloud, login in the browser | `chordin pull db.events -- --host HOST --secure --login` |
| A password, typed at the prompt | `chordin pull db.events -- --host HOST --secure --user USER --ask-password` |
| A connection saved in the client's config | `chordin pull db.events -- --connection prod` |

chordin runs the client once, so you log in once.

A saved connection needs no prompt, which is what a script wants. It goes into
`~/.clickhouse-client/config.xml`:

```xml
<config>
    <connections_credentials>
        <connection>
            <name>prod</name>
            <hostname>abc123.ap-northeast-1.aws.clickhouse.cloud</hostname>
            <port>9440</port>
            <secure>1</secure>
            <user>chordin_ro</user>
            <password>...</password>
        </connection>
    </connections_credentials>
</config>
```

A user that can pull and do nothing else:

```sql
CREATE USER chordin_ro IDENTIFIED BY '...';
GRANT SELECT ON db.events TO chordin_ro;
GRANT SELECT ON system.query_log TO chordin_ro;
GRANT REMOTE ON *.* TO chordin_ro;  -- to read the query log of every replica
```

## What it writes

| File | Content |
|---|---|
| `schema.sql` | The output of `SHOW CREATE TABLE` |
| `sample.parquet` | About `--sample-rows` rows, taken evenly from the whole table |
| `queries.sql` | One statement per query shape, with its number of runs as `-- weight: N` |
| `table.json` | Rows in the table, the sampling rate, the server's version and time zone. The `chordin try` command that pull prints carries the row count |
| `query_log.jsonl` | The rows `queries.sql` was made from, one per query shape |
| `pull.sql` | The script that ran on the server |

They go to `--out DIR`, or to a directory named after the table. The directory has to be
new or empty: pull overwrites nothing. When the client fails, pull removes what it wrote.

## What it runs

chordin writes one script and gives it to `clickhouse client --queries-file`. After a
check of the engine, each statement ends in `INTO OUTFILE`, so the client writes the
result to a file on your machine. This is `pull.sql` from the run above:

```sql
-- Stops here for a view or a Distributed table: the sample is taken by part.
SELECT throwIf(engine NOT LIKE '%MergeTree', 'chordin: not a MergeTree table') /* chordin pull */
FROM system.tables WHERE database = 'default' AND name = 'uk_prices_3' FORMAT Null;

SHOW CREATE TABLE `default`.`uk_prices_3` /* chordin pull */
INTO OUTFILE '/work/default.uk_prices_3/schema.sql' FORMAT TSVRaw;

SELECT count() AS rows, greatest(1, intDiv(count(), 5000000)) AS every,
    version() AS server_version, timezone() AS server_timezone /* chordin pull */
FROM `default`.`uk_prices_3`
INTO OUTFILE '/work/default.uk_prices_3/table.json' FORMAT JSONEachRow;

-- One row per query shape: statements that differ only in their constants are one shape.
SELECT toString(hash) AS hash, runs, last_run, example_read_rows AS read_rows,
    avg_read_rows AS read_rows_avg, other_tables,
    count() OVER () AS shapes, example AS query /* chordin pull */
FROM
(
    SELECT
        normalized_query_hash AS hash,
        count() AS runs,
        max(event_time) AS last_run,
        arraySort(arrayFilter(t -> t != 'default.uk_prices_3', groupUniqArrayArray(tables))) AS other_tables,
        argMax(query, event_time_microseconds) AS example,
        argMax(read_rows, event_time_microseconds) AS example_read_rows,
        toUInt64(avg(read_rows)) AS avg_read_rows
    FROM clusterAllReplicas(default, system.query_log)
    WHERE event_date >= today() - 30
      AND type = 'QueryFinish' AND query_kind = 'Select' AND is_initial_query
      AND has(tables, 'default.uk_prices_3')
      AND position(query, '/* chordin pull */') = 0
    GROUP BY hash
)
ORDER BY notEmpty(other_tables), runs DESC, last_run DESC, hash
LIMIT 50
INTO OUTFILE '/work/default.uk_prices_3/query_log.jsonl' FORMAT JSONEachRow;

-- A row is taken when the hash of its position in its part falls on a multiple of N,
-- so every row has the same chance and no column has to be picked.
SELECT * /* chordin pull */
FROM `default`.`uk_prices_3`
WHERE cityHash64(_part, _part_offset)
      % (SELECT greatest(1, intDiv(count(), 5000000)) FROM `default`.`uk_prices_3`) = 0
INTO OUTFILE '/work/default.uk_prices_3/sample.parquet' FORMAT Parquet;
```

### The sample

`_part` and `_part_offset` say where a row is stored: in which part, and at which position
in it. Their hash is spread evenly, so `% N = 0` takes one row in N from every part and
every range of the key, whatever the columns hold. N comes from the row count in the same
statement: 30,033,202 rows and `--sample-rows 5000000` give N = 6 and 5,006,016 rows. N is
rounded down, so a table with fewer than twice `--sample-rows` rows is taken whole.

No index covers the position of a row, so the server reads the whole table to pick them.
This is what the statement cost on a ClickHouse Cloud service, from `system.query_log`:

| Rows in the table | Read, uncompressed | Time | CPU time | Memory |
|---|---|---|---|---|
| 30,033,202 | 2.6 GiB | 7 s | 7 s | 1.0 GiB |
| 238,984,011, six narrow columns | 5.6 GiB | 1 s | 9 s | 0.3 GiB |
| 84,227,581, with long strings | 93 GiB | 33 s | 2 min 50 s | 1.9 GiB |
| 20,693,971,809 | 668 GiB | 3 min 15 s | 42 min | 1.3 GiB |

A setting of `clickhouse client` after `--` applies to it, `--max_execution_time 1800`
for example.

### The queries

A row of [`system.query_log`](https://clickhouse.com/docs/reference/system-tables/query_log)
counts when all of these hold:

- It is a `SELECT` that finished, in the last `--days` days.
- Its `tables` column names the table.
- It is the statement a client sent, not a part of it that another replica ran.
- It is not a statement of an earlier pull. Those carry the comment `/* chordin pull */`.

Statements with the same `normalized_query_hash` are one query shape: they differ only in
their constants, like the twenty postcode lookups above. chordin keeps the latest statement
of each shape and the number of runs, and takes the `--max-queries` most frequent shapes.
`clusterAllReplicas` reads the log of every replica. On a service with six replicas, the
log of one replica held a sixth of the statements.

A shape that reads another table as well, in a join for example, cannot run against the
trial tables. It is left out, and listed at the end of `queries.sql`:

```sql
-- weight: 20  (last run 2026-12-12 17:19:14 UTC)
SELECT addr1, addr2, street, price, date FROM default.uk_prices_3 WHERE postcode1 = 'RG1' ORDER BY date DESC LIMIT 20
;

-- weight: 12  (last run 2026-12-12 17:19:16 UTC)
SELECT toYear(date) AS year, round(avg(price)) AS avg_price, count() AS sales FROM default.uk_prices_3 WHERE town = 'BATH' GROUP BY year ORDER BY year
;

-- Left out, because they read other tables as well:
--   1 run, with system.one: SELECT count() FROM shop.events AS e INNER JOIN system.one AS o ON e.id = o.dummy
```

The last two lines are from another table, which had a join in its log.

The two statements with one run in the output above were typed by hand once.
`--min-runs 2` keeps such statements out. `queries.sql` is also a file for you to edit:
delete what is not part of the workload, and change a weight that does not reflect how
much a query matters.

### What the server read

`query_log.jsonl` keeps `read_rows`, the rows the server read for the statement that went
into `queries.sql`, and `read_rows_avg`, the average over all runs of its shape. Next to
the `today` column of `chordin try`, `read_rows` shows how close the trial tables are to
the real one:

| Query | Server, `read_rows` | Share of 30,033,202 rows | `today` in `chordin try` |
|---|---|---|---|
| `WHERE postcode1 = 'RG1'` | 73,731 | 0.25% | 0.22% |
| `WHERE town = 'BATH'` | 73,728 | 0.25% | 0.25% |
| `WHERE district = 'GREENWICH' AND date >= …` | 30,033,199 | 100% | 100% |

The server reads the second query from a projection of the table that is sorted by `town`.
The trial tables have the projections of the table, so `chordin try` reads it from that
projection as well, and names the projection in the query's row.

## Options

| Option | Default | |
|---|---|---|
| `--out DIR` | the table's name | Where the files go |
| `--days N` | 30 | How far back to read the query log |
| `--sample-rows N` | 5000000 | Rows to aim for in the sample |
| `--max-queries N` | 50 | Query shapes to take, the most frequent first |
| `--min-runs N` | 1 | Leave out the shapes that ran fewer than N times |
| `--clickhouse-path PATH` | `clickhouse` | The binary to run as `clickhouse client` |

## Limits

- The query log is read through the cluster named `default`. ClickHouse Cloud has it, and
  so does a server with the stock configuration. A cluster under another name is not
  supported.
- The table has to be in the MergeTree family. Other tables have no `_part_offset`.
- Taking the sample reads the whole table once. See [the sample](#the-sample) for what
  that cost on tables of four sizes.
- `queries.sql` holds real statements with their constants, and `sample.parquet` holds real
  rows. Check both before you share them.
- The query log holds what the server has kept. A statement older than the log's `TTL` is
  gone, and so is one that ran while the query log was off. The server writes the log in
  batches, so the statements of the last seconds before a pull can be missing too.
- `chordin try` reads a time without a zone as UTC. When the server's zone is another one,
  pull says so: a query that compares a time with a constant can then read other rows in
  the trial than on the server.
- The trial tables are built by your local `clickhouse`, which can be a newer version than
  the server. What a query reads can differ between versions.
