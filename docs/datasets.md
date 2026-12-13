# Runs on public datasets

chordin 0.1.0 was run on five public tables with ClickHouse 26.11. After each run, the
statements from the report were applied to the full table, and the same queries were
measured there on one thread. An ordering is a candidate `ORDER BY`. "Today" is the one
the table has, and "best" is the one chordin ranked first.

| Dataset | Rows in the table | Data file | Queries | Orderings tried | Run time |
|---|---:|---|---:|---:|---:|
| [UK price paid](https://clickhouse.com/docs/get-started/sample-datasets/uk-price-paid) | 31,791,593 | 1 row in 7 | 6 | 161 | 5m33s |
| [NYC taxi](https://clickhouse.com/docs/get-started/sample-datasets/nyc-taxi) | 3,000,317 | all rows | 7 | 11 | 41s |
| [OnTime](https://clickhouse.com/docs/get-started/sample-datasets/ontime) | 204,838,008 | 1 row in 40 | 19 | 95 | 12m08s |
| [Stack Overflow posts](https://clickhouse.com/docs/get-started/sample-datasets/stackoverflow) | 2,387,305 | 1 row in 4 | 7 | 387 | 23m07s |
| [hits](https://github.com/ClickHouse/ClickBench) | 99,997,497 | 1 row in 20 | 43 | 425 | 88m05s |

The table definitions and the data come from the linked pages. So do the queries, except
for UK price paid, which has six queries written for chordin, and Stack Overflow, which has
four more next to the page's own. The Stack Overflow table holds the 15 months of posts
from January 2023. Each sample takes its rows evenly from the whole table.

## Rows read

"Predicted" is what chordin reported from the data file. "Full table" is what the queries
read on the full table.

| Dataset | Today, predicted | Today, full table | Best, predicted | Best, full table |
|---|---:|---:|---:|---:|
| UK price paid | 83% | 83% | 27% | 26% |
| NYC taxi | 86% | 86% | 72% | 72% |
| OnTime | 69% | 69% | 57% | 57% |
| Stack Overflow posts | 66% | 66% | 47% | 48% |
| hits | 66% | 66% | 47% | 47% |

For OnTime, the predicted and the measured share of each of the 19 queries, under both
orderings, are within 0.07 percentage points. For Stack Overflow, the smallest table, they
are within 0.8 points.

One UK price paid query was off by more: 63% predicted, 56% measured. It ends in
`ORDER BY date DESC LIMIT 20`. ClickHouse stops reading such a query early, and where it
stops depends on the order of the rows and on the number of threads. On eight threads the
same query read 73%.

## Sizes on disk

| Dataset | Change in the data file | Change in the full table |
|---|---:|---:|
| UK price paid | +36% | +57% |
| OnTime | +1% | +12.5% |
| Stack Overflow posts | +0.3% | -1.1% |
| hits | -2% | -2.5% |

The current OnTime key keeps the flights of one day and one airline together: about 1,150
consecutive rows in the full table, and 29 in the sample. A sample has shorter runs of equal
values, so it loses less compression when the order changes. chordin's report says this
whenever the data file is a sample.

## Run time

The times are totals over the queries on the full table, on one thread. Each is the median
of three or five runs that alternate between the two tables.

| Dataset | Rows read | Total time, today | Total time, best |
|---|---|---:|---:|
| UK price paid, with the projection | 83% to 17% | 219 ms | 105 ms |
| NYC taxi | 86% to 72% | 278 ms | 284 ms |
| OnTime | 69% to 57% | 15.2 s | 15.0 s |
| Stack Overflow posts | 66% to 48% | 301 ms | 320 ms |
| hits | 66% to 47% | 74.3 s | 62.6 s |

In three of the five runs the total moved by less than 7%, in either direction. The queries
that read fewer rows got faster: the seven of OnTime went from 2.4 s to 0.5 s. The total
stayed where it was because the queries that read the same rows under both orderings take
most of the time, and their time moves with the order of the rows. The eleven such queries
of OnTime took 11.1 s before and 12.3 s after. The ranking counts rows read and does not
see this, so time your queries on the rebuilt table.

## What each run showed

### UK price paid

The current key, `(postcode1, postcode2, addr1, addr2)`, serves one of the six queries. The
best ordering, `(county, town, date)`, serves the other five, and the postcode lookup goes
from 0.05% of the table to 63%. chordin proposed a projection sorted by `postcode1` and
measured 17% with it. The full table with the projection also read 17%, and was 1.9 times
the size of the table without it.

### NYC taxi

The table is partitioned by month, and six of the seven queries read the same number of
rows under every ordering: they have no filter, or a filter that most rows pass. chordin
reports those six apart from the average. The seventh, a filter on the drop-off area, goes
from 100% to 3.8%. Only one column helped any query, so the run stopped after 11 orderings.
Three more queries on the page use a dictionary. They fail in `clickhouse local`, and
chordin left them out with a note.

### OnTime

The table has 109 columns and a six-column key that starts with `Year`, which many of the
queries filter by. chordin found `(Year, DepDel15, DepDelay)`. Of the 19 queries, seven
read less, eleven read the same (seven of them the whole table under every ordering), and
one gets worse (81% to 100%). The full table is 12.5% larger under that ordering and the
queries take about as long in total, so keeping the current key is a reasonable reading of
this report.

### Stack Overflow posts

The key contains an expression, `toDate(CreationDate)`, and the rows hold long text. The
best ordering starts with `Score`. It leaves a lookup by `ParentId` reading the whole table,
so chordin built the table with a projection sorted by `ParentId`. ClickHouse did not use
it: the lookup sorts by `Score`, and ClickHouse 26.11 reads such a query from the table in
key order without considering a projection. chordin dropped the proposal and said so in a
note. The full table agrees: with the projection added there, the lookup still read every
row.

### hits

The table has 105 columns. chordin tried the 25 that the queries mention as single-column
keys, and 13 of them helped some query. That gives 1,872 orderings of two or three columns,
so chordin tried the 156 pairs and extended the best 22 of them to 242 triples. Nineteen
of the 43 queries read the same under every ordering, six of them one row, because
ClickHouse answers them from the counts and sums it keeps for each part. The other 24 go
from 64% to 30%.

The best ordering, `(MobilePhoneModel, CounterID, SearchPhrase)`, leaves two queries reading
the whole table. chordin built it with a projection for each and measured 42.5%. On the
full table both projections were used and the queries read 42.5%, but the table grew from
8.5 GiB to 27.5 GiB, and the two queries had taken 13 ms and 166 ms without them. The
report prints the size with the projections next to the percentage of rows read.
