# Rust loads these classes and resolves the BleSession API by JNI signature.
-keep,allowoptimization class io.github.bluey_project.bluey.BleSession {
    public <init>(android.app.Activity, int);
    public <methods>;
    native <methods>;
}
-keep,allowoptimization class io.github.bluey_project.bluey.BleDevice
