use anyhow::Result;
use infra_services::e2e_fixture;

#[tokio::main]
async fn main() -> Result<()> {
    e2e_fixture::run().await
}
