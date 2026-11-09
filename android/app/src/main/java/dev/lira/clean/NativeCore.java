package dev.lira.clean;

final class NativeCore {
    static { System.loadLibrary("lira_android"); }
    private NativeCore() {}
    // The JNI JObject signature is java.lang.Object. Callers supply the
    // application Context, retained by Rust for Android's DNS integration.
    static native String start(Object application, String profilePath, String fixtureCatalog);
    static native String request(String json);
    static native void stop();
    static native void capture(short[] pcm);
    static native short[] playback();
    static native byte[] picture(String id);
}
