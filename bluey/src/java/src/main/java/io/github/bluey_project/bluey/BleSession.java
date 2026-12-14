package io.github.bluey_project.bluey;

import android.annotation.SuppressLint;
import android.app.Activity;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothDevice;
import android.bluetooth.BluetoothGatt;
import android.bluetooth.BluetoothGattCallback;
import android.bluetooth.BluetoothGattCharacteristic;
import android.bluetooth.BluetoothGattDescriptor;
import android.bluetooth.BluetoothGattService;
import android.bluetooth.BluetoothManager;
import android.bluetooth.BluetoothProfile;
import android.bluetooth.le.BluetoothLeScanner;
import android.bluetooth.le.ScanCallback;
import android.bluetooth.le.ScanFilter;
import android.bluetooth.le.ScanResult;
import android.bluetooth.le.ScanSettings;
import android.companion.AssociationRequest;
import android.companion.BluetoothDeviceFilter;
import android.companion.CompanionDeviceManager;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.IntentSender;
import android.os.Build;
import android.os.Looper;
import android.os.ParcelUuid;
import android.util.Log;
import android.content.pm.PackageManager;
import android.content.pm.PackageInfo;

import android.Manifest;

//import androidx.annotation.RequiresApi;

import io.github.jni_rs.jbindgen.RustPrimitive;
import io.github.jni_rs.jbindgen.RustSkip;

import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.WeakHashMap;
import java.util.concurrent.atomic.AtomicReference;


// NB usefull references:
// https://android.googlesource.com/platform/frameworks/base/+/refs/heads/android10-release/core/java/android/bluetooth/BluetoothGatt.java
// https://android.googlesource.com/platform/packages/apps/Bluetooth/+/refs/heads/android10-mainline-release/src/com/android/bluetooth/gatt/GattService.java

public class BleSession /*implements Closeable*/ {
    private static final String SESSION_HANDLE = "crate::android::AndroidSessionHandle";
    private long sessionHandle = 0;

    private WeakReference<Activity> activity;
    public static int COMPANION_CHOOSER_REQUEST_CODE;
    //private BluetoothGatt mConnectedGatt = null;

    private final boolean scanRequiresLocation;
    private final int declaredPermissions;
    private int lastPermissions = -1;
    private BluetoothManager manager = null;
    private BluetoothAdapter adapter = null;

    // The Activity forwards a single outstanding chooser result, independently
    // of any BluetoothLeScanner callbacks.
    private static final AtomicReference<BleSession> pendingSelection = new AtomicReference<>();
    private static volatile BleSession scannerSession = null;
    BluetoothLeScanner scanner = null;

    private WeakHashMap<BluetoothDevice, Long> deviceHandles = new WeakHashMap<BluetoothDevice, Long>();

    public BleSession(Activity activity, int companionChooserRequestCode) {
        this.activity = new WeakReference<>(activity);
        PackageInfo manifest = BlePermissions.manifest(activity);
        this.scanRequiresLocation = BlePermissions.scanRequiresLocation(manifest);
        this.declaredPermissions = BlePermissions.declared(manifest);
        BleSession.COMPANION_CHOOSER_REQUEST_CODE = companionChooserRequestCode;

        this.manager = (BluetoothManager)activity.getSystemService(Context.BLUETOOTH_SERVICE);
        this.adapter = this.manager.getAdapter();

        IntentFilter filter = new IntentFilter(BluetoothDevice.ACTION_BOND_STATE_CHANGED);
        this.activity.get().registerReceiver(mReceiver, filter);

    }

    private final BroadcastReceiver mReceiver = new BroadcastReceiver()
    {
        @Override
        public void onReceive(Context context, Intent intent)
        {
            final String action = intent.getAction();
            if (action == null)
                return;

            if (sessionHandle == 0) {
                Log.d("BleSession", "Ignoring device bonding state change without session handle");
                return;
            }

            final BluetoothDevice device = intent.getParcelableExtra(BluetoothDevice.EXTRA_DEVICE);
            Long deviceHandle = deviceHandles.get(device);
            if (deviceHandle == null) {
                Log.d("BleSession", "Ignoring device bonding state change without device handle");
                return;
            }

            if (action.equals(BluetoothDevice.ACTION_BOND_STATE_CHANGED))
            {
                final int state = intent.getIntExtra(BluetoothDevice.EXTRA_BOND_STATE, BluetoothDevice.ERROR);
                final int prevState = intent.getIntExtra(BluetoothDevice.EXTRA_PREVIOUS_BOND_STATE, -1);

                onDeviceBondingStateChange(sessionHandle, deviceHandle, prevState, state);
                /*
                switch(state){
                    case BluetoothDevice.BOND_BONDING:
                        onDeviceBondingStateChange(sessionHandle, deviceHandle, prevState, state);
                        break;

                    case BluetoothDevice.BOND_BONDED:


                        //this.activity.unregisterReceiver(mReceiver);
                        break;

                    case BluetoothDevice.BOND_NONE:

                        break;
                }
                */
            }
        }
    };

