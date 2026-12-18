package org.infinite.assets;

import android.content.Context;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.atomic.AtomicLong;

/** Android 7+ binding. Open, read and close from an I/O worker. */
public final class NativeAssets implements AutoCloseable {
    static { System.loadLibrary("infinite_native_assets"); }
    private final AtomicLong handle;
    private final ConnectivityManager cm;
    private volatile boolean foreground;
    private volatile boolean unmetered;
    private boolean registered;
    private final ConnectivityManager.NetworkCallback network = new ConnectivityManager.NetworkCallback() {
        @Override public void onAvailable(Network n) { restrict(); }
        @Override public void onLost(Network n) { restrict(); }
        @Override public void onCapabilitiesChanged(Network n, NetworkCapabilities caps) {
            if (caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)
                    || !(caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)
                        || caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET))
                    || !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
                    || !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
                restrict();
            } else {
                unmetered = true;
            }
        }
    };

    /** Only trusted app configuration may select the origins and pack path. */
    public NativeAssets(Context context, byte[] configJson) {
        cm = (ConnectivityManager) context.getApplicationContext().getSystemService(Context.CONNECTIVITY_SERVICE);
        handle = new AtomicLong(open(configJson));
        if (handle.get() == 0) throw new IllegalStateException("Could not verify asset release");
        if (cm != null) {
            try {
                cm.registerDefaultNetworkCallback(network);
                registered = true;
            } catch (RuntimeException unavailable) {
                restrict();
            }
        }
    }
    private synchronized void restrict() {
        unmetered = false;
        sample(handle.get(), 4, 0, 0, 0, 0);
    }
    /** Call from the game's foreground/background callbacks. */
    public synchronized void foreground(boolean active) {
        foreground = active;
        if (!active) sample(handle.get(),0,0,0,0,0);
    }
    /** Both permissions are initially off. */
    public void allowPeers(boolean receive, boolean upload) {
        consent(handle.get(), receive ? 1 : 0, upload ? 1 : 0);
    }
    /** Call on combat and network events and every 100–250 ms in play. */
    public synchronized void observe(boolean connected, boolean combat, boolean stalled,
                        int rttMs, int jitterMs, int frameMs, int queueBytes) {
        int flags = (foreground ? 1 : 0) | (connected ? 2 : 0) | (unmetered ? 0 : 4)
                | (combat ? 8 : 0) | (stalled ? 16 : 0);
        sample(handle.get(),flags,rttMs,jitterMs,frameMs,queueBytes);
    }
    public void mapActivated(int milliseconds) { mapLoaded(handle.get(),milliseconds); }
    public int length(String path) { return size(handle.get(),path.getBytes(StandardCharsets.UTF_8)); }
    /** Up to 8 MiB per call. Returns null on failure. */
    public byte[] load(String path, int offset, int count) {
        return read(handle.get(),path.getBytes(StandardCharsets.UTF_8),offset,count);
    }
    /** UTF-8 fault report for the user-initiated support/share action. */
    public byte[] incidentBundle() { return incidents(handle.get()); }
    private static native byte[] incidents(long id);
    public byte[] statistics() { return status(handle.get()); }
    @Override public void close() {
        long id = handle.getAndSet(0);
        if (id == 0) return;
        try { if (registered) cm.unregisterNetworkCallback(network); }
        finally { close(id); }
    }
    private static native long open(byte[] data);
    private static native void consent(long id,int receive,int share);
    private static native void sample(long id,int flags,int rtt,int jitter,int frame,int queue);
    private static native void mapLoaded(long id,int milliseconds);
    private static native int size(long id,byte[] path);
    private static native byte[] read(long id,byte[] path,int offset,int count);
    private static native byte[] status(long id);
    private static native void close(long id);
}
