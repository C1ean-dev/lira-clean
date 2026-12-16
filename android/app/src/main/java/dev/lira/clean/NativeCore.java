package dev.lira.clean;

final class NativeCore {
    static { System.loadLibrary("lira_android"); }
    private NativeCore() {}
    // The JNI JObject signature is java.lang.Object. Callers supply the
    // application Context, retained by Rust for Android's DNS integration.
    static native String start(Object application, String profilePath, String fixtureCatalog, int h264, int liveForwarding);
    static native String request(String json);
    static native void stop();
    static native void capture(short[] pcm);
    static native short[] playback();
    static native byte[] picture(String id, int detail);
    static native void keyframe(String id);
    // Frame de tela da sala compat: cabeçalho de 5 bytes
    // (largura/altura u16 BE + keyframe) + H.264 Annex-B, ou null.
    static native byte[] compat_picture();
    // Frame H.264 Annex-B do encoder do aparelho. Fonte: 0=tela na
    // chamada Clean, 1=tela na sala compat, 2=câmera compat,
    // 3=câmera na chamada Clean.
    static native void push_video_frame(byte[] frame, int keyframe, int width, int height, int source);
}
