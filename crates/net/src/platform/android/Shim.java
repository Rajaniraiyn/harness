package org.rustnet;

import android.content.Context;
import android.net.Network;
import android.net.http.ConnectionMigrationOptions;
import android.net.http.HttpEngine;
import android.net.http.HttpException;
import android.net.http.NetworkException;
import android.net.http.UploadDataProvider;
import android.net.http.UploadDataSink;
import android.net.http.UrlRequest;
import android.net.http.UrlResponseInfo;
import java.nio.ByteBuffer;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.concurrent.Executor;

/**
 * Java glue for android.net.http (HttpEngine, API 34+ / S Extensions 7):
 * every HttpEngine call lives here so javac checks it against android.jar;
 * Rust (crates/net/src/platform/android/xfer.rs) calls the static entry
 * points below and implements the native callbacks.
 *
 * Loading this class (or {@link Callback}) fails with NoClassDefFoundError
 * where android.net.http is missing; that is the only signal Rust treats as
 * "HttpEngine unavailable".
 */
public final class Shim {
    /** Advisory disk budget for QUIC / server properties (no HTTP bodies). */
    private static final long STORE_BYTES = 256 * 1024;

    private Shim() {}

    /**
     * One engine per distinct engine-level configuration (Rust keys and
     * caches them). {@code storagePath} must be owned by this engine alone.
     */
    public static HttpEngine engine(
            Context context,
            boolean brotli,
            boolean http2,
            boolean quic,
            String[] hintHosts,
            int[] hintPorts,
            String storagePath) {
        HttpEngine.Builder b =
                new HttpEngine.Builder(context)
                        .setEnableHttp2(http2)
                        .setEnableQuic(quic)
                        .setEnableBrotli(brotli);
        if (quic) {
            for (int i = 0; i < hintHosts.length && i < hintPorts.length; i++) {
                b.addQuicHint(hintHosts[i], hintPorts[i], hintPorts[i]);
            }
            // Wi-Fi <-> cellular without a new handshake.
            b.setConnectionMigrationOptions(
                    new ConnectionMigrationOptions.Builder()
                            .setDefaultNetworkMigration(
                                    ConnectionMigrationOptions.MIGRATION_OPTION_ENABLED)
                            .setPathDegradationMigration(
                                    ConnectionMigrationOptions.MIGRATION_OPTION_ENABLED)
                            .build());
        }
        if (storagePath != null) {
            b.setStoragePath(storagePath)
                    .setEnableHttpCache(HttpEngine.Builder.HTTP_CACHE_DISK_NO_HTTP, STORE_BYTES);
        }
        return b.build();
    }

    /**
     * Builds (does not start) one request. {@code headers} is a flat
     * name/value array; {@code priority < 0} keeps the engine default.
     */
    public static UrlRequest request(
            HttpEngine engine,
            Executor executor,
            Callback callback,
            String url,
            String method,
            String[] headers,
            byte[] body,
            int priority,
            boolean tagged,
            int tag,
            Network network) {
        UrlRequest.Builder b =
                engine.newUrlRequestBuilder(url, executor, callback).setHttpMethod(method);
        for (int i = 0; i + 1 < headers.length; i += 2) {
            b.addHeader(headers[i], headers[i + 1]);
        }
        if (priority >= 0) b.setPriority(priority);
        if (tagged) b.setTrafficStatsTag(tag);
        if (network != null) b.bindToNetwork(network);
        if (body != null) b.setUploadDataProvider(new Upload(body), executor);
        return b.build();
    }

    /**
     * Forwards UrlRequest events to Rust. {@code ptr} is a Rust lease released
     * by exactly one terminal native call (nOnSuccess / nOnFailure /
     * nOnCanceled).
     */
    public static final class Callback implements UrlRequest.Callback {
        /** Read buffer when the body length is unknown (Cronet's usual size). */
        private static final int BUFFER = 32 * 1024;
        /** Read buffer cap for a known long body: fewer read callbacks. */
        private static final int MAX_BUFFER = 128 * 1024;

        private final long ptr;
        /** HEAD: no body whatever the headers say. */
        private final boolean bodyless;
        private final Object lock = new Object();
        private boolean paused;
        private UrlRequest parkedRequest;
        private ByteBuffer parkedBuffer;

        public Callback(long ptr, boolean bodyless) {
            this.ptr = ptr;
            this.bodyless = bodyless;
        }

        /** Level-triggered flow control from Rust; callable from any thread. */
        public void setPaused(boolean value) {
            UrlRequest r;
            ByteBuffer b;
            synchronized (lock) {
                paused = value;
                if (value || parkedRequest == null) return;
                r = parkedRequest;
                b = parkedBuffer;
                parkedRequest = null;
                parkedBuffer = null;
            }
            r.read(b);
        }

