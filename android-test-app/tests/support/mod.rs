pub mod bumble;
mod system_ui;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use android_emulator::proto::{ImageFormat, Touch, TouchEvent, image_format::ImgFormat};
use android_emulator::{EmulatorClient, EmulatorConfig};
use anyhow::{Context, Result, ensure};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

const PACKAGE: &str = "io.github.bluey_project.blueyui";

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

#[derive(Clone, Copy)]
pub enum Permissions {
    All,
    Fresh,
}

struct Device {
    adb: PathBuf,
    serial: String,
}

impl Device {
    async fn adb(&self, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.adb)
            .args(["-s", &self.serial])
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

    async fn launch(&self, apk: &Path, permissions: Permissions) -> Result<String> {
        self.adb(&["shell", "input", "keyevent", "KEYCODE_WAKEUP"])
            .await?;
        self.adb(&["shell", "wm", "dismiss-keyguard"]).await?;
        let apk = apk.to_str().context("invalid APK path")?;
        match permissions {
            Permissions::All => {
                self.adb(&["install", "-r", "-g", apk]).await?;
            }
            Permissions::Fresh => {
                // Only the disposable emulator created for this test is addressed.
                if self
                    .adb(&["shell", "pm", "list", "packages", PACKAGE])
                    .await?
                    .lines()
                    .any(|line| line == format!("package:{PACKAGE}"))
                {
                    self.adb(&["uninstall", PACKAGE]).await?;
                }
                self.adb(&["install", apk]).await?;
                // Boot completion can precede the first usable system window.
                // Let UI Automator wait for an idle window before starting the
                // activity that will immediately request a system dialog.
                loop {
                    let dump = self
                        .adb(&[
                            "shell",
                            "uiautomator",
                            "dump",
                            "/data/local/tmp/bluey-startup.xml",
                        ])
                        .await?;
                    if dump.contains("dumped to") {
                        break;
                    }
                    sleep(Duration::from_millis(250)).await;
                }
            }
        }
        self.start_activity().await
    }

    async fn start_activity(&self) -> Result<String> {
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

        self.wait_for_input().await?;
        Ok(pid)
    }

    async fn wait_for_input(&self) -> Result<()> {
        // The app can gain focus while Android is still animating away the
        // splash screen. Require a stable input target across the transition.
        let activity = format!("{PACKAGE}.MainActivity,");
        let mut was_ready = false;
        loop {
            let windows = self.adb(&["shell", "dumpsys", "input"]).await?;
            let ready = windows
                .lines()
                .any(|line| line.contains(&activity) && line.contains("inputConfig=0x0, alpha=1,"))
                && !windows.contains("Splash Screen");
            if ready && was_ready {
                return Ok(());
            }
            was_ready = ready;
            sleep(Duration::from_millis(400)).await;
        }
    }
}

// Tests share the same AVD, Gradle output and Netsim radio.
static EMULATOR: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn run(
    name: &str, permissions: Permissions, scenario: impl AsyncFnOnce(&mut App) -> Result<()>,
) -> Result<()> {
    let _guard = EMULATOR.lock().await;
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
            "-netsim-args".into(),
            "--no-test-beacons".into(),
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
            serial: instance.serial().to_owned(),
        };
        let pid = timeout(Duration::from_secs(60), device.launch(&apk, permissions))
            .await
            .context(
                "Timed out installing the APK or waiting for MainActivity to accept input",
            )??;
        let mut app = App {
            client,
            device,
            pid,
            out: out.join(name),
        };
        fs::create_dir_all(&app.out)?;
        let result = timeout(Duration::from_secs(150), scenario(&mut app))
            .await
            .context("Android test timed out")?;
        if result.is_err() {
            let _ = timeout(Duration::from_secs(5), app.screenshot("failure")).await;
        }
        result
    }
    .await;
    let cleanup = instance.kill().await;
    result?;
    cleanup?;
    Ok(())
}

type Position = (i32, i32);

#[derive(Default)]
struct Snapshot<'a> {
    controls: std::collections::BTreeMap<String, Position>,
    events: Vec<&'a str>,
}

impl<'a> Snapshot<'a> {
    fn parse(logs: &'a str) -> Result<Self> {
        let mut snapshot = Self::default();
        for marker in logs
            .lines()
            .filter_map(|line| line.split_once("BLUEY_TEST ").map(|(_, m)| m))
        {
            if let Some(layout) = marker.strip_prefix("controls ") {
                snapshot.controls = serde_json::from_str(layout).context("invalid egui layout")?;
            } else {
                snapshot.events.push(marker);
            }
        }
        Ok(snapshot)
    }

    fn last_link(&self) -> Option<&str> {
        self.events
            .iter()
            .rev()
            .copied()
            .find(|e| e.starts_with("connected ") || e.starts_with("disconnected "))
    }

    fn occurrences(&self, marker: &str) -> usize {
        self.events.iter().filter(|&&e| e == marker).count()
    }
}

pub struct App {
    client: EmulatorClient,
    device: Device,
    pid: String,
    out: PathBuf,
}

