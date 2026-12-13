## Project Overview

Bluey is a cross-platform Rust library for Bluetooth Low Energy (BLE) communication. The API supports scanning for peripherals, connecting to GATT services, and accessing characteristics and descriptors across Windows, Android, Linux, and Web platforms.

## Architecture

### Core Components

- **Session**: Central state tracker and API entry point (`bluey/src/session.rs`)
- **Peripheral**: Represents BLE devices with address, name, RSSI, and GATT services
- **Service**: GATT services with characteristics and included services
- **Characteristic**: GATT characteristics with descriptors and value operations
- **Descriptor**: GATT descriptors with read/write capabilities

### Backend Architecture

The library uses a stateless backend design where platform-specific implementations send events to the frontend for state tracking:

- **Windows**: WinRT backend (`bluey/src/winrt/`)
- **Android**: JNI backend (`bluey/src/android/`) with Java support classes
- **Linux**: BlueZ backend via `bluer` crate (`bluey/src/linux/`)
- **Web**: Web Bluetooth API (`bluey/src/web/`)
- **Fake**: Testing backend (`bluey/src/fake/`)

All backends implement the `BackendSession` trait and communicate via an event stream to the frontend session.

### Event-Driven Design

The API uses a unified event stream pattern with `Session::events()` providing notifications for:
- Peripheral discovery and property changes
- Connection/disconnection events
- GATT service/characteristic/descriptor discovery
- Characteristic value notifications

## Project Structure

### Core Crates

- **`bluey/`**: Main library crate with cross-platform BLE API
- **`bluey-ui/`**: Cross-platform UI application using egui for testing/demonstration
- **`bluey-web/`**: WASM bindings for web usage

### Platform-Specific Code

- **Android**: `bluey/src/android` and Java support classes in `bluey/src/java/` built via Gradle
- **Linux**: `bluey/src/linux` and BlueZ integration via `bluer` dependency
- **macOS**: `bluey/src/corebluetooth` for CoreBluetooth bindings
- **Windows**: `bluey/src/winrt` for WinRT bindings generated via `build.rs`
- **Web**: `bluey/src/web` for Web Bluetooth API integration

### Key Files

- `bluey/src/lib.rs`: Core types, addresses, errors, and events
- `bluey/src/session.rs`: Main API implementation and state management
- `bluey/examples/`: Usage examples including heart rate monitor and scanning

## Development Commands

### Building

```bash
# Main library (host platform)
cargo build

# All targets in workspace
cargo build --workspace

# Android UI (requires Android SDK/NDK setup)
cd bluey-ui
export ANDROID_HOME="path/to/sdk"
export ANDROID_NDK_HOME="path/to/ndk"
rustup target add aarch64-linux-android
cargo install cargo-ndk
cargo ndk -t aarch64-linux-android -o app/src/main/jniLibs/ build
./gradlew build

# Desktop UI
cargo run --manifest-path bluey-ui/Cargo.toml --features=desktop

# Web build
cd bluey-web
wasm-pack build --target web
```

### Testing

```bash
# Run tests (note: most require physical BLE hardware or will use fake backend)
cargo test

# Run examples
cargo run --example scan
cargo run --example heart-rate-monitor
```

### Code Quality

```bash
# Format code (uses custom rustfmt.toml settings)
cargo fmt

# Check compilation
cargo check --workspace
```

## Key Design Considerations

### State Management

- Frontend maintains all GATT state; backends are (ideally) mostly stateless
- Weak references prevent circular dependencies between Session and Peripherals

### Android-Specific Notes

- Supports both traditional scanning and Companion API for device selection
- Java AAR built via Gradle and included in `bluey-ui/app/libs/`
- Location permissions required for traditional BLE scanning

### Cross-Platform Compatibility

- Address handling supports both MAC addresses and platform-specific strings
- Event ordering preserved where possible across platforms
- Characteristic/descriptor ordering maintained by handle values when available
