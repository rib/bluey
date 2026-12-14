//! Android owns the chooser, so its controls are outside the egui layout.
use super::{App, PACKAGE, Position, Snapshot};
use anyhow::{Context, Result, ensure};
use std::{fs, time::Duration};
use tokio::time::{sleep, timeout};

const CHOOSER: &str = "com.android.companiondevicemanager";

const DECLINE: &str = "com.android.companiondevicemanager:id/negative_multiple_devices_layout";

fn chooser_target(xml: &str, name: Option<&str>) -> Result<Option<Position>> {
    let doc = roxmltree::Document::parse(xml)?;
    let mut targets = doc.descendants().filter(|node| {
        node.attribute("package") == Some(CHOOSER)
            && node.attribute("enabled") == Some("true")
            && match name {
                Some(name) => node.attribute("text") == Some(name),
                None => node.attribute("resource-id") == Some(DECLINE),
            }
    });
    let Some(node) = targets.next() else {
        return Ok(None);
    };
    ensure!(
        targets.next().is_none(),
        "Ambiguous chooser target {name:?}"
    );
    let bounds = node.attribute("bounds").context("missing chooser bounds")?;
    let parse = |point: &str| -> Result<Position> {
        let (x, y) = point
            .split_once(',')
            .context("invalid chooser coordinates")?;
        Ok((x.parse()?, y.parse()?))
    };
    let (start, end) = bounds
        .trim_matches(['[', ']'])
        .split_once("][")
        .context("invalid chooser bounds")?;
    let ((x1, y1), (x2, y2)) = (parse(start)?, parse(end)?);
    Ok((x2 > x1 && y2 > y1).then_some(((x1 + x2) / 2, (y1 + y2) / 2)))
}

impl App {
    pub async fn choose_companion(&mut self, name: Option<&str>) -> Result<()> {
        let pos = timeout(Duration::from_secs(25), async {
            let path = "/data/local/tmp/bluey-chooser.xml";
            loop {
                let dump = self
                    .device
                    .adb(&["shell", "uiautomator", "dump", path])
                    .await?;
                if dump.contains("dumped to") {
                    let xml = self.device.adb(&["exec-out", "cat", path]).await?;
                    fs::write(self.out.join("chooser.xml"), &xml)?;
                    if let Some(pos) = chooser_target(&xml, name)? {
                        return Ok::<_, anyhow::Error>(pos);
                    }
                }
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .with_context(|| format!("Timed out waiting for Companion picker target {name:?}"))??;
        self.screenshot(if name.is_some() { "chooser" } else { "decline" })
            .await?;
        self.touch(name.unwrap_or("decline"), pos).await?;
        timeout(Duration::from_secs(12), self.device.wait_for_input())
            .await
            .context("Companion picker did not return to Bluey-UI")?
    }

    pub async fn verify_companion(&self) -> Result<()> {
        let package = self
            .device
            .adb(&["shell", "dumpsys", "package", PACKAGE])
            .await?;
        let grants = package
            .lines()
            .filter(|l| l.contains("android.permission.") && l.contains("granted=true"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(self.out.join("grants.log"), &grants)?;
        ensure!(
            grants.contains("android.permission.BLUETOOTH_CONNECT:"),
            "Missing connect permission"
        );
        for permission in [
            "BLUETOOTH_SCAN",
            "ACCESS_FINE_LOCATION",
            "ACCESS_COARSE_LOCATION",
        ] {
            ensure!(
                !grants.contains(&format!("android.permission.{permission}:")),
                "Unexpected grant: {permission}"
            );
        }
        let logs = fs::read_to_string(self.out.join("markers.log"))?;
        let state = Snapshot::parse(&logs)?;
        let outcomes: Vec<_> = state
            .events
            .iter()
            .copied()
            .filter(|event| event.starts_with("selection-") || event.starts_with("selected "))
            .collect();
        ensure!(
            matches!(outcomes.as_slice(), ["selection-requested", "selection-cancelled", "selection-requested", selected] if selected.starts_with("selected ")),
            "Unexpected selection sequence: {outcomes:?}"
        );
        ensure!(state.occurrences("started") == 0, "Bluey started scanning");
        ensure!(
            !state.events.iter().any(|e| e.starts_with("warning ")),
            "Unexpected UI warning"
        );
        Ok(())
    }
}

#[test]
fn only_taps_enabled_controls_owned_by_the_system_picker() {
    let xml = r#"<hierarchy>
        <node text="Bluey HRM" package="co.bluey.blueyui" enabled="true" bounds="[10,10][20,20]"/>
        <node text="Bluey HRM" package="com.android.companiondevicemanager" enabled="false" bounds="[10,10][20,20]"/>
        <node text="Bluey HRM" package="com.android.companiondevicemanager" enabled="true" bounds="[60,261][308,286]"/>
        <node resource-id="com.android.companiondevicemanager:id/negative_multiple_devices_layout" package="com.android.companiondevicemanager" enabled="true" bounds="[204,465][304,513]"/>
    </hierarchy>"#;
    assert_eq!(
        chooser_target(xml, Some("Bluey HRM")).unwrap(),
        Some((184, 273))
    );
    assert_eq!(chooser_target(xml, None).unwrap(), Some((254, 489)));
    assert_eq!(chooser_target(xml, Some("Unknown")).unwrap(), None);
}
