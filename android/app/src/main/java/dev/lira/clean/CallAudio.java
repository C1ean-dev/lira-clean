package dev.lira.clean;

import android.content.Context;
import android.media.*;
import android.media.audiofx.AcousticEchoCanceler;
import android.media.audiofx.NoiseSuppressor;
import android.os.Process;
import org.json.JSONObject;

/** Android devices only. The codec and encrypted transport remain in Rust. */
final class CallAudio {
    private static volatile CallAudio current;
    private static volatile String failure;
    private volatile boolean running = true, microphone;
    private AudioRecord recorder;
    private AudioTrack player;
    private AcousticEchoCanceler echo;
    private NoiseSuppressor noise;
    private final AudioManager manager;
    private final int previousMode;
    private final boolean previousSpeaker;
    private final AudioFocusRequest focus;
    private final boolean fixture;
    private Thread capture, playback;
    private String group;

    static synchronized void start(Context context, String group, boolean fixture) {
        if (current != null) return;
        failure = null;
        CallAudio audio = new CallAudio(context.getApplicationContext(), group, fixture);
        current = audio;
        try { audio.begin(context.getApplicationContext()); }
        catch (RuntimeException error) { current = null; audio.close(); throw error; }
    }
    static synchronized void stop() { CallAudio old = current; current = null; if (old != null) old.close(); }
    static void microphone(boolean enabled) { CallAudio audio = current; if (audio != null) audio.microphone = enabled; }
    static boolean isRunning() { CallAudio audio = current; return audio != null && audio.running; }
    static boolean usesTestAudio() { CallAudio audio = current; return audio != null && audio.fixture && audio.recorder == null && audio.player == null; }
    static String takeFailure() { String message = failure; failure = null; return message; }

    private CallAudio(Context context, String group, boolean fixture) {
        this.group = group; this.fixture = fixture;
        manager = context.getSystemService(AudioManager.class);
        previousMode = manager.getMode(); previousSpeaker = manager.isSpeakerphoneOn();
        focus = new AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
                .setAudioAttributes(new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION).setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
                .setOnAudioFocusChangeListener(change -> {
                    if (change == AudioManager.AUDIOFOCUS_LOSS || change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) fail("A chamada perdeu o acesso ao áudio.");
                }).build();
    }
    private void begin(Context context) {
        if (!fixture) {
            if (context.checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) throw new SecurityException("Permissão do microfone ausente.");
            if (manager.requestAudioFocus(focus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED) throw new IllegalStateException("Áudio em uso por outro aplicativo.");
            manager.setMode(AudioManager.MODE_IN_COMMUNICATION);
            manager.setSpeakerphoneOn(false);
            int input = AudioRecord.getMinBufferSize(48000, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT);
            int output = AudioTrack.getMinBufferSize(48000, AudioFormat.CHANNEL_OUT_MONO, AudioFormat.ENCODING_PCM_16BIT);
            if (input <= 0 || output <= 0) throw new IllegalStateException("Este aparelho não oferece áudio de chamada a 48 kHz.");
            recorder = new AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION, 48000, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT, Math.max(input, 3840));
            player = new AudioTrack.Builder().setAudioAttributes(new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION).setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
                    .setAudioFormat(new AudioFormat.Builder().setSampleRate(48000).setChannelMask(AudioFormat.CHANNEL_OUT_MONO).setEncoding(AudioFormat.ENCODING_PCM_16BIT).build())
                    .setBufferSizeInBytes(Math.max(output, 3840)).setTransferMode(AudioTrack.MODE_STREAM).build();
            if (recorder.getState() != AudioRecord.STATE_INITIALIZED || player.getState() != AudioTrack.STATE_INITIALIZED) throw new IllegalStateException("Não foi possível abrir os dispositivos de áudio.");
            if (AcousticEchoCanceler.isAvailable()) { echo = AcousticEchoCanceler.create(recorder.getAudioSessionId()); if (echo != null) echo.setEnabled(true); }
            if (NoiseSuppressor.isAvailable()) { noise = NoiseSuppressor.create(recorder.getAudioSessionId()); if (noise != null) noise.setEnabled(true); }
            recorder.startRecording(); player.play();
        }
        capture = new Thread(() -> {
            Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO);
            short[] pcm = new short[480]; long sequence = 0;
            try {
                while (running) {
                    if (fixture) {
                        for (int i = 0; i < pcm.length; i++) pcm[i] = (short)(Math.sin((sequence++ * 2.0 * Math.PI * 440) / 48000) * 4000);
                        Thread.sleep(10);
                    } else {
                        int count = 0;
                        while (running && count < pcm.length) { int read = recorder.read(pcm, count, pcm.length - count, AudioRecord.READ_BLOCKING); if (read <= 0) throw new IllegalStateException("Falha na captura de áudio."); count += read; }
                    }
                    if (running && microphone) NativeCore.capture(pcm);
                }
            } catch (Exception error) { if (running) fail("Não foi possível continuar a captura de áudio."); }
        }, "Lira voice capture");
        playback = new Thread(() -> {
            Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO);
            try {
                while (running) {
                    short[] pcm = NativeCore.playback();
                    if (fixture) Thread.sleep(10); // test samples never reach physical output
                    else { int count = 0; while (running && count < pcm.length) { int written = player.write(pcm, count, pcm.length - count, AudioTrack.WRITE_BLOCKING); if (written <= 0) throw new IllegalStateException("Falha na saída de áudio."); count += written; } }
                }
            } catch (Exception error) { if (running) fail("Não foi possível continuar a reprodução de áudio."); }
        }, "Lira voice playback");
        capture.start(); playback.start();
    }
    private void fail(String message) {
        failure = message; running = false;
        // group == null: sala do Lira normal (compat), sem chamada Clean.
        try { NativeCore.request(group == null
                ? new JSONObject().put("action", "compat_microphone").put("enabled", false).toString()
                : new JSONObject().put("action", "end_call").put("group", group).toString()); } catch (Exception ignored) {}
        // Avoid joining this audio thread; stop releases devices from a helper.
        new Thread(CallAudio::stop, "Lira audio cleanup").start();
    }
    private void close() {
        running = false;
        if (recorder != null) try { recorder.stop(); } catch (RuntimeException ignored) {}
        if (player != null) try { player.pause(); player.flush(); } catch (RuntimeException ignored) {}
        for (Thread thread : new Thread[]{capture, playback}) if (thread != null && thread != Thread.currentThread()) try { thread.join(1500); } catch (InterruptedException interrupted) { Thread.currentThread().interrupt(); }
        if (echo != null) echo.release(); if (noise != null) noise.release();
        if (recorder != null) recorder.release(); if (player != null) player.release();
        if (!fixture) { manager.abandonAudioFocusRequest(focus); manager.setSpeakerphoneOn(previousSpeaker); manager.setMode(previousMode); }
    }
}
