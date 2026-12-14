# Bluey-UI Android emulator test

Run the scan and stop test from the repository root.

```sh
export ANDROID_HOME="$HOME/Android/Sdk"
export ANDROID_TEST_AVD=test
cargo test -p android-test-app -- --ignored --nocapture
```

The test is opt-in. It uses an existing x86_64 AVD named `test` by default.
Use `"$ANDROID_HOME/emulator/emulator" -list-avds` to find another name.
Choose an image with Bluetooth LE enabled and no lock screen PIN. The test
was verified with the Android 36.1 Google Play x86_64 image on Linux with KVM.

Install the [Bluey-UI Android build prerequisites](../bluey-ui/README.md#building-on-android),
SDK Platform Tools and the Android Emulator. The runner defaults to the NDK
under `$ANDROID_HOME/ndk/29.0.14206865` and respects `ANDROID_NDK_HOME`.
For the emulator, install the x86_64 Rust target and cargo-ndk.

```sh
rustup target add x86_64-linux-android
cargo install cargo-ndk
```

The runner builds the existing GameActivity APK with Bluey-UI's `android-test`
feature. This selects OpenGL ES to avoid Vulkan driver crashes on the emulator
and reports egui button positions and BLE operation completions to logcat.
Regular Android builds continue to use Vulkan.

The test boots a read-only headless emulator, installs the APK with runtime
permissions granted, and sends touches through the emulator's gRPC API.
It checks that both scan operations succeed through the Android BLE backend
and that the corresponding buttons appear. No nearby peripheral is required.
The runner stops the emulator after the test.

Inspect `target/android-test-app/` for `markers.log`, `idle.png`, `scanning.png`
and `stopped.png`. The screenshots are diagnostic and are not pixel comparisons.
The test APK and JNI libraries are also built under this directory.
