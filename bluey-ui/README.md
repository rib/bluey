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
scan and Bumble GATT tests on a headless Android emulator.

## Permissions

Bluey-UI doesn't currently have support for requesting permissions
on Android which means that by default
when the application is first installed it won't have the required
location permissions to be able to start scanning for peripherals.
_(On Android bluetooth scanning is associated with fine location
permissions since it's theoretically possible to infer location
information from bluetooth devices found while scanning)_

For now it's necessary to go to the app info page for bluey-ui
after you first install it and manually toggle on the location
permission.

For reference, the Android backend for Bluey also supports discovering
peripherals via the Companion API which does not require location
permissions, and bluey-ui can be tweaked to use this but it's
currently not conveniently configurable, e.g. via a feature.

# Updating app/libs/bluey-debug.aar

The app and Rust JNI bindings use the `co.bluey` classes in the bundled
AAR. The current Java sources use `io.github.bluey_project.bluey`. Update
the app imports and JNI class names to match before replacing the AAR.
Once the packages match, rebuild and copy it with these commands.

```
cd ../bluey/src/java
./gradlew build
cp build/outputs/aar/bluey-debug.aar ../../../bluey-ui/app/libs/
```