    // Since the native session is constructed after this BleSession the handle is
    // associated after construction...
    public synchronized void setNativeSessionHandle(@RustPrimitive(SESSION_HANDLE) long sessionHandle) {
        this.sessionHandle = sessionHandle;

        // If necessary we could effectively consider this like a destructor,
        // since we're being explicitly disconnected from the native session
        if (sessionHandle == 0) {
            pendingSelection.compareAndSet(this, null);
            BlePermissions.detach(this);
        }
    }

    // Rust already owns the handle. RustPrimitive only applies to parameters.
    @RustSkip
    public long getNativeSessionHandle() {
        return this.sessionHandle;
    }

    public Context context() {
        return this.activity.get();
    }

    public BleDevice getDeviceForAddress(String address, long nativeHandle) {
        BluetoothDevice device = this.adapter.getRemoteDevice(address);
        return new BleDevice(device, nativeHandle);
    }

    private void startScanViaCompanionAPI() {
        CompanionDeviceManager manager = activity.get().getSystemService(CompanionDeviceManager.class);
        AssociationRequest request = new AssociationRequest.Builder()
                .addDeviceFilter(new BluetoothDeviceFilter.Builder().build())
                .setSingleDevice(false)
                .build();

        manager.associate(request, new CompanionDeviceManager.Callback() {
            private boolean launched;

            @Override
            public void onDeviceFound(IntentSender chooserLauncher) {
                if (pendingSelection.get() != BleSession.this) return;
                try {
                    activity.get().startIntentSenderForResult(chooserLauncher,
                            COMPANION_CHOOSER_REQUEST_CODE, null, 0, 0, 0);
                    launched = true;
                } catch (IntentSender.SendIntentException | RuntimeException e) {
                    onFailure(e.toString());
                }
            }

            @Override
            public void onFailure(CharSequence error) {
                // After launch the Activity also receives the outcome, including
                // rejection. Let its result code distinguish cancellation from failure.
                if (!launched && pendingSelection.compareAndSet(BleSession.this, null)) {
                    selectionEnded(false, String.valueOf(error));
                }
            }
        }, null);
    }

    private synchronized void selectionEnded(boolean cancelled, String reason) {
        if (sessionHandle != 0) {
            onCompanionSelectionEnded(sessionHandle, cancelled, reason);
        }
    }

    // Forward all results, including cancellation with a null Intent.
    public static void onCompanionChooserResult(int resultCode, Intent data) {
        BleSession session = pendingSelection.getAndSet(null);
        if (session != null) session.handleChooserResult(resultCode, data);
    }

    @SuppressLint("MissingPermission")
    private synchronized void handleChooserResult(int resultCode, Intent data) {
        if (sessionHandle == 0) return;
        if (resultCode == Activity.RESULT_CANCELED ||
                resultCode == CompanionDeviceManager.RESULT_USER_REJECTED) {
            selectionEnded(true, "");
            return;
        }
        if (resultCode != Activity.RESULT_OK || data == null) {
            selectionEnded(false, "Device picker returned result " + resultCode);
            return;
        }
        try {
            BluetoothDevice device = data.getParcelableExtra(CompanionDeviceManager.EXTRA_DEVICE);
            if (device == null) {
                selectionEnded(false, "Missing device in picker result");
                return;
            }
            String address = device.getAddress();
            String name = device.getName();
            onCompanionDeviceSelect(sessionHandle, device, address, name != null ? name : address);
        } catch (SecurityException e) {
            selectionEnded(false, "Bluetooth connect permission is required");
        }
    }

    private ScanCallback scannerCallback = null;
    private ScanSettings.Builder scannerSettingsBuilder = null;
    private List<ScanFilter> scannerFilters = new ArrayList<>();

    // This method has been inlined into startScanning() - removed to avoid confusion

