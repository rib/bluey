//! End-to-end tests of the real Bluey-UI GameActivity and Android BLE backend.
mod support;

use anyhow::Result;
use support::{App, Permissions, bumble::with_heart_rate, run};

#[tokio::test]
#[ignore = "requires Android SDK, NDK and an x86_64 emulator"]
async fn scan_and_stop() -> Result<()> {
    run("scan_and_stop", Permissions::All, async |app| {
        app.control("scan").await?;
        app.screenshot("idle").await?;
        app.first_tap("scan").await?;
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
    run("bumble_gatt", Permissions::All, async |app| {
        app.first_tap("scan").await?;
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

#[tokio::test]
#[ignore = "requires Android Companion Device Manager, Netsim and uv"]
async fn bumble_companion() -> Result<()> {
    run("bumble_companion", Permissions::Fresh, async |app| {
        app.verify_grants(false, false).await?;
        app.first_tap("request-connect").await?;
        app.permission_dialog(true).await?;
        app.event("result BluetoothConnect Granted cancelled=false")
            .await?;
        app.control("select").await?;
        app.control("request-scan").await?;
        app.screenshot("connect-only").await?;
        with_heart_rate(app, async |app| {
            // Decline once, then reuse the same session and picker.
            app.tap("select").await?;
            app.event("selection-requested").await?;
            app.choose_companion(None).await?;
            app.event("selection-cancelled").await?;
            app.control("select").await?;
            app.screenshot("cancelled").await?;

            app.tap("select").await?;
            app.occurrences("selection-requested", 2).await?;
            app.choose_companion(Some("Bluey HRM")).await?;
            app.event(&format!("selected {ADDRESS}")).await?;
            app.control(&format!("connect:{ADDRESS}")).await?;
            app.screenshot("selected").await?;
            connect(app).await?;
            read_battery(app, 1).await?;
            app.screenshot("battery").await
        })
        .await?;
        app.link(&format!("disconnected {ADDRESS} None")).await?;
        app.verify_companion().await
    })
    .await
}

#[tokio::test]
#[ignore = "requires Android permission controller, Netsim and uv"]
async fn bumble_scan_without_location() -> Result<()> {
    run(
        "bumble_scan_without_location",
        Permissions::Fresh,
        async |app| {
            app.verify_grants(false, false).await?;
            app.first_tap("request-scan").await?;
            app.permission_dialog(false).await?;
            app.event(
                "result BluetoothScan NotGranted { should_show_rationale: true } cancelled=false",
            )
            .await?;
            app.verify_grants(false, false).await?;
            app.screenshot("scan-denied").await?;
            app.tap("request-scan").await?;
            app.permission_dialog(true).await?;
            app.event("result BluetoothScan Granted cancelled=false")
                .await?;
            app.verify_grants(true, false).await?;
            with_heart_rate(app, async |app| {
                app.tap("scan").await?;
                app.event("started").await?;
                app.event(&format!("found {ADDRESS}")).await?;
                app.screenshot("found").await?;
                app.tap("stop").await?;
                app.event("stopped").await
            })
            .await?;
            app.verify_grants(true, false).await
        },
    )
    .await
}

#[tokio::test]
#[ignore = "requires Android permission controller"]
async fn permissions_connect_denied() -> Result<()> {
    run("permissions_connect_denied", Permissions::Fresh, async |app| {
        app.first_tap("request-connect").await?;
        app.permission_dialog(false).await?;
        app.event("result BluetoothConnect NotGranted { should_show_rationale: true } cancelled=false").await?;
        app.screenshot("rationale").await?;
        app.tap("request-connect").await?;
        app.permission_dialog(false).await?;
        app.event("result BluetoothConnect NotGranted { should_show_rationale: false } cancelled=false").await?;
        app.control("request-scan").await?;
        app.screenshot("settings").await?;
        app.verify_grants(false, false).await
    }).await
}

#[tokio::test]
#[ignore = "requires Android SDK and an x86_64 emulator"]
async fn permissions_revoked() -> Result<()> {
    run("permissions_revoked", Permissions::All, async |app| {
        app.control("scan").await?;
        app.verify_grants(true, true).await?;
        app.revoke_scan().await?;
        app.event("grant BluetoothScan false").await?;
        app.control("request-scan").await?;
        app.control("select").await?;
        app.screenshot("revoked").await?;
        app.verify_grants(false, true).await?;
        app.grant_scan_in_background().await?;
        app.event("grant BluetoothScan true").await?;
        app.control("scan").await?;
        app.verify_grants(true, true).await
    })
    .await
}