impl App {
    async fn wait_for<T>(
        &self, description: &str, check: impl Fn(&Snapshot) -> Option<T>,
    ) -> Result<T> {
        timeout(Duration::from_secs(12), async {
            loop {
                let logs = self
                    .device
                    .adb(&[
                        "logcat",
                        "-d",
                        "--pid",
                        &self.pid,
                        "-v",
                        "raw",
                        "bluey-ui:I",
                        "*:S",
                    ])
                    .await?;
                fs::write(self.out.join("markers.log"), &logs)?;
                let snapshot = Snapshot::parse(&logs)?;
                if let Some(value) = check(&snapshot) {
                    return Ok(value);
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .with_context(|| {
            format!(
                "Timed out waiting for {description}, see {}",
                self.out.display()
            )
        })?
    }

    pub async fn revoke_scan(&mut self) -> Result<()> {
        self.device
            .adb(&[
                "shell",
                "pm",
                "revoke",
                PACKAGE,
                "android.permission.BLUETOOTH_SCAN",
            ])
            .await?;
        // Android may kill the process on revocation. Verify startup from
        // actual grants and discard any events from the previous process.
        self.pid = self.device.start_activity().await?;
        Ok(())
    }

    pub async fn grant_scan_in_background(&self) -> Result<()> {
        self.device
            .adb(&["shell", "input", "keyevent", "KEYCODE_HOME"])
            .await?;
        self.device
            .adb(&[
                "shell",
                "pm",
                "grant",
                PACKAGE,
                "android.permission.BLUETOOTH_SCAN",
            ])
            .await?;
        self.device
            .adb(&[
                "shell",
                "am",
                "start",
                "-W",
                "-n",
                &format!("{PACKAGE}/.MainActivity"),
            ])
            .await?;
        let pid = self.device.adb(&["shell", "pidof", PACKAGE]).await?;
        ensure!(
            pid == self.pid,
            "Expected to resume the original app process"
        );
        Ok(())
    }

    pub async fn event(&self, expected: &str) -> Result<()> {
        self.occurrences(expected, 1).await
    }

    pub async fn occurrences(&self, expected: &str, count: usize) -> Result<()> {
        self.wait_for(&format!("{count} × {expected}"), |s| {
            (s.occurrences(expected) >= count).then_some(())
        })
        .await
    }

    // Check the last link event so a previous connection cannot satisfy a reconnect.
    pub async fn link(&self, expected: &str) -> Result<()> {
        let (kind, _) = expected.split_once(' ').context("missing link address")?;
        let actual = self
            .wait_for(expected, |s| {
                let last = s.last_link()?;
                last.starts_with(kind).then(|| last.to_owned())
            })
            .await?;
        ensure!(actual == expected, "Expected {expected}, got {actual}");
        Ok(())
    }

    pub async fn control(&self, name: &str) -> Result<Position> {
        self.wait_for(name, |s| s.controls.get(name).copied()).await
    }

    // Android can consume the first tap during its launch transition even
    // after granting focus. Never repeat a touch that reached the app.
    pub async fn first_tap(&mut self, name: &str) -> Result<()> {
        let pos = self.control(name).await?;
        self.touch(name, pos).await?;
        let sent = tokio::time::Instant::now();
        let retry = self
            .wait_for("initial touch", |s| {
                if s.events.contains(&"touch") || s.controls.get(name) != Some(&pos) {
                    Some(false)
                } else if sent.elapsed() >= Duration::from_secs(2) {
                    Some(true)
                } else {
                    None
                }
            })
            .await?;
        if retry {
            println!("Android did not deliver the launch tap. Retrying {name}.");
            self.touch(name, pos).await?;
        }
        self.event("touch").await
    }

    pub async fn tap(&mut self, name: &str) -> Result<()> {
        let pos = self.control(name).await?;
        self.touch(name, pos).await
    }

    // egui remembers which sections are expanded across page changes.
    pub async fn select(&mut self, section: &str, row: &str) -> Result<()> {
        let header = self
            .wait_for(row, |s| {
                if s.controls.contains_key(row) {
                    Some(None)
                } else {
                    s.controls.get(section).copied().map(Some)
                }
            })
            .await?;
        if let Some(pos) = header {
            self.touch(section, pos).await?;
        }
        self.tap(row).await
    }

    async fn touch(&mut self, name: &str, (x, y): Position) -> Result<()> {
        println!("Tap {name} at ({x}, {y})");
        for pressure in [100, 0] {
            self.client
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
        Ok(())
    }

    pub async fn screenshot(&mut self, name: &str) -> Result<()> {
        let image = self
            .client
            .protocol_mut()
            .get_screenshot(ImageFormat {
                format: ImgFormat::Png.into(),
                ..Default::default()
            })
            .await?
            .into_inner();
        fs::write(self.out.join(format!("{name}.png")), image.image)?;
        Ok(())
    }
}

#[test]
fn accepts_either_order_and_forgets_hidden_controls() {
    let scan = "BLUEY_TEST controls {\"scan\":[25,67]}\n";
    let stop = "BLUEY_TEST controls {\"stop\":[53,67]}\n";
    let started = "BLUEY_TEST started\n";
    for log in [
        format!("{scan}{stop}{started}"),
        format!("{scan}{started}{stop}"),
    ] {
        let state = Snapshot::parse(&log).unwrap();
        assert_eq!(state.controls.get("stop"), Some(&(53, 67)));
        assert!(!state.controls.contains_key("scan"));
        assert_eq!(state.occurrences("started"), 1);
    }
}

#[test]
fn old_events_do_not_confirm_a_reconnect_or_second_read() {
    let log = "BLUEY_TEST connected A\nBLUEY_TEST read B [87]\nBLUEY_TEST disconnected A None";
    let state = Snapshot::parse(log).unwrap();
    assert_eq!(state.last_link(), Some("disconnected A None"));
    assert_eq!(state.occurrences("read B [87]"), 1);
    let log = format!("{log}\nBLUEY_TEST connected A\nBLUEY_TEST read B [87]");
    let state = Snapshot::parse(&log).unwrap();
    assert_eq!(state.last_link(), Some("connected A"));
    assert_eq!(state.occurrences("read B [87]"), 2);
}
