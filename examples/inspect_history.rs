#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os().nth(1).ok_or_else(|| {
        anyhow::anyhow!("usage: inspect_history OUTPUT.sqlite < synthetic.jsonproto")
    })?;
    gurk::inspect_fixture(std::path::Path::new(&path)).await
}
