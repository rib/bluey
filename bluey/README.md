# 🐋🦷 Bluey McBluetooth[*](#name) 🦷🐋

# Overview

Bluey is a cross-platform Rust API for accessing Bluetooth Low Energy devices.

Bluey supports scanning and connecting to GATT services and currently supports
Windows and Android (with the plan to support macOS, iOS, Linux and Web Bluetooth
too).

The general design mirrors Core Bluetooth in many ways, with an event stream
instead of delegate callbacks.

The library was originally created to help enable connectivity with health and fitness
wearables and equipment in [RealFit](http://realfit.co).

The aim is to be able to implement support for different devices against a single
API instead of needing to implement that same support repeatedly for different
platforms.

# Bluey UI

For testing the library there is a cross-platform (Egui based) application
that support scanning for peripherals, and then connecting to them and
browsing their services, characteristics and descriptors - including
reading and subscribing to characteristic values and reading descriptor
values.

![Screenshot of Bluey-UI showing heart rate monitor](https://github.com/bluey-project/bluey/blob/main/bluey-ui/docs/images/bluey_ui_hrm.png)

# Features

## Scanner State

This is the state that can be discovered while scanning for peripherals (without connecting):

| State | Windows | Android |
|-------|---------|---------|
| Address | ✓ | ✓ |
| Address Type | ✓ | ✓ |
| Name | ✓ | ✓ |
| Tx Power | ✓ | ✓ |
| RSSI | ✓ | ✓ |
| Service Uuids | ✓ | ✓ |
| Service Data | ✓ |   |
| Manufacturer Data | ✓ | ✓ |

## Android permissions

The Java library targets Android 12 and newer (API 31+). Its manifest leaves
permission and hardware declarations to the app. Apps upgrading from the old
AAR must declare the permissions they use in their own manifest.

* **Companion picker and GATT**. Declare and request `BLUETOOTH_CONNECT`.
  Bluey reads the selected device name. Declare the
  `android.software.companion_device_setup` feature with `android:required`
  set according to whether you offer a fallback. The system picker can need
  Location Services enabled even though your app needs no location grant.
* **Direct scanning without location**. Declare `BLUETOOTH_SCAN` with
  `android:usesPermissionFlags="neverForLocation"` only if your app never
  derives physical location from Bluetooth. Android can filter some beacons.
  Request scan access when scanning and connect access for connections.
  See the [Bluey-UI manifest](bluey-ui/app/src/main/AndroidManifest.xml).
* **Location-aware scanning**. Omit that assertion. Declare scan access
  and both coarse and fine location. Request coarse and fine together,
  explain the use of location, and account for an approximate-only grant.
  Bluetooth permission alone may start a scan without delivering results.
  See [Android Bluetooth permissions](https://developer.android.com/develop/connectivity/bluetooth/bt-permissions).

### Optional Android permission helper

Bluey never launches a permission dialog automatically. You can use your own
Activity permission flow and query `session.has_scan_permission()` and
`session.has_connect_permission()` just before use. The scan check accounts
for the merged manifest's location assertion. Protected operations can
still return `Error::PermissionDenied(AndroidPermission)` after revocation.

To use Bluey's helper, reserve `BlePermissions.REQUEST_CODE` (0x4259) and
forward runtime results in the Activity that owns the session.

```java
import io.github.bluey_project.bluey.BlePermissions;

// In the Activity
@Override
public void onRequestPermissionsResult(int code, String[] permissions, int[] results) {
    super.onRequestPermissionsResult(code, permissions, results);
    BlePermissions.onRequestPermissionsResult(this, code, permissions, results);
}
```

Subscribe to `session.events()` before making requests. In your Rust handler
for a user-initiated action, check the grant and explain why it is needed.
Let the user cancel before continuing.

```rust
use bluey::{AndroidPermission::BluetoothConnect, PermissionStatus};

// Inspect this before drawing your explanation.
let status = session.permission_status(BluetoothConnect)?;
if let PermissionStatus::NotGranted { should_show_rationale } = status {
    // After the user confirms, queue the prompt on Android's UI thread.
    session.request_permissions(&[BluetoothConnect]).await?;
}
```

A successful request means queued. Handle `Event::PermissionRequestCompleted`
for each request, including unchanged grants. Inspect each permission's
status and the `cancelled` flag. `Event::PermissionRequestFailed` indicates
a launch failure. Only one helper request may be pending. Undeclared
permissions are rejected before prompting.

Call `session.refresh_permissions()?` when the Activity resumes. The first
refresh and subsequent changes publish `Event::PermissionsChanged`. Android
may restart your process on revocation, so always check at startup too.
A false rationale flag alone cannot distinguish a first request from a
prior denial. Respect refusals and avoid automatically retrying.

## Device selection

Subscribe to `session.events()` before calling `session.select_peripheral(filter).await`.
The method now returns `Result<()>`. An immediate error means the request
failed. On Android, success means the Companion Device Manager request has
started and the user may still be choosing a device.

- `Event::PeripheralSelected { peripheral, .. }` identifies the device, even
  if the session already knows it.
- `Event::PeripheralSelectionCancelled` lets the UI return to idle after
  dismissal without treating it as a failure.
- `Event::PeripheralSelectionFailed { reason, .. }` reports a failure after
  the request was accepted.

Android apps must use the updated `io.github.bluey_project.bluey.BleSession`
and forward **all** chooser activity results to
`BleSession.onCompanionChooserResult(resultCode, data)`, including cancellations
with a null intent. See [Bluey-UI's activity](bluey-ui/app/src/main/java/io/github/bluey_project/blueyui/MainActivity.java).


## GATT Features

|Feature| Windows | Android |
|-------|---------|---------|
| Discover Services | ✓ | ✓ |
| ┗ Discover Service Includes | ✓ | ✓ |
| ┗ Discover Characteristics | ✓ | ✓ |
|   ┗ Read Characteristics | ✓ | ✓ |
|   ┗ Write Characteristics | ✓ | ✓ |
|   ┗ Subscribe Characteristic Notifications | ✓ | ✓ |
|   ┗ Discover Descriptors | ✓ | ✓ |
|     ┗ Read Descriptors | ✓ | ✓ |
|     ┗ Write Descriptors | ✓ | ✓ |

_Note: Bluey also supports there being multiple instances of a service or characteristic that may
have the same Uuid, differentiated by their underlying AT handle. Where possible Bluey will also
preserve the on-device ordering of services and characteristics._

## Peripheral, Service, Characteristic and Descriptor State

| Peripheral Property | Windows | Android |
|---------------------|---------|---------|
| Address (MAC 48 or String) | ✓ | ✓ |
| Address Type | ✓ | ✓ |
| Name | ✓ | ✓ |
| Tx Power Level | ✓ | ✓ |
| Rssi | ✓ | ✓ |
| Service Uuids | ✓ | ✓ |
| (Primary) Services | ✓ | ✓ |
| (Primary + Secondary) Services | ✓ | ✓ |
| Service Data | ✓ |  |
| Manufacturer Data | ✓ | ✓ |

| Service Property | Windows | Android |
|------------------|---------|---------|
| Uuid | ✓ | ✓ |
| Included Services | ✓ | ✓ |
| Characteristics | ✓ | ✓ |

| Characteristic Property | Windows | Android |
|-------------------------|---------|---------|
| Uuid | ✓ | ✓ |
| Descriptors | ✓ | ✓ |
| Value (Read/Write/Subscribe) | ✓ | ✓ |

| Descriptor Property | Windows | Android |
|-------------------------|---------|---------|
| Uuid | ✓ | ✓ |
| Value (Read/Write) | ✓ | ✓ |

## Limitations

The API currently only supports central mode (i.e. connecting to peripherals, not
advertising peripherals)

It would be good to support peripheral mode in the future as a potential means to
help test the library via fake peripherals.

There's currently no support for L2CAP sockets.

# API

The entry point into the API is through the creation of a `Session` which is the
overall state tracker for the library.

`Peripheral`s can be found via scanning and then connecting to a `Peripheral`
enables you to discover `Service`s, `Characteristic`s and `Descriptor`s.

Each `Session` provides an `events()` stream that notifies applications of
state changes (such as discovering peripherals, or disconnecting peripherals)
and the completion of Gatt requests. This design allows for IO with devices to
complete asynchronously and is practical to integrate into the event loop of a
higher-level application.

By default, session events may relate to any number of peripherals but if it's
convenient for applications they can also create filtered streams for a single
peripheral that the application is interested in.

A simple app that starts scanning currently looks something like this:
```rust
    let session = session::SessionConfig::new().start().await?;
    let events = session.events()?;

    let filter = session::Filter::new();
    session.start_scanning(filter).await?;

    let mut mainloop = StreamMap::new();

    let ctrl_c_stream: Pin<Box<dyn Stream<Item=MyEvent>>> = Box::pin(signal::ctrl_c().into_stream().map(|_| { MyEvent::Interrupt }));
    mainloop.insert(EventSource::Interrupt, ctrl_c_stream);

    let bt_event_stream: Pin<Box<dyn Stream<Item=MyEvent>>> = Box::pin(events.map(|bt_event| MyEvent::BlueyEvent(bt_event)));
    mainloop.insert(EventSource::Bluetooth, bt_event_stream);

    while let Some((_, event)) = mainloop.next().await {
         match event {
            MyEvent::BlueyEvent(event) => {
                match event {
                    bluey::Event::PeripheralFound { peripheral, name, address, .. } => {
                        // do stuff
                    }
                    bluey::Event::PeripheralConnected(peripheral) => {
                        // do stuff
                    }
                    bluey::Event::PeripheralDisonnected(peripheral) => {
                        // do stuff
                    }
                    bluey::Event::PeripheralPropertyChanged(peripheral, property_id) => {
                        // query some changed properties...
                        let tx = peripheral.tx_power();
                    }
                    _ => {
                        // ¯\_(ツ)_/¯
                    }
                }
            }
            MyEvent::Interrupt => {
                break;
            }
        }
    }

    session.stop_scanning().await?;
```

The API currently exposes the name, address, TX power, RSSI, manufacturer data,
service data and service uuids for peripherals that can be got from the `Peripheral`
that you're passed via the event stream:

```rust
let name = peripheral.name();
let address = peripheral.address();
let tx = peripheral.tx_power();
let rssi = peripheral.rssi();
...
```

A Peripheral `Address` is either an `Address::MAC` if the platform exposes the
underlying MAC address for bluetooth devices or otherwise it's a String
(`Address::String`). In either case an `Address` can always be converted
to and from a `String` so it's possible for an application to save/serialize
an address for being able to use with the API again in the future. (E.g. so
an application can remember a user's choice of device to speed up reconnecting
again in the future).

# Design

## (mostly) Stateless backends.

One of the notable things I've been aiming for with this implementation is to
keep all higher-level state tracking in common code instead of requiring
backends to handle state tracking / caching.

Backends implement a `BackendSession` trait for accepting requests from the
frontend and then all state updates are delivered to the frontend via an
internal stream of events.

This stream/event based approach should lend itself to both tracing and testing.

One future goal is to support synthetic peripherals via a "fake" backend that
make it possible to perform high-level testing of applications against a variety
of emulated devices in a way that's more practical than always needing to
test with physical hardware. To this end, it should also be possible to implement
common tracing features that make it easy to define fake test peripherals based
on real device data.

## Android JNI bindings

The Android backend uses [jbindgen](https://github.com/jni-rs/jbindgen) to
generate Rust methods and native callbacks from `BleSession.java` and
`BleDevice.java`. The [bindings](bluey/src/android/bindings.rs) are checked
in so Rust builds don't need to run the generator.

Use `@RustPrimitive(SESSION_HANDLE)` on Java parameters that carry the Rust
session handle. The generator maps those parameters to `AndroidSessionHandle`
and leaves device handles as `jlong`. The script reads annotation sources
from the CLI. Projects compiling the Java sources directly need
`compileOnly 'io.github.jni-rs:jbindgen-annotations:0.1.0-RC1'` in Gradle.

After changing the Java bridge, regenerate the bindings from the repository
root with a JDK, rustfmt and Android SDK Platform 36 installed. Set
`ANDROID_HOME` to the SDK directory.

```sh
cargo install jbindgen --version 0.2.0 --locked
bluey/src/android/generate-bindings.sh
cargo check -p bluey --target aarch64-linux-android
```

The script checks the installed CLI version by default. To use a local build,
set `JBINDGEN` to the absolute path of the CLI binary.
Run `bluey/src/android/generate-bindings.sh --check` to check for changes
without rewriting the file. The [Android emulator tests](android-test-app/README.md)
exercise class loading, callback registration and BLE operations.

# Alternatives

## Btleplug

[btleplug](https://github.com/deviceplug/btleplug) also provides a
cross-platform Bluetooth LE Rust API.

These are a few of the technical differences:
- Session wide event stream in Bluey, which can be (optionally) filtered down to
per-peripheral events. Btleplug provides a separate event stream per-peripheral and
separate adapter events.
- Individual property getters in Bluey (for things like address, name, rssi, tx power
etc). Btleplug provides an aggregated property structure so you query (copy)
all properties at the same time.
- Bluey events can notify individual peripheral property changes.
- Bluey events directly include handles to any relevant peripheral, characteristic
or descriptor (which can be used to make API calls against) without needing to
e.g. indirectly map peripheral IDs from events to peripherals.
- Bluey is designed to support peripherals that may advertise multiple instances
of a service of characteristic with the same uuid (differentiated by their AT handle).
Btleplug notifies characteristic changes by uuid which means it wouldn't be
able to differentiate multiple instances of a characteristic.
- Btleplug supports macOS, iOS and Linux

## Servo Web Bluetooth

Although no longer developed or maintained, the Servo web browser originally implemented
various web bluetooth backends in Rust which are linked [here](https://szeged.github.io/servo/)

# Name
_The hardest part with any new project is the naming; so big thanks to the
 [team](https://www.bbc.co.uk/news/uk-36225652) that voted on our new name!_

## License

Licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](../LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](../LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.