        private void readNext(UrlRequest r, ByteBuffer b) {
            synchronized (lock) {
                if (paused) {
                    parkedRequest = r;
                    parkedBuffer = b;
                    return;
                }
            }
            r.read(b);
        }

        /** Flat name/value array of the response headers, in wire order. */
        private static String[] headers(UrlResponseInfo i) {
            List<Map.Entry<String, String>> list = i.getHeaders().getAsList();
            String[] out = new String[list.size() * 2];
            int n = 0;
            for (Map.Entry<String, String> h : list) {
                if (h.getKey() == null || h.getValue() == null) continue;
                out[n++] = h.getKey();
                out[n++] = h.getValue();
            }
            return n == out.length ? out : Arrays.copyOf(out, n);
        }

        /**
         * Read buffer size for the body: an identity body's Content-Length (a
         * tiny or empty response never allocates 32 KiB, a long one takes
         * fewer callbacks), else {@link #BUFFER}.
         */
        private int bufferSize(UrlResponseInfo i) {
            int status = i.getHttpStatusCode();
            if (bodyless || status == 204 || status == 304) return 1;
            long length = -1;
            for (Map.Entry<String, String> h : i.getHeaders().getAsList()) {
                String k = h.getKey();
                String v = h.getValue();
                if (k == null || v == null) continue;
                if (k.equalsIgnoreCase("Content-Encoding") && !v.trim().equalsIgnoreCase("identity")) {
                    return BUFFER; // decoded size unknown
                }
                if (k.equalsIgnoreCase("Content-Length")) {
                    try {
                        length = Long.parseLong(v.trim());
                    } catch (NumberFormatException e) {
                        length = -1;
                    }
                }
            }
            if (length < 0) return BUFFER;
            return (int) Math.max(1, Math.min(length, MAX_BUFFER));
        }

        @Override
        public void onRedirectReceived(UrlRequest r, UrlResponseInfo i, String newUrl) {
            // Rust applies the shared redirect policy (hops, method, credentials, cookies).
            if (nOnRedirect(ptr, i.getUrl(), i.getHttpStatusCode(), headers(i), i.getNegotiatedProtocol(), newUrl)) {
                r.followRedirect();
            } else {
                r.cancel(); // stop / re-issue / too many: nOnCanceled settles it
            }
        }

        @Override
        public void onResponseStarted(UrlRequest r, UrlResponseInfo i) {
            nOnResponse(ptr, i.getUrl(), i.getHttpStatusCode(), headers(i), i.getNegotiatedProtocol());
            readNext(r, ByteBuffer.allocateDirect(bufferSize(i)));
        }

        @Override
        public void onReadCompleted(UrlRequest r, UrlResponseInfo i, ByteBuffer b) {
            b.flip();
            if (!nOnBody(ptr, b, b.remaining())) {
                r.cancel(); // consumer gone or over its buffer limit
                return;
            }
            b.clear();
            readNext(r, b);
        }

        @Override
        public void onSucceeded(UrlRequest r, UrlResponseInfo i) {
            nOnSuccess(ptr);
        }

        @Override
        public void onFailed(UrlRequest r, UrlResponseInfo i, HttpException e) {
            int code = e instanceof NetworkException ? ((NetworkException) e).getErrorCode() : -1;
            String message = e != null && e.getMessage() != null ? e.getMessage() : "request failed";
            nOnFailure(ptr, code, message);
        }

        @Override
        public void onCanceled(UrlRequest r, UrlResponseInfo i) {
            nOnCanceled(ptr);
        }

        /** {@code true} = follow natively; {@code false} = cancel. */
        private static native boolean nOnRedirect(
                long ptr, String url, int status, String[] headers, String protocol, String newUrl);

        private static native void nOnResponse(
                long ptr, String url, int status, String[] headers, String protocol);

        private static native boolean nOnBody(long ptr, ByteBuffer buf, int len);

        private static native void nOnSuccess(long ptr);

        /** {@code code}: NetworkException.getErrorCode(), or -1. */
        private static native void nOnFailure(long ptr, int code, String message);

        private static native void nOnCanceled(long ptr);
    }

    /** Fixed in-memory request body (rewindable for redirects / retries). */
    static final class Upload extends UploadDataProvider {
        private final byte[] data;
        private int offset;

        Upload(byte[] data) {
            this.data = data;
        }

        @Override
        public long getLength() {
            return data.length;
        }

        @Override
        public void read(UploadDataSink sink, ByteBuffer buffer) {
            int n = Math.min(buffer.remaining(), data.length - offset);
            buffer.put(data, offset, n);
            offset += n;
            sink.onReadSucceeded(false);
        }

        @Override
        public void rewind(UploadDataSink sink) {
            offset = 0;
            sink.onRewindSucceeded();
        }
    }
}
