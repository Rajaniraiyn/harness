package org.rustnet;

import android.content.Context;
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
 * Java glue for android.net.http (HttpEngine, API 34 / S Extensions 7): every
 * HttpEngine call lives here so javac checks it against android.jar; Rust
 * (crates/net/src/android) calls the static entry points below and implements
 * the native callbacks.
 *
 * Loading this class (or {@link Callback}) fails with NoClassDefFoundError
 * where android.net.http is missing; that is the only signal Rust treats as
 * "HttpEngine unavailable".
 */
public final class Shim {
    private Shim() {}

    /** The process's one engine: HTTP/2 and QUIC with migration, Brotli, memory only. */
    public static HttpEngine engine(Context context) {
        return new HttpEngine.Builder(context)
                .setEnableHttp2(true)
                .setEnableQuic(true)
                .setEnableBrotli(true)
                .setConnectionMigrationOptions(
                        new ConnectionMigrationOptions.Builder()
                                .setDefaultNetworkMigration(
                                        ConnectionMigrationOptions.MIGRATION_OPTION_ENABLED)
                                .setPathDegradationMigration(
                                        ConnectionMigrationOptions.MIGRATION_OPTION_ENABLED)
                                .build())
                .build();
    }

    /**
     * Shuts the engine down on the app's executor: {@code shutdown} blocks until
     * the engine's resources are released and must not run on its network thread.
     */
    public static void shutdown(HttpEngine engine, Executor executor) {
        executor.execute(engine::shutdown);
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
            int tag) {
        UrlRequest.Builder b =
                engine.newUrlRequestBuilder(url, executor, callback).setHttpMethod(method);
        boolean typed = false;
        for (int i = 0; i + 1 < headers.length; i += 2) {
            b.addHeader(headers[i], headers[i + 1]);
            typed |= headers[i].equalsIgnoreCase("Content-Type");
        }
        if (priority >= 0) b.setPriority(priority);
        if (tagged) b.setTrafficStatsTag(tag);
        if (body != null) {
            // The engine refuses a body without a type.
            if (!typed) b.addHeader("Content-Type", "application/octet-stream");
            b.setUploadDataProvider(new Upload(body), executor);
        }
        UrlRequest request = b.build();
        callback.request = request;
        return request;
    }

    /**
     * Forwards UrlRequest events to Rust. {@code ptr} is a Rust lease released
     * by exactly one terminal native call (nOnSuccess / nOnFailure /
     * nOnCanceled). One read is outstanding at a time: the next one is issued
     * from {@link #onReadCompleted} while Rust has room, else by {@link #resume}.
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
        /** A terminal native call ran: ptr is no longer valid. Guarded by lock. */
        private boolean done;
        /** Set by {@link Shim#request} before the request starts. */
        volatile UrlRequest request;
        private volatile ByteBuffer buffer;

        public Callback(long ptr, boolean bodyless) {
            this.ptr = ptr;
            this.bodyless = bodyless;
        }

        /** Reads on after Rust stopped: callable from any thread, once per stop. */
        public void resume() {
            request.read(buffer);
        }

        /** Cancels the request: callable from any thread. */
        public void cancel() {
            request.cancel();
        }

        /**
         * Upcalls into Rust are serialized with the terminal one: a multi-threaded executor may
         * run a cancellation while a read callback is still delivering, and the terminal call
         * frees what ptr leases.
         */
        private boolean response(UrlResponseInfo i, boolean redirect) {
            synchronized (lock) {
                return !done
                        && nOnResponse(
                                ptr, i.getHttpStatusCode(), headers(i), i.getNegotiatedProtocol(), redirect);
            }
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
            // The client owns redirects: hand over the 3xx and stop here.
            response(i, true);
            r.cancel();
        }

        @Override
        public void onResponseStarted(UrlRequest r, UrlResponseInfo i) {
            if (!response(i, false)) {
                r.cancel(); // an unusable head: nOnCanceled settles it
                return;
            }
            ByteBuffer b = ByteBuffer.allocateDirect(bufferSize(i));
            buffer = b;
            r.read(b);
        }

        @Override
        public void onReadCompleted(UrlRequest r, UrlResponseInfo i, ByteBuffer b) {
            // Cleared before Rust can stop: a resume reads into this buffer at once.
            int n = b.position();
            b.clear();
            boolean more;
            synchronized (lock) {
                more = !done && nOnBody(ptr, b, n);
            }
            if (more) r.read(b);
        }

        @Override
        public void onSucceeded(UrlRequest r, UrlResponseInfo i) {
            synchronized (lock) {
                done = true;
                nOnSuccess(ptr);
            }
        }

        @Override
        public void onFailed(UrlRequest r, UrlResponseInfo i, HttpException e) {
            int code = e instanceof NetworkException ? ((NetworkException) e).getErrorCode() : -1;
            String message = e != null && e.getMessage() != null ? e.getMessage() : "";
            synchronized (lock) {
                done = true;
                nOnFailure(ptr, code, message);
            }
        }

        @Override
        public void onCanceled(UrlRequest r, UrlResponseInfo i) {
            synchronized (lock) {
                done = true;
                nOnCanceled(ptr);
            }
        }

        /**
         * The head; {@code redirect}: a 3xx the engine would follow, which Rust ends here.
         * {@code false} = cancel the request.
         */
        private static native boolean nOnResponse(
                long ptr, int status, String[] headers, String protocol, boolean redirect);

        /** {@code true} = read on; {@code false} = Rust stopped (resume) or the consumer is gone. */
        private static native boolean nOnBody(long ptr, ByteBuffer buf, int len);

        private static native void nOnSuccess(long ptr);

        /** {@code code}: NetworkException.getErrorCode(), or -1. */
        private static native void nOnFailure(long ptr, int code, String message);

        private static native void nOnCanceled(long ptr);
    }

    /** Fixed in-memory request body (rewindable for retries). */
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
