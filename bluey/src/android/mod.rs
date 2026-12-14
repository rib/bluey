mod bindings;
pub(crate) mod session;

// The unsafe jbindgen mapping requires the same ABI as a Java long. Every
// bit pattern is valid here, including zero when Java detaches the session.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct AndroidSessionHandle(jni::sys::jlong);

impl AndroidSessionHandle {
    const DETACHED: Self = Self(0);
}

impl From<AndroidSessionHandle> for jni::sys::jlong {
    fn from(handle: AndroidSessionHandle) -> Self {
        handle.0
    }
}

// Android framework objects passed through the Java bridge. Only the bridge
// calls their methods, so we don't need bindings for the full SDK classes.
jni::bind_java_type! { GattService => "android.bluetooth.BluetoothGattService" }
jni::bind_java_type! { GattCharacteristic => "android.bluetooth.BluetoothGattCharacteristic" }
jni::bind_java_type! { GattDescriptor => "android.bluetooth.BluetoothGattDescriptor" }
jni::bind_java_type! { ScanResult => "android.bluetooth.le.ScanResult" }