    public void scannerConfigReset() throws Exception {
        if (BleSession.scannerSession != null || pendingSelection.get() != null) {
            throw new Exception("Can't change scanner config while scanning");
        }
        scannerSettingsBuilder = new ScanSettings.Builder();
        scannerFilters = new ArrayList<>();
    }

    public void scannerConfigAddServiceUuid(String uuidStr) {
        UUID serviceUuid = UUID.fromString(uuidStr);
        ScanFilter filter = new ScanFilter.Builder()
                .setServiceUuid(new ParcelUuid(serviceUuid))
                .build();
        scannerFilters.add(filter);
    }

    public int permissionState() {
        return BlePermissions.state(activity.get(), declaredPermissions);
    }

    public int requestPermissions(int mask) {
        int undeclared = mask & ~declaredPermissions;
        if (undeclared != 0) return undeclared;
        return BlePermissions.request(this, activity.get(), mask) ? 0 : -1;
    }

    public void refreshPermissions() {
        reportPermissions(0, false, false);
    }

    synchronized void reportPermissions(int requested, boolean cancelled, boolean failed) {
        if (sessionHandle == 0) return;
        if (failed) {
            onPermissionUpdate(sessionHandle, requested, -1, false);
            return;
        }
        int current = permissionState();
        if (current != lastPermissions) {
            lastPermissions = current;
            onPermissionUpdate(sessionHandle, 0, current, false);
        }
        if (requested != 0) {
            onPermissionUpdate(sessionHandle, requested, current, cancelled);
        }
    }

    private native void onPermissionUpdate(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, int requested, int state, boolean cancelled);

    private boolean granted(String permission) {
        Activity host = activity.get();
        return host != null && host.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED;
    }

    private int scanPermissionStatus() {
        if (!granted(Manifest.permission.BLUETOOTH_SCAN)) return SCAN_STATUS_PERMISSION_DENIED;
        if (scanRequiresLocation && !granted(Manifest.permission.ACCESS_FINE_LOCATION)) {
            return SCAN_STATUS_LOCATION_DENIED;
        }
        return SCAN_STATUS_SUCCESS;
    }

    public boolean checkBluetoothScanPermission() {
        return scanPermissionStatus() == SCAN_STATUS_SUCCESS;
    }

    public boolean checkBluetoothConnectPermission() {
        return granted(Manifest.permission.BLUETOOTH_CONNECT);
    }

    // Scan result status constants
    public static final int SCAN_STATUS_SUCCESS = 0;
    public static final int SCAN_STATUS_PERMISSION_DENIED = 1;
    public static final int SCAN_STATUS_ALREADY_SCANNING = 2;
    public static final int SCAN_STATUS_BLUETOOTH_UNAVAILABLE = 3;
    public static final int SCAN_STATUS_LOCATION_DENIED = 4;

    // Note: It's expected that scannerConfigReset() is called and any filter
    // settings are specified before calling startScanning()
    // Returns status code indicating success or failure reason
    @SuppressLint("MissingPermission")
    public int startScanning() {
        Log.d("BleSession", "startScanning");
        if (Looper.getMainLooper().isCurrentThread()) {
            Log.d("BleSession", "scanning on main UI thread");
        } else {
            Log.d("BleSession", "scanning not on main UI thread");
        }

        if (BleSession.scannerSession != null || pendingSelection.get() != null) {
            Log.d("BleSession", "Cannot scan from multiple bluetooth sessions in parallel");
            return SCAN_STATUS_ALREADY_SCANNING;
        }

        int permissionStatus = scanPermissionStatus();
        if (permissionStatus != SCAN_STATUS_SUCCESS) return permissionStatus;

        try {
            scanner = adapter.getBluetoothLeScanner();

            // TODO: gracefully handle any failure to find an adapter here!
            // (E.g. due to the Bluetooth being disabled on the Android device)
            if (scanner == null) {
                Log.e("BleSession", "Failed to get BluetoothLeScanner");
                return SCAN_STATUS_BLUETOOTH_UNAVAILABLE;
            }

            BleSession session = this;

            scannerCallback = new ScanCallback() {
                @Override
                public void onScanResult(int callbackType, ScanResult result) {
                    BluetoothDevice device = result.getDevice();
                    String address = device.getAddress();
                    session.onScanResult(sessionHandle, callbackType, result, address);
                }
            };

            scanner.startScan(scannerFilters, scannerSettingsBuilder.build(), scannerCallback);
            BleSession.scannerSession = this;

            return SCAN_STATUS_SUCCESS;
        } catch (SecurityException e) {
            scanner = null;
            int status = scanPermissionStatus();
            return status == SCAN_STATUS_SUCCESS ? SCAN_STATUS_PERMISSION_DENIED : status;
        } catch (Exception e) {
            Log.e("BleSession", "Error starting scan", e);
            scanner = null;
            BleSession.scannerSession = null;
            return SCAN_STATUS_BLUETOOTH_UNAVAILABLE;
        }
    }

