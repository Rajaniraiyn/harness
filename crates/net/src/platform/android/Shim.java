package org.rustnet;

import java.nio.ByteBuffer;
import java.util.List;
import java.util.Map;

/** Abstract Callback / UploadDataProvider only — rest is Rust JNI. */
public final class Shim {
    private Shim() {}

    public static final class HeCallback extends android.net.http.UrlRequest.Callback {
        final long p;
        final boolean redir;

        public HeCallback(long ptr, boolean follow) {
            p = ptr;
            redir = follow;
        }

        @Override
        public void onRedirectReceived(
                android.net.http.UrlRequest r, android.net.http.UrlResponseInfo i, String u) {
            if (redir) r.followRedirect();
            else {
                // Cancel only — onCanceled owns the single terminal nOnFailure reclaim.
                r.cancel();
            }
        }

        @Override
        public void onResponseStarted(
                android.net.http.UrlRequest r, android.net.http.UrlResponseInfo i) {
            nOnStatus(p, i.getHttpStatusCode());
            hdr(p, i.getHeaders().getAsMap());
            nOnHeadersDone(p);
            r.read(ByteBuffer.allocateDirect(1 << 16));
        }

        @Override
        public void onReadCompleted(
                android.net.http.UrlRequest r, android.net.http.UrlResponseInfo i, ByteBuffer b) {
            nOnBody(p, b);
            b.clear();
            r.read(b);
        }

        @Override
        public void onSucceeded(android.net.http.UrlRequest r, android.net.http.UrlResponseInfo i) {
            nOnSuccess(p);
        }

        @Override
        public void onFailed(
                android.net.http.UrlRequest r,
                android.net.http.UrlResponseInfo i,
                android.net.http.HttpException e) {
            nOnFailure(p, e != null ? e.getMessage() : "failed");
        }

        @Override
        public void onCanceled(android.net.http.UrlRequest r, android.net.http.UrlResponseInfo i) {
            nOnFailure(p, "canceled");
        }

        private static native void nOnStatus(long ptr, int code);

        private static native void nOnHeader(long ptr, String name, String value);

        private static native void nOnHeadersDone(long ptr);

        private static native void nOnBody(long ptr, ByteBuffer buf);

        private static native void nOnSuccess(long ptr);

        private static native void nOnFailure(long ptr, String message);

        static void hdr(long ptr, Map<String, List<String>> m) {
            if (m == null) return;
            for (Map.Entry<String, List<String>> e : m.entrySet()) {
                if (e.getKey() == null || e.getValue() == null) continue;
                for (String v : e.getValue()) if (v != null) nOnHeader(ptr, e.getKey(), v);
            }
        }
    }

    public static final class CrCallback extends org.chromium.net.UrlRequest.Callback {
        final long p;
        final boolean redir;

        public CrCallback(long ptr, boolean follow) {
            p = ptr;
            redir = follow;
        }

        @Override
        public void onRedirectReceived(
                org.chromium.net.UrlRequest r, org.chromium.net.UrlResponseInfo i, String u) {
            if (redir) r.followRedirect();
            else {
                // Cancel only — onCanceled owns the single terminal nOnFailure reclaim.
                r.cancel();
            }
        }

        @Override
        public void onResponseStarted(
                org.chromium.net.UrlRequest r, org.chromium.net.UrlResponseInfo i) {
            nOnStatus(p, i.getHttpStatusCode());
            hdr(p, i.getAllHeaders());
            nOnHeadersDone(p);
            r.read(ByteBuffer.allocateDirect(1 << 16));
        }

        @Override
        public void onReadCompleted(
                org.chromium.net.UrlRequest r, org.chromium.net.UrlResponseInfo i, ByteBuffer b) {
            nOnBody(p, b);
            b.clear();
            r.read(b);
        }

        @Override
        public void onSucceeded(org.chromium.net.UrlRequest r, org.chromium.net.UrlResponseInfo i) {
            nOnSuccess(p);
        }

        @Override
        public void onFailed(
                org.chromium.net.UrlRequest r,
                org.chromium.net.UrlResponseInfo i,
                org.chromium.net.CronetException e) {
            nOnFailure(p, e != null ? e.getMessage() : "failed");
        }

        @Override
        public void onCanceled(org.chromium.net.UrlRequest r, org.chromium.net.UrlResponseInfo i) {
            nOnFailure(p, "canceled");
        }

        private static native void nOnStatus(long ptr, int code);

        private static native void nOnHeader(long ptr, String name, String value);

        private static native void nOnHeadersDone(long ptr);

        private static native void nOnBody(long ptr, ByteBuffer buf);

        private static native void nOnSuccess(long ptr);

        private static native void nOnFailure(long ptr, String message);

        static void hdr(long ptr, Map<String, List<String>> m) {
            if (m == null) return;
            for (Map.Entry<String, List<String>> e : m.entrySet()) {
                if (e.getKey() == null || e.getValue() == null) continue;
                for (String v : e.getValue()) if (v != null) nOnHeader(ptr, e.getKey(), v);
            }
        }
    }

    public static final class HeUpload extends android.net.http.UploadDataProvider {
        final byte[] d;
        int o;

        public HeUpload(byte[] data) {
            d = data != null ? data : new byte[0];
        }

        @Override
        public long getLength() {
            return d.length;
        }

        @Override
        public void read(android.net.http.UploadDataSink s, ByteBuffer b) {
            int n = Math.min(b.remaining(), d.length - o);
            if (n > 0) {
                b.put(d, o, n);
                o += n;
            }
            s.onReadSucceeded(false);
        }

        @Override
        public void rewind(android.net.http.UploadDataSink s) {
            o = 0;
            s.onRewindSucceeded();
        }
    }

    public static final class CrUpload extends org.chromium.net.UploadDataProvider {
        final byte[] d;
        int o;

        public CrUpload(byte[] data) {
            d = data != null ? data : new byte[0];
        }

        @Override
        public long getLength() {
            return d.length;
        }

        @Override
        public void read(org.chromium.net.UploadDataSink s, ByteBuffer b) {
            int n = Math.min(b.remaining(), d.length - o);
            if (n > 0) {
                b.put(d, o, n);
                o += n;
            }
            s.onReadSucceeded(false);
        }

        @Override
        public void rewind(org.chromium.net.UploadDataSink s) {
            o = 0;
            s.onRewindSucceeded();
        }
    }
}
