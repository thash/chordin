# The record

`chordin try --record run.json` writes the run as JSON next to the report. `--json` prints
the same JSON on stdout instead of the report. The record is for scripts and coding agents:
it has every number the report is made from, and `chordin show run.json` prints the report
again from it.

The conclusions come first, and each trial takes one line. `head`, `grep` and `jq` all work
on the file:

```
jq '.summary.best, .summary.current' run.json
jq '.summary.queries[] | {query, current_share, best_share}' run.json
grep '"order_by": \["date"' run.json
```

`summary` is worked out from `trials`. `chordin show run.json --json` prints the record
with the summary a newer chordin gives for the same trials.

## Top-level fields

| Field | Content |
|---|---|
| `format` | `chordin-record/1` |
| `how_to_read` | What the fields mean, in sentences, for a reader that has only this file |
| `run` | Versions, input paths, options, run time, and how the trials were measured |
| `summary` | The conclusions; everything in it is derived from `trials` |
| `table` | The table as chordin understood it: engine, keys, settings, columns, and the projections every trial table is built with (all but those that keep `_part_offset`). `clauses`, when present, lists what the trial tables leave out and the suggested copy has to deal with: a `PRIMARY KEY` clause, `SAMPLE BY`, a `TTL`, other settings, a Replicated engine, projections that keep `_part_offset` |
| `queries` | The queries that were measured, with label, SQL and weight |
| `trials` | Every ordering (candidate `ORDER BY`) tried, best first, one line each |
| `projection_trial` | The table under the best ordering, built once more with the projections chordin considered. Absent when it considered none |
| `notes` | What chordin left out or adjusted |

## `run`

`sample_rows` is the number of rows in every trial table. `table_rows` is the value of
`--table-rows`, or `null`. `granule_rows` is the `index_granularity` of the trial tables,
which is smaller than the table's own when `--table-rows` says the data file is a sample.

## `summary`

| Field | Content |
|---|---|
| `orderings_tried`, `orderings_ranked` | How many orderings ran, and how many have a rank |
| `best`, `current`, `no_key` | `rank`, `order_by`, `read_share` and `bytes_on_disk` of the best ordering, the table's own, and `ORDER BY tuple()` |
| `reads_less_by` | The current `read_share` divided by the best |
| `queries` | Per query: the rows and the share it reads under the current and the best ordering, the ordering under which it reads least, and the projections of the table it is read from under the best ordering (`best_reads_projections`) |
| `unaffected_queries` | Queries that read about the same under every ordering tried |
| `read_share_of_the_rest` | The same share over the other queries, under the current and the best ordering |
| `slower_in_trials` | Present when a query reads no more rows under the best ordering than under the current one and took at least twice as long, and at least 100 ms longer, in its trial: the query, `current_ms` and `best_ms` |
| `projection_candidates` | Queries the best ordering leaves expensive, the ordering that serves each, the share the query reads with the projection (`read_share_with_projection`), and the statements that add it |
| `read_share_with_projections`, `bytes_on_disk_with_projections` | Share of rows read and size of the table with those projections, measured on `projection_trial` |
| `rebuild_sql` | Statements that build the table again under the best ordering |

A `read_share` is the rows the queries read, divided by the rows in the table and averaged
over the queries. It is a fraction: `0.27` is 27% of the table's rows.

## `trials`

Each trial has `order_by`, `rank`, `read_share`, `bytes_on_disk`, `rows`, `parts` and
`seconds`. `read_rows`, `read_bytes`, `marks` and `duration_ms` are arrays with one entry
per query, in the order of `queries`. `marks` is the number of granules the primary index
selected for the query. `errors` is present when a query failed under that ordering.

`read_from_projections` is present when ClickHouse read a query from a projection under
that ordering. It has one entry per query: the names of the projections, or an empty list
for a query read from the table itself. The projections are those of the table, which every
trial table has, and in `projection_trial` also the ones chordin proposes. A name that is
none of these, such as `_statistics_projection`, is what ClickHouse keeps about the parts
of any table; the report does not print it.

`rank` is the number the report prints. It is `null` for an ordering that reads no less
than a shorter ordering it extends, which the report leaves out.

`"current": true` marks the ordering the table has today.

`projection_trial` has the fields of a trial, and `projections`: the ordering of each
projection in that table. A projection that no query was read from is not in
`summary.projection_candidates`, and a note names the query it was built for. If that
table could not be built, a note says so, there is no `projection_trial`, and
`read_share_with_projections` is put together from separate trials.

## What a record contains

A record holds the text of your queries, the table definition, the input paths as you
typed them, and the first line of any ClickHouse error. It holds no rows of the table.
Check those before you share a record.