    public boolean supportsCompanionPicker() {
        return COMPANION_CHOOSER_REQUEST_CODE >= 0 && activity.get().getPackageManager()
                .hasSystemFeature(PackageManager.FEATURE_COMPANION_DEVICE_SETUP);
    }

    // Device selection status constants
    public static final int SELECT_DEVICE_STATUS_SUCCESS = 0;
    public static final int SELECT_DEVICE_STATUS_UNSUPPORTED = 1;
    public static final int SELECT_DEVICE_STATUS_ERROR = 2;

    // Select a device using the Companion Device API
    // This is separate from scanning and shows a device picker dialog
    public int selectDevice() {
        if (!supportsCompanionPicker()) {
            return SELECT_DEVICE_STATUS_UNSUPPORTED;
        }

        if (scannerSession != null || !pendingSelection.compareAndSet(null, this)) {
            return SELECT_DEVICE_STATUS_ERROR;
        }
        try {
            startScanViaCompanionAPI();
            return SELECT_DEVICE_STATUS_SUCCESS;
        } catch (Exception e) {
            pendingSelection.compareAndSet(this, null);
            Log.e("BleSession", "Error starting device selection", e);
            return SELECT_DEVICE_STATUS_ERROR;
        }
    }

    @SuppressLint("MissingPermission")
    public void stopScanning() throws Exception {
        if (BleSession.scannerSession != this) {
            throw new Exception("This BleSession isn't scanning (can't stopScanning)");
        }

        try {
            if (scanner != null) scanner.stopScan(scannerCallback);
        } finally {
            scanner = null;
            scannerCallback = null;
            BleSession.scannerSession = null;
        }
    }

    public int scanResultGetSpecificManufacturerDataCount(ScanResult result) {
        return result.getScanRecord().getManufacturerSpecificData().size();
    }

    public int scanResultGetSpecificManufacturerDataId(ScanResult result, int index) {
        return result.getScanRecord().getManufacturerSpecificData().keyAt(index);
    }

    public byte[] scanResultGetSpecificManufacturerData(ScanResult result, int manufacturerId) {
        return result.getScanRecord().getManufacturerSpecificData(manufacturerId);
    }

    public int scanResultGetServiceUuidsCount(ScanResult result) {
        List<ParcelUuid> uuids = result.getScanRecord().getServiceUuids();
        if (uuids != null) {
            return uuids.size();
        } else {
            return 0;
        }
    }

    public String scanResultGetNthServiceUuid(ScanResult result, int index) {
        List<ParcelUuid> resultUuids = result.getScanRecord().getServiceUuids();
        return resultUuids.get(index).toString();
    }

    //@RequiresApi(api = Build.VERSION_CODES.O)
    public int scanResultGetTxPowerLevel(ScanResult result) {
        return result.getTxPower();
    }

    public int scanResultGetRssi(ScanResult result) {
        return result.getRssi();
    }

    public String scanResultGetLocalName(ScanResult result) {
        return result.getScanRecord().getDeviceName();
    }

    // With some versions of Android then connecting with autoconnect=true
    // apparently only works with devices that are cached, so we have to
    // fallback to manually retrying to connect with autoconnect=false
    // for uncached devices.
    @SuppressLint("MissingPermission")
    public boolean isDeviceCached(BleDevice device) {
        return device.device.getType() != BluetoothDevice.DEVICE_TYPE_UNKNOWN;
    }

