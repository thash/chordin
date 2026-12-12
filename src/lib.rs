//! chordin tries ORDER BY candidates for a ClickHouse table on a local copy of its rows
//! and ranks them by how much of the table a real workload has to read.

pub mod local;
pub mod pull;
pub mod record;
pub mod report;
pub mod run;
pub mod schema;
pub mod search;
pub mod sql;
pub mod text;
pub mod trial;
pub mod workload;
