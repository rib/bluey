//! End-to-end test of the real Bluey-UI GameActivity and Android BLE backend.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use android_emulator::proto::{ImageFormat, Touch, TouchEvent, image_format::ImgFormat};
use android_emulator::{EmulatorClient, EmulatorConfig};
use anyhow::{Context, Result, ensure};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

const PACKAGE: &str = "co.bluey.blueyui";

async fn build_apk(sdk: &Path, out: &Path) -> Result<PathBuf> {
    let ui = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("bluey-ui");
    let ndk = env::var_os("ANDROID_NDK_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| sdk.join("ndk/29.0.14206865"));
    let status = Command::new(env!("CARGO"))
        .current_dir(&ui)
        .env("ANDROID_NDK_HOME", ndk)
        .args(["ndk", "-t", "x86_64", "--platform", "31", "-o"])
        .arg(out.join("jniLibs"))
        .args(["build", "--lib", "--locked", "--features", "android-test"])
        .status()
        .await
        .context("running cargo ndk")?;
    ensure!(status.success(), "cargo ndk failed: {status}");

    let gradlew = if cfg!(windows) {
        "gradlew.bat"
    } else {
        "gradlew"
    };
    let status = Command::new(ui.join(gradlew))
        .current_dir(&ui)
        // Sharing Gradle's task history lets one build delete the other's APK as stale.
        .arg("--project-cache-dir")
        .arg(out.join("gradle-cache"))
        .arg(format!("-PblueyTestDir={}", out.display()))
        .arg(":app:assembleDebug")
        .status()
        .await
        .context("running Gradle")?;
    ensure!(status.success(), "Gradle failed: {status}");
    let apk = out.join("app/outputs/apk/debug/app-debug.apk");
    ensure!(apk.is_file(), "Missing APK at {}", apk.display());
    Ok(apk)
}

struct Device<'a> {
    adb: PathBuf,
    serial: &'a str,
}

impl Device<'_> {
    async fn adb(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.adb)
            .args(["-s", self.serial])
            .args(args)
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("running {}", self.adb.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        ensure!(
            output.status.success(),
            "adb {args:?} failed: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(stdout.trim().to_owned())
    }

    async fn launch(&self, apk: &Path) -> Result<String> {
        self.adb(&["shell", "input", "keyevent", "KEYCODE_WAKEUP"])
            .await?;
        self.adb(&["shell", "wm", "dismiss-keyguard"]).await?;
        self.adb(&[
            "install",
            "-r",
            "-g",
            apk.to_str().context("invalid APK path")?,
        ])
        .await?;
        let start = self
            .adb(&[
                "shell",
                "am",
                "start",
                "-W",
                "-S",
                "-n",
                &format!("{PACKAGE}/.MainActivity"),
            ])
            .await?;
        ensure!(
            start.contains("Status: ok"),
            "Activity launch failed: {start}"
        );
        let pid = self.adb(&["shell", "pidof", PACKAGE]).await?;
        ensure!(pid.parse::<u32>().is_ok(), "Unexpected app PID: {pid}");

        // egui can draw a focused button before Android removes the splash screen.
        loop {
            let windows = self.adb(&["shell", "dumpsys", "input"]).await?;
            let ready = windows.lines().any(|line| {
                line.contains("co.bluey.blueyui.MainActivity,")
                    && line.contains("inputConfig=0x0, alpha=1,")
            });
            if ready && !windows.contains("Splash Screen") {
                return Ok(pid);
            }
            sleep(Duration::from_millis(200)).await;
        }
    }
}