    @SuppressLint("MissingPermission")
    public void connectDeviceGatt(BleDevice device, long deviceHandle, boolean autoconnect) {
        BleSession session = this;

        device.connectedGatt = device.device.connectGatt(this.activity.get(),
                autoconnect,
                new BluetoothGattCallback() {
                    @Override
                    public void onConnectionStateChange(BluetoothGatt gatt,
                                                        int status,
                                                        int newState) {
                        boolean connected;
                        if (newState == BluetoothProfile.STATE_CONNECTED)
                            connected = true;
                        else
                            connected = false;

                        onDeviceConnectionStateChange(session.sessionHandle, deviceHandle, connected, status);
                    }

                    @Override
                    public void onServicesDiscovered(BluetoothGatt gatt,
                                                     int status) {
                        onDeviceServicesDiscovered(session.sessionHandle, deviceHandle, status);
                    }

                    @Override
                    public void onReadRemoteRssi(BluetoothGatt gatt,
                                                 int rssi,
                                                 int status) {
                        onDeviceReadRemoteRssi(session.sessionHandle, deviceHandle, rssi, status);
                    }

                    @Override
                    public void onCharacteristicChanged(BluetoothGatt gatt, BluetoothGattCharacteristic characteristic) {
                        Log.d("BleSession", "onCharacteristicChanged");
                        int serviceInstanceId = characteristic.getService().getInstanceId();
                        int characteristicInstanceId = characteristic.getInstanceId();
                        byte[] value = characteristic.getValue();

                        session.onCharacteristicChanged(
                                session.sessionHandle,
                                deviceHandle,
                                serviceInstanceId,
                                characteristicInstanceId,
                                value);
                    }

                    @Override
                    public void onCharacteristicRead(BluetoothGatt gatt,
                                                     BluetoothGattCharacteristic characteristic,
                                                     int status)
                    {
                        int instanceId = characteristic.getInstanceId();
                        byte[] value = characteristic.getValue();
                        session.onCharacteristicRead(session.sessionHandle, deviceHandle, instanceId, value, status);
                    }

                    @Override
                    public void onCharacteristicWrite(BluetoothGatt gatt,
                                                      BluetoothGattCharacteristic characteristic,
                                                      int status)
                    {
                        int instanceId = characteristic.getInstanceId();
                        session.onCharacteristicWrite(session.sessionHandle, deviceHandle, instanceId, status);
                    }

                    @Override
                    public void onDescriptorRead(BluetoothGatt gatt,
                                                 BluetoothGattDescriptor descriptor,
                                                 int status)
                    {
                        int descriptorId = device.getDescriptorId(descriptor);
                        byte[] value = descriptor.getValue();
                        session.onDescriptorRead(session.sessionHandle, deviceHandle, descriptorId, value, status);
                    }

                    @Override
                    public void onDescriptorWrite(BluetoothGatt gatt,
                                                  BluetoothGattDescriptor descriptor,
                                                  int status)
                    {
                        int descriptorId = device.getDescriptorId(descriptor);
                        session.onDescriptorWrite(session.sessionHandle, deviceHandle, descriptorId, status);
                    }
                },
                BluetoothDevice.TRANSPORT_LE);
    }

    @SuppressLint("MissingPermission")
    public boolean reconnectDeviceGatt(BleDevice device) {
        return device.connectedGatt.connect();
    }

    @SuppressLint("MissingPermission")
    public void disconnectDeviceGatt(BleDevice device) {
        device.connectedGatt.disconnect();
    }

    @SuppressLint("MissingPermission")
    public void closeDeviceGatt(BleDevice device) {
        device.connectedGatt.close();
        device.connectedGatt = null;
    }

    @SuppressLint("MissingPermission")
    public int getDeviceBondState(BleDevice device) {
        return device.device.getBondState();
    }

    @SuppressLint("MissingPermission")
    public String getDeviceName(BleDevice device) {
        return device.device.getName();
    }

    @SuppressLint("MissingPermission")
    public boolean readDeviceRssi(BleDevice device) {
        return device.connectedGatt.readRemoteRssi();
    }

    @SuppressLint("MissingPermission")
    public boolean discoverDeviceServices(BleDevice device) {
        return device.connectedGatt.discoverServices();
    }

    public List<BluetoothGattService> getDeviceServices(BleDevice device) {
        return device.connectedGatt.getServices();
    }

    public int getServiceInstanceId(BluetoothGattService service) {
        return service.getInstanceId();
    }

    public String getServiceUuid(BluetoothGattService service) {
        return service.getUuid().toString();
    }

    public List<BluetoothGattService> getServiceIncludes(BluetoothGattService service) {
        return service.getIncludedServices();
    }

    public List<BluetoothGattCharacteristic> getServiceCharacteristics(BluetoothGattService service) {
        return service.getCharacteristics();
    }

    @SuppressLint("MissingPermission")
    public boolean requestReadCharacteristic(BleDevice device, BluetoothGattCharacteristic characteristic) {
        return device.connectedGatt.readCharacteristic(characteristic);
    }

    @SuppressLint("MissingPermission")
    public boolean requestWriteCharacteristic(BleDevice device, BluetoothGattCharacteristic characteristic, byte[] value, int writeType) {
        characteristic.setWriteType(writeType);
        characteristic.setValue(value);
        return device.connectedGatt.writeCharacteristic(characteristic);
    }

