package io.github.bluey_project.bluey;

import android.Manifest;
import android.app.Activity;
import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;

import java.util.ArrayList;
import java.util.concurrent.atomic.AtomicReference;

/** Optional permission requests for a single foreground Activity. */
public final class BlePermissions {
    public static final int REQUEST_CODE = 0x4259;

    // Each index corresponds to a bit in Rust's AndroidPermission.
    private static final String[] NAMES = {
        Manifest.permission.BLUETOOTH_SCAN,
        Manifest.permission.BLUETOOTH_CONNECT,
        Manifest.permission.ACCESS_COARSE_LOCATION,
        Manifest.permission.ACCESS_FINE_LOCATION,
    };
    private static final AtomicReference<Request> pending = new AtomicReference<>();

    private static final class Request {
        final BleSession session;
        final int mask;
        Request(BleSession session, int mask) {
            this.session = session;
            this.mask = mask;
        }
    }

    private BlePermissions() {}

    static PackageInfo manifest(Activity host) {
        try {
            return host.getPackageManager().getPackageInfo(
                    host.getPackageName(), PackageManager.GET_PERMISSIONS);
        } catch (PackageManager.NameNotFoundException e) {
            throw new IllegalStateException(e);
        }
    }

    static int declared(PackageInfo info) {
        int mask = 0;
        if (info.requestedPermissions != null) {
            for (String permission : info.requestedPermissions) {
                for (int i = 0; i < NAMES.length; i++) {
                    if (NAMES[i].equals(permission)) mask |= 1 << i;
                }
            }
        }
        return mask;
    }

    static boolean scanRequiresLocation(PackageInfo info) {
        if (info.requestedPermissions != null) {
            for (int i = 0; i < info.requestedPermissions.length; i++) {
                if (Manifest.permission.BLUETOOTH_SCAN.equals(info.requestedPermissions[i])) {
                    return (info.requestedPermissionsFlags[i] &
                            PackageInfo.REQUESTED_PERMISSION_NEVER_FOR_LOCATION) == 0;
                }
            }
        }
        return true;
    }

    // Low byte: grants. Second byte: shouldShowRequestPermissionRationale.
    static int state(Activity host, int declared) {
        int state = 0;
        for (int i = 0; i < NAMES.length; i++) {
            if ((declared & (1 << i)) == 0) continue;
            if (host.checkSelfPermission(NAMES[i]) == PackageManager.PERMISSION_GRANTED) {
                state |= 1 << i;
            } else if (host.shouldShowRequestPermissionRationale(NAMES[i])) {
                state |= 1 << (8 + i);
            }
        }
        return state;
    }

    static void detach(BleSession session) {
        Request request = pending.get();
        if (request != null && request.session == session) pending.compareAndSet(request, null);
    }

    static boolean request(BleSession session, Activity host, int mask) {
        Request request = new Request(session, mask);
        if (!pending.compareAndSet(null, request)) return false;
        host.runOnUiThread(() -> {
            if (pending.get() != request) return;
            try {
                if (host.isFinishing() || host.isDestroyed()) {
                    finish(request, false, true);
                    return;
                }
                ArrayList<String> missing = new ArrayList<>();
                for (int i = 0; i < NAMES.length; i++) {
                    if ((mask & (1 << i)) != 0 &&
                            host.checkSelfPermission(NAMES[i]) != PackageManager.PERMISSION_GRANTED) {
                        missing.add(NAMES[i]);
                    }
                }
                if (missing.isEmpty()) {
                    finish(request, false, false);
                    return;
                }
                // Android requires both location permissions in a precision upgrade.
                if (missing.contains(Manifest.permission.ACCESS_FINE_LOCATION) &&
                        !missing.contains(Manifest.permission.ACCESS_COARSE_LOCATION)) {
                    missing.add(Manifest.permission.ACCESS_COARSE_LOCATION);
                }
                host.requestPermissions(missing.toArray(new String[0]), REQUEST_CODE);
            } catch (RuntimeException e) {
                finish(request, false, true);
            }
        });
        return true;
    }

    private static void finish(Request request, boolean cancelled, boolean failed) {
        if (pending.compareAndSet(request, null)) {
            request.session.reportPermissions(request.mask, cancelled, failed);
        }
    }

    /** Forward the Activity callback here. Unrelated requests return false. */
    public static boolean onRequestPermissionsResult(Activity host, int code,
            String[] permissions, int[] grantResults) {
        Request request = pending.get();
        if (code != REQUEST_CODE || request == null || request.session.context() != host) {
            return false;
        }
        // Recheck each original permission, including any already granted.
        finish(request, grantResults.length == 0, permissions.length != grantResults.length);
        return true;
    }
}
