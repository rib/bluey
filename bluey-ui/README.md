This is a minimal UI that can be used to scan for Bluetooth LE
peripherals and optionally connect to peripherals and browse
associated services, characteristics and descriptors.

![Screenshot of Bluey-UI scanning for devices](docs/images/bluey_ui_scanning.png)
![Screenshot of Bluey-UI showing heart rate monitor](docs/images/bluey_ui_hrm.png)

# Building on Linux and Windows

On Linux, the build needs `pkg-config` and the D-Bus development files.
Scanning requires a Bluetooth adapter and access to BlueZ over the system D-Bus.

Run this from the `bluey-ui` directory.

```
cargo run --features=desktop
```

# Building on Android

Run these commands from `bluey-ui`. The ARM64 build was tested with JDK 21,
Android SDK Platform 36, Build Tools 36.0.0 and NDK r29. Install the NDK
under the SDK so Gradle can find its tools when packaging the native library.

```bash
export ANDROID_HOME="path/to/sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/29.0.14206865"

rustup target add aarch64-linux-android
cargo install cargo-ndk

cargo ndk -t aarch64-linux-android -o app/src/main/jniLibs/ build
./gradlew build
```

The debug APK is at `app/build/outputs/apk/debug/app-debug.apk`.
To install it on a connected ARM64 device running Android 12 or newer,
run `./gradlew installDebug`.

## Emulator test

See [android-test-app](../android-test-app/README.md) to build and run the
scan, Bumble GATT and Companion picker tests on a headless Android emulator.

## Permissions

Use **Select Device** to pick a device through Android's Companion Device
Manager. If prompted, allow connections first. On the tested Android 16
emulator this works without granting scan or location permissions to Bluey-UI.
Cancelling the picker returns to the device list. Select **Connect** next to
the chosen device to browse its services.

For direct scanning, use **Request scan permission**. The app requests
only scan access. Choose **Allow connections** separately to connect to a
device. You can decline either request and continue using other features.
Bluey-UI refreshes the grants when the window regains focus, including
after a visit to Android settings.

Bluey-UI never derives location from
scan results, so it declares `neverForLocation`. Android may filter some BLE
beacons in this mode.

Normal builds log warnings and errors by default. The `android-test` feature
adds diagnostics including Bluetooth addresses and characteristic values.
Keep these test builds and logs separate from production releases.

## Android Java support

Gradle compiles the Java sources under `../bluey/src/java/src/main/java`
directly. Rebuild both the Rust library and the APK after JNI changes.
The old `co.bluey` AAR is incompatible with the current callbacks.