    private static final UUID CCCD_UUID = UUID.fromString("00002902-0000-1000-8000-00805f9b34fb");
    @SuppressLint("MissingPermission")
    public boolean requestSubscribeCharacteristic(BleDevice device, BluetoothGattCharacteristic characteristic) {
        Log.d("BleSession", "requestSubscribeCharacteristic");
        BluetoothGattDescriptor cccd = characteristic.getDescriptor(CCCD_UUID);
        if (cccd != null) {
            Log.d("BleSession", "found cccd to configure notification");
            boolean status0 = device.connectedGatt.setCharacteristicNotification(characteristic, true);
            boolean status1 = cccd.setValue(BluetoothGattDescriptor.ENABLE_NOTIFICATION_VALUE);
            boolean status2 = device.connectedGatt.writeDescriptor(cccd);
            Log.d("BleSession", "status0 " + status0 + ", status1 = " + status1 + ", status2 = " + status2);
            return status0 && status1;
        } else {
            return false;
        }
    }

    @SuppressLint("MissingPermission")
    public boolean requestUnsubscribeCharacteristic(BleDevice device, BluetoothGattCharacteristic characteristic) {
        Log.d("BleSession", "requestUnsubscribeCharacteristic");
        BluetoothGattDescriptor cccd = characteristic.getDescriptor(CCCD_UUID);
        if (cccd != null) {
            Log.d("BleSession", "found cccd to configure notification");
            return cccd.setValue(BluetoothGattDescriptor.DISABLE_NOTIFICATION_VALUE) &&
                    device.connectedGatt.writeDescriptor(cccd) &&
                    device.connectedGatt.setCharacteristicNotification(characteristic, false);
        } else {
            return false;
        }
    }

    public int getCharacteristicInstanceId(BluetoothGattCharacteristic characteristic) {
        return characteristic.getInstanceId();
    }

    public String getCharacteristicUuid(BluetoothGattCharacteristic characteristic) {
        return characteristic.getUuid().toString();
    }

    public int getCharacteristicProperties(BluetoothGattCharacteristic characteristic) {
        return characteristic.getProperties();
    }

    public List<BluetoothGattDescriptor> getCharacteristicDescriptors(BluetoothGattCharacteristic characteristic) {
        return characteristic.getDescriptors();
    }

    public synchronized int getDescriptorId(BleDevice device, BluetoothGattDescriptor descriptor) {
        return device.getDescriptorId(descriptor);
    }

    public String getDescriptorUuid(BluetoothGattDescriptor descriptor) {
        return descriptor.getUuid().toString();
    }

    @SuppressLint("MissingPermission")
    public boolean requestReadDescriptor(BleDevice device, BluetoothGattDescriptor descriptor) {
        return device.connectedGatt.readDescriptor(descriptor);
    }

    @SuppressLint("MissingPermission")
    public boolean requestWriteDescriptor(BleDevice device, BluetoothGattDescriptor descriptor, byte[] value) {
        descriptor.setValue(value);
        return device.connectedGatt.writeDescriptor(descriptor);
    }

    // After disconnecting from a device we will invalidate all gatt service,
    // characteristic and descriptor state. Since we maintain descriptor
    // IDs in Java we need to clear those...
    public void clearDeviceGattState(BleDevice device) {
        device.clearGattState();
    }

    private native void onCompanionSelectionEnded(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, boolean cancelled, String reason);
    private native void onCompanionDeviceSelect(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, BluetoothDevice device, String address, String name);
    private native void onScanResult(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, int callbackType, ScanResult result, String address);
    private native void onDeviceConnectionStateChange(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, boolean connected, int status);
    private native void onDeviceBondingStateChange(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int prevState, int newState);
    private native void onDeviceServicesDiscovered(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int status);
    private native void onDeviceReadRemoteRssi(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int rssi, int status);
    private native void onCharacteristicRead(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int characteristicInstanceId, byte[] value, int status);
    private native void onCharacteristicWrite(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int characteristicInstanceId, int status);
    private native void onCharacteristicChanged(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int serviceInstanceId, int characteristicInstanceId, byte[] value);
    private native void onDescriptorRead(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int descriptorId, byte[] value, int status);
    private native void onDescriptorWrite(
            @RustPrimitive(SESSION_HANDLE) long sessionHandle, long deviceHandle, int descriptorId, int status);
}
