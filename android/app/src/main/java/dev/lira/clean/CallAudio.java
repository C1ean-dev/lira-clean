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
    // Preferências de voz/áudio do perfil (espelho do desktop),
    // aplicadas na captura/saída e na rota do aparelho.
    private static volatile String route = "";
    private static volatile int outputVolume = 100, microphoneGain = 100;
    private static volatile boolean noiseSuppression = true, echoCancellation = true, attenuation;
    private volatile float microphoneLevel;

    static void configure(JSONObject audio) {
        if (audio == null) return;
        route = audio.optString("output");
        outputVolume = Math.max(0, Math.min(200, audio.optInt("volume", 100)));
        microphoneGain = Math.max(0, Math.min(200, audio.optInt("microphone", 100)));
        noiseSuppression = audio.optBoolean("noise", true);
        echoCancellation = audio.optBoolean("echo", true);
        attenuation = audio.optBoolean("attenuation", false);
        CallAudio audioNow = current;
        if (audioNow != null) audioNow.applySettings();
    }
    private void applySettings() {
        if (fixture) return;
        try {
            if (echo != null) echo.setEnabled(echoCancellation);
            if (noise != null) noise.setEnabled(noiseSuppression);
            applyRoute();
        } catch (RuntimeException ignored) {}
    }
    @SuppressWarnings("deprecation")
    private void applyRoute() {
        if (android.os.Build.VERSION.SDK_INT >= 31) {
            int wanted = switch (route) {
                case "speaker" -> AudioDeviceInfo.TYPE_BUILTIN_SPEAKER;
                case "earpiece" -> AudioDeviceInfo.TYPE_BUILTIN_EARPIECE;
                case "bluetooth" -> AudioDeviceInfo.TYPE_BLUETOOTH_SCO;
                case "wired" -> AudioDeviceInfo.TYPE_WIRED_HEADSET;
                default -> -1;
            };
            if (wanted < 0) { manager.clearCommunicationDevice(); return; }
            for (AudioDeviceInfo device : manager.getAvailableCommunicationDevices()) {
                if (device.getType() == wanted
                        || (wanted == AudioDeviceInfo.TYPE_WIRED_HEADSET
                            && device.getType() == AudioDeviceInfo.TYPE_WIRED_HEADPHONES)) {
                    manager.setCommunicationDevice(device);
                    return;
                }
            }
            manager.clearCommunicationDevice();
            return;
        }
        manager.setSpeakerphoneOn("speaker".equals(route));
        if ("bluetooth".equals(route)) {
            manager.startBluetoothSco();
            manager.setBluetoothScoOn(true);
        } else {
            manager.setBluetoothScoOn(false);
            manager.stopBluetoothSco();
        }
    }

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
            applyRoute();
            int input = AudioRecord.getMinBufferSize(48000, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT);
            int output = AudioTrack.getMinBufferSize(48000, AudioFormat.CHANNEL_OUT_MONO, AudioFormat.ENCODING_PCM_16BIT);
            if (input <= 0 || output <= 0) throw new IllegalStateException("Este aparelho não oferece áudio de chamada a 48 kHz.");
            recorder = new AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION, 48000, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT, Math.max(input, 3840));
            player = new AudioTrack.Builder().setAudioAttributes(new AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION).setContentType(AudioAttributes.CONTENT_TYPE_SPEECH).build())
                    .setAudioFormat(new AudioFormat.Builder().setSampleRate(48000).setChannelMask(AudioFormat.CHANNEL_OUT_MONO).setEncoding(AudioFormat.ENCODING_PCM_16BIT).build())
                    .setBufferSizeInBytes(Math.max(output, 3840)).setTransferMode(AudioTrack.MODE_STREAM).build();
            if (recorder.getState() != AudioRecord.STATE_INITIALIZED || player.getState() != AudioTrack.STATE_INITIALIZED) throw new IllegalStateException("Não foi possível abrir os dispositivos de áudio.");
            if (AcousticEchoCanceler.isAvailable()) { echo = AcousticEchoCanceler.create(recorder.getAudioSessionId()); if (echo != null) echo.setEnabled(echoCancellation); }
            if (NoiseSuppressor.isAvailable()) { noise = NoiseSuppressor.create(recorder.getAudioSessionId()); if (noise != null) noise.setEnabled(noiseSuppression); }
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
                    if (running && microphone) {
                        float peak = 0;
                        int gain = microphoneGain;
                        for (int i = 0; i < pcm.length; i++) {
                            int scaled = gain == 100 ? pcm[i] : Math.max(-32768, Math.min(32767, pcm[i] * gain / 100));
                            pcm[i] = (short) scaled;
                            peak = Math.max(peak, Math.abs(scaled) / 32768f);
                        }
                        microphoneLevel = peak;
                        NativeCore.capture(pcm);
                    } else microphoneLevel = 0;
                }
            } catch (Exception error) { if (running) fail("Não foi possível continuar a captura de áudio."); }
        }, "Lira voice capture");
        playback = new Thread(() -> {
            Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO);
            try {
                while (running) {
                    short[] pcm = NativeCore.playback();
                    int gain = outputVolume;
                    if (attenuation && microphone && microphoneLevel >= 0.025f) gain = gain * 35 / 100;
                    if (gain != 100) for (int i = 0; i < pcm.length; i++)
                        pcm[i] = (short) Math.max(-32768, Math.min(32767, pcm[i] * gain / 100));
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
        if (!fixture) {
            manager.abandonAudioFocusRequest(focus);
            if (android.os.Build.VERSION.SDK_INT >= 31) manager.clearCommunicationDevice();
            manager.setSpeakerphoneOn(previousSpeaker); manager.setMode(previousMode);
        }
    }
}
