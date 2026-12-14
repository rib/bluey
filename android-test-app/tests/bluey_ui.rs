//! End-to-end tests of the real Bluey-UI GameActivity and Android BLE backend.
mod support;

use anyhow::Result;
use support::{App, bumble::with_heart_rate, run};

#[tokio::test]
#[ignore = "requires Android SDK, NDK and an x86_64 emulator"]
async fn scan_and_stop() -> Result<()> {
    run("scan_and_stop", async |app| {
        app.control("scan").await?;
        app.screenshot("idle").await?;
        app.tap("scan").await?;
        // The UI changes optimistically. Wait for both worker and UI.
        app.event("started").await?;
        app.control("stop").await?;
        app.screenshot("scanning").await?;
        app.tap("stop").await?;
        app.event("stopped").await?;
        app.control("scan").await?;
        app.screenshot("stopped").await
    })
    .await
}

const ADDRESS: &str = "F0:12:34:56:78:9A";
const BATTERY: &str = "0000180f-0000-1000-8000-00805f9b34fb";
const BATTERY_LEVEL: &str = "00002a19-0000-1000-8000-00805f9b34fb";
const HEART_RATE: &str = "0000180d-0000-1000-8000-00805f9b34fb";
const MEASUREMENT: &str = "00002a37-0000-1000-8000-00805f9b34fb";

async fn connect(app: &mut App) -> Result<()> {
    app.tap(&format!("connect:{ADDRESS}")).await?;
    app.link(&format!("connected {ADDRESS}")).await
}

async fn read_battery(app: &mut App, read_number: usize) -> Result<()> {
    app.select("services", &format!("service:{BATTERY}"))
        .await?;
    app.select(
        "characteristics",
        &format!("characteristic:{BATTERY_LEVEL}"),
    )
    .await?;
    app.tap("read").await?;
    app.occurrences(&format!("read {BATTERY_LEVEL} [87]"), read_number)
        .await
}

#[tokio::test]
#[ignore = "requires Android SDK, NDK, x86_64 emulator with Netsim and uv"]
async fn bumble_gatt() -> Result<()> {
    run("bumble_gatt", async |app| {
        app.tap("scan").await?;
        app.event("started").await?;
        with_heart_rate(app, async |app| {
            app.control(&format!("connect:{ADDRESS}")).await?;
            app.screenshot("discovered").await?;
            connect(app).await?;
            app.select("services", &format!("service:{HEART_RATE}"))
                .await?;
            app.select("characteristics", &format!("characteristic:{MEASUREMENT}"))
                .await?;
            app.tap("subscribe").await?;
            app.occurrences(&format!("notify {MEASUREMENT} [0, 72]"), 2)
                .await?;
            app.screenshot("heart-rate").await?;
            app.tap("unsubscribe").await?;

            // A read after the subscription descriptor writes checks that
            // neither callback left the Android GATT queue blocked.
            app.tap("peripheral").await?;
            read_battery(app, 1).await?;
            app.screenshot("battery").await
        })
        .await?;

        app.link(&format!("disconnected {ADDRESS} None")).await?;
        app.control("scan").await?;
        app.screenshot("disconnected").await?;

        // Reconnect to the cached peripheral and discover fresh GATT handles.
        with_heart_rate(app, async |app| {
            connect(app).await?;
            read_battery(app, 2).await?;
            app.screenshot("reconnected").await
        })
        .await?;
        app.link(&format!("disconnected {ADDRESS} None")).await?;
        app.control("scan").await?;
        Ok(())
    })
    .await
}
