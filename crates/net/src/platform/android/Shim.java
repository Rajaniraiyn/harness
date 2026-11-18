package org.rustnet;

import android.net.http.HttpException;
import android.net.http.UploadDataProvider;
import android.net.http.UploadDataSink;
import android.net.http.UrlRequest;
import android.net.http.UrlResponseInfo;
import java.nio.ByteBuffer;
import java.util.List;
import java.util.Map;

/**
 * Minimal Java glue for android.net.http (HttpEngine, API 34+): the abstract
 * callback / upload classes cannot be implemented from JNI alone. Everything
 * else is driven from Rust (crates/net/src/platform/android/xfer.rs).
 *
 * Regenerate the dex with `mise run net-android-dex` (see build.rs).
 */
public final class Shim {
    private Shim() {}

    /**
     * Forwards UrlRequest events to Rust. {@code ptr} is a Rust lease released by
     * exactly one terminal native call (nOnSuccess / nOnFailure).
     */
    public static final class Callback extends UrlRequest.Callback {
        /** Read buffer when the body length is unknown (Cronet's usual size). */
        private static final int BUFFER = 32 * 1024;
        /** Read buffer cap for a known long body: fewer read callbacks. */
        private static final int MAX_BUFFER = 128 * 1024;

        private final long ptr;
        private final boolean follow;
        /** HEAD: no body whatever the headers say. */
        private final boolean bodyless;
        private final Object lock = new Object();
        private boolean paused;
        private boolean stoppedAtRedirect;
        private UrlRequest parkedRequest;
        private ByteBuffer parkedBuffer;

        public Callback(long ptr, boolean follow, boolean bodyless) {
            this.ptr = ptr;
            this.follow = follow;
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

        /**
         * Delivers the head; returns the read buffer size for its body: an
         * identity body's Content-Length (a tiny or empty response never
         * allocates 32 KiB, a long one takes fewer callbacks), else
         * {@link #BUFFER}.
         */
        private int head(UrlResponseInfo i) {
            nOnStatus(ptr, i.getHttpStatusCode());
            long length = -1;
            boolean encoded = false;
            List<Map.Entry<String, String>> headers = i.getHeaders().getAsList();
            for (Map.Entry<String, String> h : headers) {
                String k = h.getKey();
                String v = h.getValue();
                if (k == null || v == null) continue;
                nOnHeader(ptr, k, v);
                if (k.equalsIgnoreCase("Content-Length")) {
                    try {
                        length = Long.parseLong(v.trim());
                    } catch (NumberFormatException e) {
                        length = -1;
                    }
                } else if (k.equalsIgnoreCase("Content-Encoding") && !v.trim().equalsIgnoreCase("identity")) {
                    encoded = true; // decoded size unknown
                }
            }
            nOnHeadersDone(ptr, i.getNegotiatedProtocol());
            int status = i.getHttpStatusCode();
            if (bodyless || status == 204 || status == 304) return 1;
            if (encoded || length < 0) return BUFFER;
            return (int) Math.max(1, Math.min(length, MAX_BUFFER));
        }

        @Override
        public void onRedirectReceived(UrlRequest r, UrlResponseInfo i, String newUrl) {
            if (follow) {
                r.followRedirect();
                return;
            }
            // Report the 3xx itself as the response; onCanceled then ends it cleanly.
            stoppedAtRedirect = true;
            head(i);
            r.cancel();
        }

        @Override
        public void onResponseStarted(UrlRequest r, UrlResponseInfo i) {
            readNext(r, ByteBuffer.allocateDirect(head(i)));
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
            nOnFailure(ptr, e != null && e.getMessage() != null ? e.getMessage() : "request failed");
        }

        @Override
        public void onCanceled(UrlRequest r, UrlResponseInfo i) {
            if (stoppedAtRedirect) nOnSuccess(ptr);
            else nOnFailure(ptr, null);
        }

        private static native void nOnStatus(long ptr, int code);

        private static native void nOnHeader(long ptr, String name, String value);

        private static native void nOnHeadersDone(long ptr, String protocol);

        private static native boolean nOnBody(long ptr, ByteBuffer buf, int len);

        private static native void nOnSuccess(long ptr);

        /** {@code message == null} means cancelled. */
        private static native void nOnFailure(long ptr, String message);
    }

    /** Fixed in-memory request body (rewindable for redirects / retries). */
    public static final class Upload extends UploadDataProvider {
        private final byte[] data;
        private int offset;

        public Upload(byte[] data) {
            this.data = data != null ? data : new byte[0];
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