// The UI changes optimistically. Its next frame and the BLE worker's completion
// can arrive in either order, so check the latest report from each independently.
fn button_position(logs: &str, button: &str, completion: Option<&str>) -> Option<(i32, i32)> {
    let mut latest = None;
    let mut backend = None;
    for marker in logs
        .lines()
        .filter_map(|line| line.split_once("BLUEY_TEST ").map(|(_, m)| m))
    {
        if let Some(position) = marker.strip_prefix("button ") {
            latest = Some(position);
        } else if matches!(marker, "started" | "stopped") {
            backend = Some(marker);
        }
    }
    if backend != completion {
        return None;
    }
    let mut fields = latest?.split_whitespace();
    if fields.next()? != button {
        return None;
    }
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

async fn screenshot(client: &mut EmulatorClient, path: &Path) -> Result<()> {
    let image = client
        .protocol_mut()
        .get_screenshot(ImageFormat {
            format: ImgFormat::Png.into(),
            ..Default::default()
        })
        .await?
        .into_inner();
    fs::write(path, image.image)?;
    Ok(())
}

async fn exercise(
    client: &mut EmulatorClient, device: &Device<'_>, pid: &str, out: &Path,
) -> Result<()> {
    for (button, completion, name) in [
        ("scan", None, "idle"),
        ("stop", Some("started"), "scanning"),
        ("scan", Some("stopped"), "stopped"),
    ] {
        let (x, y) = timeout(Duration::from_secs(15), async {
            loop {
                let logs = device
                    .adb(&[
                        "logcat",
                        "-d",
                        "--pid",
                        pid,
                        "-v",
                        "raw",
                        "bluey-ui:I",
                        "*:S",
                    ])
                    .await?;
                fs::write(out.join("markers.log"), &logs)?;
                if let Some(pos) = button_position(&logs, button, completion) {
                    return Ok::<_, anyhow::Error>(pos);
                }
                sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .with_context(|| format!("Timed out waiting for {name}, see {}", out.display()))??;

        println!("{name}: {button} at ({x}, {y})");
        screenshot(client, &out.join(format!("{name}.png"))).await?;
        if button == "scan" && completion.is_some() {
            break;
        }
        for pressure in [100, 0] {
            client
                .protocol_mut()
                .send_touch(TouchEvent {
                    touches: vec![Touch {
                        x,
                        y,
                        identifier: 1,
                        pressure,
                        ..Default::default()
                    }],
                    display: 0,
                })
                .await?;
            sleep(Duration::from_millis(80)).await;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Android SDK, NDK and an x86_64 emulator"]
async fn scan_and_stop() -> Result<()> {
    tracing_subscriber::fmt().with_ansi(false).try_init().ok();
    let sdk = PathBuf::from(env::var_os("ANDROID_HOME").context("Set ANDROID_HOME")?);
    let avd = env::var("ANDROID_TEST_AVD").unwrap_or_else(|_| "test".to_owned());
    let available = android_emulator::list_avds().await?;
    ensure!(
        available.contains(&avd),
        "AVD {avd:?} not found. Set ANDROID_TEST_AVD to one of {available:?}"
    );
    let out = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("target/android-test-app");
    fs::create_dir_all(&out)?;
    let apk = build_apk(&sdk, &out).await?;
    let instance = EmulatorConfig::new(avd)
        .with_read_only(true)
        .with_window(false)
        .with_snapshot_load(false)
        .with_snapshot_save(false)
        .with_boot_animation(false)
        .with_extra_args(vec![
            "-no-snapshot-save".into(),
            "-gpu".into(),
            "swiftshader".into(),
            "-no-audio".into(),
        ])
        .spawn()
        .await?;

    let result = async {
        let mut client = instance
            .connect(Some(Duration::from_secs(50)), true)
            .await?;
        client
            .wait_until_booted(Duration::from_secs(150), None)
            .await?;
        let device = Device {
            adb: sdk
                .join("platform-tools")
                .join(format!("adb{}", env::consts::EXE_SUFFIX)),
            serial: instance.serial(),
        };
        let pid = timeout(Duration::from_secs(60), device.launch(&apk))
            .await
            .context(
                "Timed out installing the APK or waiting for MainActivity to accept input",
            )??;
        exercise(&mut client, &device, &pid, &out).await
    }
    .await;
    let cleanup = instance.kill().await;
    result?;
    cleanup?;
    Ok(())
}

#[test]
fn waits_for_both_ui_and_backend_in_either_order() {
    let initial = "BLUEY_TEST button scan 25 67\n";
    let ui = "BLUEY_TEST button stop 53 67\n";
    let backend = "BLUEY_TEST started\n";
    assert_eq!(button_position(initial, "scan", None), Some((25, 67)));
    for partial in [ui, backend] {
        assert_eq!(button_position(partial, "stop", Some("started")), None);
    }
    for logs in [
        format!("{initial}{ui}{backend}"),
        format!("{initial}{backend}{ui}"),
    ] {
        assert_eq!(
            button_position(&logs, "stop", Some("started")),
            Some((53, 67))
        );
        assert_eq!(button_position(&logs, "scan", Some("started")), None);
    }
}
