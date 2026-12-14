//! Use UI Automator to locate controls in Android system dialogs.
use super::{App, PACKAGE, Position, Snapshot};
use anyhow::{Context, Result, ensure};
use std::{fs, time::Duration};
use tokio::time::{sleep, timeout};

const CHOOSER: &str = "com.android.companiondevicemanager";

const DECLINE: &str = "com.android.companiondevicemanager:id/negative_multiple_devices_layout";

fn system_target(xml: &str, matches: impl Fn(roxmltree::Node) -> bool) -> Result<Option<Position>> {
    let doc = roxmltree::Document::parse(xml)?;
    let mut targets = doc
        .descendants()
        .filter(|node| node.attribute("enabled") == Some("true") && matches(*node));
    let Some(node) = targets.next() else {
        return Ok(None);
    };
    ensure!(targets.next().is_none(), "Ambiguous system dialog target");
    let bounds = node
        .attribute("bounds")
        .context("missing system dialog bounds")?;
    let parse = |point: &str| -> Result<Position> {
        let (x, y) = point
            .split_once(',')
            .context("invalid system dialog coordinates")?;
        Ok((x.parse()?, y.parse()?))
    };
    let (start, end) = bounds
        .trim_matches(['[', ']'])
        .split_once("][")
        .context("invalid system dialog bounds")?;
    let ((x1, y1), (x2, y2)) = (parse(start)?, parse(end)?);
    Ok((x2 > x1 && y2 > y1).then_some(((x1 + x2) / 2, (y1 + y2) / 2)))
}

fn chooser_target(xml: &str, name: Option<&str>) -> Result<Option<Position>> {
    system_target(xml, |node| {
        node.attribute("package") == Some(CHOOSER)
            && match name {
                Some(name) => node.attribute("text") == Some(name),
                None => node.attribute("resource-id") == Some(DECLINE),
            }
    })
}

fn permission_target(xml: &str, allow: bool) -> Result<Option<Position>> {
    let ids: &[&str] = if allow {
        &["permission_allow_button"]
    } else {
        // Android 16 changes the resource ID after the first refusal.
        &[
            "permission_deny_button",
            "permission_deny_and_dont_ask_again_button",
        ]
    };
    system_target(xml, |node| {
        matches!(
            node.attribute("package"),
            Some("com.android.permissioncontroller" | "com.google.android.permissioncontroller")
        ) && node
            .attribute("resource-id")
            .and_then(|resource| resource.split_once(":id/"))
            .is_some_and(|(_, button)| ids.contains(&button))
    })
}

impl App {
    pub async fn choose_companion(&mut self, name: Option<&str>) -> Result<()> {
        self.tap_system(if name.is_some() { "chooser" } else { "decline" }, |xml| {
            chooser_target(xml, name)
        })
        .await
    }

    pub async fn permission_dialog(&mut self, allow: bool) -> Result<()> {
        self.tap_system(if allow { "allow" } else { "deny" }, |xml| {
            permission_target(xml, allow)
        })
        .await
    }

    async fn tap_system(
        &mut self, name: &str, target: impl Fn(&str) -> Result<Option<Position>>,
    ) -> Result<()> {
        let pos = timeout(Duration::from_secs(25), async {
            let path = "/data/local/tmp/bluey-dialog.xml";
            loop {
                let dump = self
                    .device
                    .adb(&["shell", "uiautomator", "dump", path])
                    .await?;
                if dump.contains("dumped to") {
                    let xml = self.device.adb(&["exec-out", "cat", path]).await?;
                    fs::write(self.out.join(format!("{name}.xml")), &xml)?;
                    if let Some(pos) = target(&xml)? {
                        return Ok::<_, anyhow::Error>(pos);
                    }
                }
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .with_context(|| format!("Timed out waiting for Android dialog {name}"))??;
        self.screenshot(name).await?;
        self.touch(name, pos).await?;
        timeout(Duration::from_secs(12), self.device.wait_for_input())
            .await
            .context("Android dialog did not return to Bluey-UI")?
    }

    pub async fn verify_grants(&self, scan: bool, connect: bool) -> Result<()> {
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
        for (permission, expected) in [
            ("BLUETOOTH_SCAN", scan),
            ("BLUETOOTH_CONNECT", connect),
            ("ACCESS_FINE_LOCATION", false),
            ("ACCESS_COARSE_LOCATION", false),
        ] {
            ensure!(
                grants.contains(&format!("android.permission.{permission}:")) == expected,
                "Expected {permission} granted={expected}, got {grants}"
            );
        }
        Ok(())
    }

    pub async fn verify_companion(&self) -> Result<()> {
        self.verify_grants(false, true).await?;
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
        <node text="Bluey HRM" package="io.github.bluey_project.blueyui" enabled="true" bounds="[10,10][20,20]"/>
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

#[test]
fn permission_buttons_must_belong_to_android() {
    let xml = r#"<hierarchy>
        <node package="io.github.bluey_project.blueyui" enabled="true" resource-id="x:id/permission_allow_button" bounds="[0,0][40,40]"/>
        <node package="com.google.android.permissioncontroller" enabled="true" resource-id="com.android.permissioncontroller:id/permission_allow_button" bounds="[20,60][80,80]"/>
        <node package="com.android.permissioncontroller" enabled="true" resource-id="com.android.permissioncontroller:id/permission_deny_button" bounds="[20,100][80,120]"/>
    </hierarchy>"#;
    assert_eq!(permission_target(xml, true).unwrap(), Some((50, 70)));
    assert_eq!(permission_target(xml, false).unwrap(), Some((50, 110)));
    let repeat = xml.replace(
        "permission_deny_button",
        "permission_deny_and_dont_ask_again_button",
    );
    assert_eq!(permission_target(&repeat, false).unwrap(), Some((50, 110)));
}
