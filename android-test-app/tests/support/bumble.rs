use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::time::timeout;

use super::App;

/// Run a single-connection peripheral, then ask it to disconnect the peer
/// before removing its controller from Netsim.
pub async fn with_heart_rate(
    app: &mut App, scenario: impl AsyncFnOnce(&mut App) -> Result<()>,
) -> Result<()> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/heart_rate.py");
    let mut child = Command::new("uv")
        .args(["run", "--python", "3.12"])
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("Starting the Bumble peripheral requires uv on PATH")?;

    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = timeout(Duration::from_secs(60), output.next_line())
        .await
        .context("Bumble startup timed out")??;
    ensure!(
        ready.as_deref() == Some("Advertising Bluey HRM"),
        "Bumble failed to start: {ready:?}"
    );
    let result = scenario(app).await;
    // EOF requests a graceful HCI disconnect even when the scenario failed.
    drop(child.stdin.take());
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .context("Bumble shutdown timed out")??;
    result?;
    ensure!(status.success(), "Bumble exited with {status}");
    Ok(())
}
