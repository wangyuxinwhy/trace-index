mod adapters;
mod domain;
mod indexing;
mod ingest;
mod interface;
mod query;
mod shell;
mod storage;

fn main() -> anyhow::Result<()> {
    interface::cli::run()
}
