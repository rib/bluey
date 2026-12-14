# Only the binding generator reads these compile-only annotations.
-dontwarn io.github.jni_rs.jbindgen.RustPrimitive
-dontwarn io.github.jni_rs.jbindgen.RustSkip

# Keep bridge members resolved by jbindgen, including private native callbacks.
-keep,allowoptimization class io.github.bluey_project.bluey.BleSession {
    !private <fields>;
    !private <methods>;
    native <methods>;
}
-keep,allowoptimization class io.github.bluey_project.bluey.BleDevice {
    !private <fields>;
    !private <methods>;
}
