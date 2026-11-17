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
        private static final int BUFFER = 32 * 1024;

        private final long ptr;
        private final boolean follow;
        private final Object lock = new Object();
        private boolean paused;
        private boolean stoppedAtRedirect;
        private UrlRequest parkedRequest;
        private ByteBuffer parkedBuffer;

        public Callback(long ptr, boolean follow) {
            this.ptr = ptr;
            this.follow = follow;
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

        private void head(UrlResponseInfo i) {
            nOnStatus(ptr, i.getHttpStatusCode());
            List<Map.Entry<String, String>> headers = i.getHeaders().getAsList();
            for (Map.Entry<String, String> h : headers) {
                if (h.getKey() != null && h.getValue() != null) {
                    nOnHeader(ptr, h.getKey(), h.getValue());
                }
            }
            nOnHeadersDone(ptr, i.getNegotiatedProtocol());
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
            head(i);
            readNext(r, ByteBuffer.allocateDirect(BUFFER));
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
