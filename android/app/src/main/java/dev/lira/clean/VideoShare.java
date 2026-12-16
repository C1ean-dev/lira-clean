package dev.lira.clean;

import android.Manifest;
import android.app.Activity;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.SurfaceTexture;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCaptureSession;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraDevice;
import android.hardware.camera2.CameraManager;
import android.hardware.camera2.CaptureRequest;
import android.hardware.camera2.params.StreamConfigurationMap;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaFormat;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Build;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Looper;
import android.util.DisplayMetrics;
import android.util.Range;
import android.util.Size;
import android.view.Surface;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Objects;
import java.util.concurrent.atomic.AtomicBoolean;

/**
 * Captura tela (MediaProjection) ou câmera (Camera2) e entrega H.264 Annex-B
 * de no máximo 640x480 ao núcleo. Quem chama já obteve as permissões e, no
 * Android 14+, já subiu o ScreenShareService antes de startScreen.
 *
 * O Sink é chamado fora da main thread: onFrame na thread de drenagem do
 * encoder e onError na thread que detectou a falha. Cada byte[] entregue é
 * novo e pode ser retido por quem recebe.
 */
final class VideoShare {
    interface Sink {
        void onFrame(byte[] annexB, boolean keyframe, int width, int height);
        void onError(String message);
    }

    private static final int MAX_WIDTH = 640;
    private static final int MAX_HEIGHT = 480;
    private static final int BITRATE = 1_200_000;
    private static final int FRAME_RATE = 30;
    private static final int I_FRAME_INTERVAL_SECONDS = 2;

    private VideoShare() { }

    static Session startScreen(Activity activity, Intent resultData, Sink sink) {
        Objects.requireNonNull(activity, "activity");
        Objects.requireNonNull(sink, "sink");
        DisplayMetrics metrics = activity.getResources().getDisplayMetrics();
        int[] size = fit(metrics.widthPixels, metrics.heightPixels);
        Session session = new Session(sink, size[0], size[1]);
        if (resultData == null) {
            session.fail("Permissão de captura de tela inválida ou expirada.", null);
            return session;
        }
        try {
            session.attachEncoder(createEncoder(size[0], size[1]));
            MediaProjectionManager manager = (MediaProjectionManager)
                    activity.getSystemService(Context.MEDIA_PROJECTION_SERVICE);
            MediaProjection projection = manager == null ? null
                    : manager.getMediaProjection(Activity.RESULT_OK, resultData);
            if (projection == null) {
                session.fail("Permissão de captura de tela inválida ou expirada.", null);
                return session;
            }
            MediaProjection.Callback callback = new MediaProjection.Callback() {
                @Override public void onStop() {
                    // stop() manual marca a sessão antes de parar a projeção,
                    // então só o encerramento pelo sistema chega aqui como erro.
                    session.fail("Compartilhamento de tela encerrado.", null);
                }
            };
            synchronized (session.lock) {
                session.projection = projection;
                session.projectionCallback = callback;
            }
            // Android 14 exige o callback registrado antes do VirtualDisplay.
            projection.registerCallback(callback, new Handler(Looper.getMainLooper()));
            VirtualDisplay display = projection.createVirtualDisplay(
                    "Lira Clean tela", size[0], size[1], metrics.densityDpi,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                    session.inputSurface, null, null);
            if (display == null) throw new IllegalStateException("VirtualDisplay nulo");
            synchronized (session.lock) { session.virtualDisplay = display; }
            if (session.stopped.get()) {
                // A projeção caiu durante a montagem; fail() já avisou o Sink.
                session.cleanupProducers();
                session.releaseCodec();
                return session;
            }
            session.begin();
        } catch (RuntimeException | IOException failure) {
            session.fail("Não foi possível iniciar o compartilhamento de tela.", failure);
        }
        return session;
    }

    static Session startCamera(Activity activity, boolean front, Surface preview, Sink sink) {
        Objects.requireNonNull(activity, "activity");
        Objects.requireNonNull(sink, "sink");
        if (activity.checkSelfPermission(Manifest.permission.CAMERA)
                != PackageManager.PERMISSION_GRANTED) {
            Session failed = new Session(sink, MAX_WIDTH, MAX_HEIGHT);
            failed.fail("Permissão de câmera não concedida.", null);
            return failed;
        }
        CameraManager manager = (CameraManager) activity.getSystemService(Context.CAMERA_SERVICE);
        String cameraId = null;
        CameraCharacteristics characteristics = null;
        try {
            if (manager != null) {
                String fallbackId = null;
                CameraCharacteristics fallback = null;
                for (String id : manager.getCameraIdList()) {
                    CameraCharacteristics candidate = manager.getCameraCharacteristics(id);
                    if (fallbackId == null) { fallbackId = id; fallback = candidate; }
                    Integer facing = candidate.get(CameraCharacteristics.LENS_FACING);
                    int wanted = front ? CameraCharacteristics.LENS_FACING_FRONT
                            : CameraCharacteristics.LENS_FACING_BACK;
                    if (facing != null && facing == wanted) {
                        cameraId = id;
                        characteristics = candidate;
                        break;
                    }
                }
                if (cameraId == null) { cameraId = fallbackId; characteristics = fallback; }
            }
        } catch (CameraAccessException | RuntimeException failure) {
            Session failed = new Session(sink, MAX_WIDTH, MAX_HEIGHT);
            failed.fail("Não foi possível acessar a câmera.", failure);
            return failed;
        }
        if (manager == null || cameraId == null || characteristics == null) {
            Session failed = new Session(sink, MAX_WIDTH, MAX_HEIGHT);
            failed.fail("Nenhuma câmera disponível neste aparelho.", null);
            return failed;
        }
        int[] size = cameraSize(characteristics);
        Session session = new Session(sink, size[0], size[1]);
        // Cópia final para os callbacks assíncronos da câmera.
        final CameraCharacteristics chosen = characteristics;
        try {
            session.attachEncoder(createEncoder(size[0], size[1]));
            HandlerThread thread = new HandlerThread("lira-camera");
            thread.start();
            Handler handler = new Handler(thread.getLooper());
            synchronized (session.lock) { session.cameraThread = thread; }
            // A abertura é assíncrona; begin() marca ativa e a drenagem espera
            // os primeiros frames. Falhas chegam por fail() nos callbacks.
            session.begin();
            if (session.stopped.get()) return session;
            manager.openCamera(cameraId, new CameraDevice.StateCallback() {
                @Override public void onOpened(CameraDevice device) {
                    boolean stopped;
                    synchronized (session.lock) {
                        stopped = session.stopped.get();
                        if (!stopped) session.cameraDevice = device;
                    }
                    if (stopped) { device.close(); return; }
                    openCaptureSession(session, device, chosen, preview, handler);
                }
                @Override public void onDisconnected(CameraDevice device) {
                    device.close();
                    session.fail("A câmera foi desconectada.", null);
                }
                @Override public void onError(CameraDevice device, int error) {
                    device.close();
                    session.fail("Não foi possível abrir a câmera.", null);
                }
            }, handler);
        } catch (CameraAccessException | RuntimeException | IOException failure) {
            // SecurityException aqui é a permissão CAMERA negada/revogada.
            session.fail("Não foi possível abrir a câmera.", failure);
        }
        return session;
    }

    private static void openCaptureSession(Session session, CameraDevice device,
            CameraCharacteristics characteristics, Surface preview, Handler handler) {
        try {
            List<Surface> surfaces = new ArrayList<>();
            surfaces.add(session.inputSurface);
            // Preview é opcional e continua sendo de quem chamou: nunca liberamos.
            if (preview != null && preview.isValid()) surfaces.add(preview);
            // createCaptureSession(List,...) é o caminho do minSdk 26; a variante
            // com SessionConfiguration só existe do Android 9 em diante.
            device.createCaptureSession(surfaces, new CameraCaptureSession.StateCallback() {
                @Override public void onConfigured(CameraCaptureSession capture) {
                    boolean stopped;
                    synchronized (session.lock) {
                        stopped = session.stopped.get();
                        if (!stopped) session.captureSession = capture;
                    }
                    if (stopped) { capture.close(); return; }
                    try {
                        CaptureRequest.Builder builder =
                                device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD);
                        for (Surface surface : surfaces) builder.addTarget(surface);
                        int[] afModes = characteristics.get(
                                CameraCharacteristics.CONTROL_AF_AVAILABLE_MODES);
                        if (afModes != null && contains(afModes,
                                CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO))
                            builder.set(CaptureRequest.CONTROL_AF_MODE,
                                    CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO);
                        int[] stabilization = characteristics.get(
                                CameraCharacteristics.CONTROL_AVAILABLE_VIDEO_STABILIZATION_MODES);
                        if (stabilization != null && contains(stabilization,
                                CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_ON))
                            builder.set(CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE,
                                    CaptureRequest.CONTROL_VIDEO_STABILIZATION_MODE_ON);
                        Range<Integer> fps = fpsRange(characteristics);
                        if (fps != null)
                            builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, fps);
                        capture.setRepeatingRequest(builder.build(), null, handler);
                    } catch (CameraAccessException | RuntimeException failure) {
                        session.fail("Não foi possível configurar a câmera.", failure);
                    }
                }
                @Override public void onConfigureFailed(CameraCaptureSession capture) {
                    capture.close();
                    session.fail("Não foi possível configurar a câmera.", null);
                }
            }, handler);
        } catch (CameraAccessException | RuntimeException failure) {
            session.fail("Não foi possível configurar a câmera.", failure);
        }
    }

    /** Maior tamanho par dentro de 640x480 com o aspecto da fonte, sem ampliar. */
    private static int[] fit(int sourceWidth, int sourceHeight) {
        if (sourceWidth <= 0 || sourceHeight <= 0) return new int[] {MAX_WIDTH, MAX_HEIGHT};
        double scale = Math.min(1.0, Math.min(
                (double) MAX_WIDTH / sourceWidth, (double) MAX_HEIGHT / sourceHeight));
        int width = Math.max(2, (int) (sourceWidth * scale) & ~1);
        int height = Math.max(2, (int) (sourceHeight * scale) & ~1);
        return new int[] {Math.min(width, MAX_WIDTH), Math.min(height, MAX_HEIGHT)};
    }

    /** Tamanho suportado pela câmera mais próximo de 640x480, reduzido ao teto. */
    private static int[] cameraSize(CameraCharacteristics characteristics) {
        StreamConfigurationMap map = characteristics.get(
                CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP);
        Size[] sizes = map == null ? null : map.getOutputSizes(SurfaceTexture.class);
        if (sizes == null || sizes.length == 0) return new int[] {MAX_WIDTH, MAX_HEIGHT};
        Size best = null;
        long bestScore = Long.MAX_VALUE;
        for (Size size : sizes) {
            if (size.getWidth() <= 0 || size.getHeight() <= 0) continue;
            // Só entram tamanhos dentro do teto; se nenhum couber, o menor de
            // todos é reduzido por fit() mantendo o aspecto.
            boolean fits = size.getWidth() <= MAX_WIDTH && size.getHeight() <= MAX_HEIGHT;
            long dx = MAX_WIDTH - size.getWidth();
            long dy = MAX_HEIGHT - size.getHeight();
            long score = (fits ? 0 : 1L << 40) + dx * dx + dy * dy;
            if (score < bestScore) { bestScore = score; best = size; }
        }
        if (best == null) return new int[] {MAX_WIDTH, MAX_HEIGHT};
        return fit(best.getWidth(), best.getHeight());
    }

    private static Range<Integer> fpsRange(CameraCharacteristics characteristics) {
        Range<Integer>[] ranges = characteristics.get(
                CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES);
        if (ranges == null) return null;
        Range<Integer> best = null;
        for (Range<Integer> range : ranges) {
            if (range.getUpper() < FRAME_RATE) continue;
            // Prefere teto exatamente em 30 e, entre esses, o piso mais alto.
            if (best == null
                    || (range.getUpper() == FRAME_RATE && best.getUpper() != FRAME_RATE)
                    || (range.getUpper().equals(best.getUpper())
                            && range.getLower() > best.getLower())
                    || (best.getUpper() != FRAME_RATE && range.getUpper() < best.getUpper()))
                best = range;
        }
        return best;
    }

    private static boolean contains(int[] values, int wanted) {
        for (int value : values) if (value == wanted) return true;
        return false;
    }

    // ----- Encoder -----

    private static final class EncoderChoice {
        String name;
        boolean highProfile;
        Range<Integer> bitrateRange;
        Range<Double> frameRateRange;
    }

    private static final class Encoder {
        MediaCodec codec;
        Surface inputSurface;
    }

    /** Prefere encoder AVC com entrada Surface e perfil High (o decoder exige). */
    private static EncoderChoice chooseEncoder(int width, int height) {
        EncoderChoice fallback = null;
        for (MediaCodecInfo info : new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()) {
            if (!info.isEncoder()) continue;
            for (String type : info.getSupportedTypes()) {
                if (!MediaFormat.MIMETYPE_VIDEO_AVC.equalsIgnoreCase(type)) continue;
                MediaCodecInfo.CodecCapabilities caps;
                try {
                    caps = info.getCapabilitiesForType(type);
                } catch (RuntimeException ignored) {
                    continue;
                }
                boolean surface = false;
                for (int format : caps.colorFormats)
                    surface |= format == MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface;
                if (!surface) continue;
                EncoderChoice choice = new EncoderChoice();
                choice.name = info.getName();
                for (MediaCodecInfo.CodecProfileLevel profile : caps.profileLevels)
                    choice.highProfile |= profile.profile
                            == MediaCodecInfo.CodecProfileLevel.AVCProfileHigh;
                MediaCodecInfo.VideoCapabilities video = caps.getVideoCapabilities();
                if (video != null) {
                    choice.bitrateRange = video.getBitrateRange();
                    try {
                        choice.frameRateRange = video.getSupportedFrameRatesFor(width, height);
                    } catch (RuntimeException ignored) {
                        // Tamanho fora do anunciado; o configure decide.
                    }
                }
                if (choice.highProfile) return choice;
                if (fallback == null) fallback = choice;
            }
        }
        return fallback;
    }

    private static Encoder createEncoder(int width, int height) throws IOException {
        EncoderChoice choice = chooseEncoder(width, height);
        boolean withProfile = choice != null && choice.highProfile;
        try {
            return buildEncoder(choice, width, height, withProfile);
        } catch (IOException | RuntimeException first) {
            // Alguns encoders anunciam High mas recusam o perfil no configure;
            // sem perfil ainda sai vídeo, então tenta de novo antes de desistir.
            if (withProfile) {
                try {
                    return buildEncoder(choice, width, height, false);
                } catch (IOException | RuntimeException second) {
                    if (choice.name == null) throw second;
                }
            } else if (choice == null || choice.name == null) {
                throw first;
            }
            return buildEncoder(null, width, height, false);
        }
    }

    private static Encoder buildEncoder(EncoderChoice choice, int width, int height,
            boolean highProfile) throws IOException {
        MediaFormat format = MediaFormat.createVideoFormat(
                MediaFormat.MIMETYPE_VIDEO_AVC, width, height);
        format.setInteger(MediaFormat.KEY_COLOR_FORMAT,
                MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
        int bitrate = BITRATE;
        if (choice != null && choice.bitrateRange != null)
            bitrate = choice.bitrateRange.clamp(bitrate);
        format.setInteger(MediaFormat.KEY_BIT_RATE, bitrate);
        int frameRate = FRAME_RATE;
        if (choice != null && choice.frameRateRange != null)
            frameRate = choice.frameRateRange.clamp((double) frameRate).intValue();
        format.setInteger(MediaFormat.KEY_FRAME_RATE, frameRate);
        format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, I_FRAME_INTERVAL_SECONDS);
        if (highProfile)
            format.setInteger(MediaFormat.KEY_PROFILE,
                    MediaCodecInfo.CodecProfileLevel.AVCProfileHigh);
        // Prioridade em tempo real e sem B-frames: latência importa mais que
        // eficiência de compressão numa conversa.
        format.setInteger(MediaFormat.KEY_PRIORITY, 0);
        if (Build.VERSION.SDK_INT >= 29)
            format.setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0);
        if (Build.VERSION.SDK_INT >= 30)
            format.setInteger(MediaFormat.KEY_LATENCY, 0);
        Encoder encoder = new Encoder();
        try {
            encoder.codec = choice != null && choice.name != null
                    ? MediaCodec.createByCodecName(choice.name)
                    : MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
            encoder.codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
            encoder.inputSurface = encoder.codec.createInputSurface();
            encoder.codec.start();
            return encoder;
        } catch (IOException | RuntimeException failure) {
            if (encoder.inputSurface != null) encoder.inputSurface.release();
            if (encoder.codec != null) {
                try { encoder.codec.release(); } catch (RuntimeException ignored) { }
            }
            throw failure;
        }
    }

    // ----- Annex-B -----

    /** Posições [início do segmento, byte do cabeçalho NAL, tipo] de cada NAL. */
    private static List<int[]> nalUnits(byte[] data) {
        List<int[]> units = new ArrayList<>();
        for (int i = 0; i + 3 < data.length; i++) {
            int header = -1;
            if (data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1) header = i + 3;
            else if (i + 4 < data.length && data[i] == 0 && data[i + 1] == 0
                    && data[i + 2] == 0 && data[i + 3] == 1) header = i + 4;
            if (header >= 0 && header < data.length) {
                units.add(new int[] {i, header, data[header] & 31});
                i = header;
            }
        }
        return units;
    }

    private static boolean hasStartCode(byte[] data) {
        return data.length >= 3 && data[0] == 0 && data[1] == 0
                && (data[2] == 1 || (data.length >= 4 && data[2] == 0 && data[3] == 1));
    }

    /**
     * O MediaCodec AVC normalmente já entrega Annex-B, mas alguns encoders
     * entregam NALs prefixados por tamanho (AVCC); normaliza para start codes.
     */
    private static byte[] annexB(byte[] data) {
        if (hasStartCode(data)) return data;
        int total = 0;
        for (int offset = 0; offset + 4 <= data.length;) {
            int length = (data[offset] & 255) << 24 | (data[offset + 1] & 255) << 16
                    | (data[offset + 2] & 255) << 8 | (data[offset + 3] & 255);
            if (length <= 0 || length > data.length - offset - 4) { total = -1; break; }
            total += 4 + length;
            offset += 4 + length;
            if (offset == data.length) break;
            if (offset + 4 > data.length) { total = -1; break; }
        }
        if (total <= 0) {
            // NAL solto sem prefixo: um start code resolve.
            byte[] framed = new byte[data.length + 4];
            framed[3] = 1;
            System.arraycopy(data, 0, framed, 4, data.length);
            return framed;
        }
        byte[] framed = new byte[total];
        int read = 0, write = 0;
        while (read + 4 <= data.length) {
            int length = (data[read] & 255) << 24 | (data[read + 1] & 255) << 16
                    | (data[read + 2] & 255) << 8 | (data[read + 3] & 255);
            framed[write + 3] = 1;
            System.arraycopy(data, read + 4, framed, write + 4, length);
            write += 4 + length;
            read += 4 + length;
        }
        return framed;
    }

    private static byte[] withStartCode(byte[] data) {
        if (data == null || data.length == 0 || hasStartCode(data)) return data;
        byte[] framed = new byte[data.length + 4];
        framed[3] = 1;
        System.arraycopy(data, 0, framed, 4, data.length);
        return framed;
    }

    private static byte[] concat(byte[]... parts) {
        int total = 0;
        for (byte[] part : parts) if (part != null) total += part.length;
        byte[] joined = new byte[total];
        int write = 0;
        for (byte[] part : parts) {
            if (part == null) continue;
            System.arraycopy(part, 0, joined, write, part.length);
            write += part.length;
        }
        return joined;
    }

    /** Remove SPS/PPS do frame para prefixar os guardados na ordem certa. */
    private static byte[] withoutParameterSets(byte[] frame, List<int[]> units) {
        List<byte[]> kept = new ArrayList<>();
        for (int index = 0; index < units.size(); index++) {
            int[] unit = units.get(index);
            if (unit[2] == 7 || unit[2] == 8) continue;
            int end = index + 1 < units.size() ? units.get(index + 1)[0] : frame.length;
            kept.add(Arrays.copyOfRange(frame, unit[0], end));
        }
        return concat(kept.toArray(new byte[0][]));
    }

    // ----- Sessão -----

    static final class Session {
        private final Sink sink;
        private final int width;
        private final int height;
        private final Object lock = new Object();
        private final AtomicBoolean stopped = new AtomicBoolean();
        private final AtomicBoolean errorNotified = new AtomicBoolean();
        private final AtomicBoolean producersCleaned = new AtomicBoolean();
        private volatile boolean active;
        private volatile Thread drainThread;

        // Preenchidos na montagem, antes de begin(); lidos pelos callbacks.
        private MediaCodec codec;
        private Surface inputSurface;
        private boolean codecReleased;
        private VirtualDisplay virtualDisplay;
        private MediaProjection projection;
        private MediaProjection.Callback projectionCallback;
        private CameraDevice cameraDevice;
        private CameraCaptureSession captureSession;
        private HandlerThread cameraThread;

        // Só a thread de drenagem mexe nestes depois que ela começa.
        private byte[] sps;
        private byte[] pps;

        private Session(Sink sink, int width, int height) {
            this.sink = sink;
            this.width = width;
            this.height = height;
        }

        int width() { return width; }
        int height() { return height; }
        boolean active() { return active && !stopped.get(); }

        void stop() {
            if (!stopped.compareAndSet(false, true)) return;
            active = false;
            cleanupProducers();
            Thread drain = drainThread;
            if (drain == null) {
                releaseCodec();
            } else if (drain != Thread.currentThread()) {
                // Espera a drenagem sair antes de liberar o codec: liberar com
                // dequeue em andamento em outra thread não é seguro. Se o Sink
                // travar, o finally da drenagem libera quando ela voltar.
                try { drain.join(1_500); } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
                if (!drain.isAlive()) releaseCodec();
            }
            // stop() chamado de dentro do Sink: a própria drenagem libera no fim.
        }

        private void attachEncoder(Encoder encoder) {
            codec = encoder.codec;
            inputSurface = encoder.inputSurface;
            try {
                rememberParameterSets(codec.getOutputFormat());
            } catch (RuntimeException ignored) {
                // SPS/PPS também chegam no INFO_OUTPUT_FORMAT_CHANGED.
            }
        }

        private void begin() {
            if (stopped.get()) { releaseCodec(); return; }
            active = true;
            Thread drain = new Thread(this::drain, "lira-video-encoder");
            drain.setDaemon(true);
            drain.setPriority(Thread.NORM_PRIORITY + 2);
            drainThread = drain;
            drain.start();
        }

        /** Encerra por erro uma única vez; stop() manual nunca vira onError. */
        private void fail(String message, Throwable cause) {
            // O CAS em stopped decide a corrida com um stop() simultâneo:
            // quem marca primeiro define se houve erro ou parada manual.
            if (!stopped.compareAndSet(false, true)
                    || !errorNotified.compareAndSet(false, true)) return;
            active = false;
            if (cause != null) android.util.Log.w("LiraAndroid", message, cause);
            cleanupProducers();
            Thread drain = drainThread;
            if (drain == null || !drain.isAlive()) releaseCodec();
            // Com a drenagem viva, ela percebe o stopped e libera o codec.
            try {
                sink.onError(message);
            } catch (RuntimeException ignored) {
                // Erro do recebedor não pode derrubar quem detectou a falha.
            }
        }

        private void cleanupProducers() {
            if (!producersCleaned.compareAndSet(false, true)) return;
            CameraCaptureSession capture;
            CameraDevice device;
            VirtualDisplay display;
            MediaProjection mediaProjection;
            MediaProjection.Callback callback;
            HandlerThread thread;
            synchronized (lock) {
                capture = captureSession; captureSession = null;
                device = cameraDevice; cameraDevice = null;
                display = virtualDisplay; virtualDisplay = null;
                mediaProjection = projection; projection = null;
                callback = projectionCallback; projectionCallback = null;
                thread = cameraThread; cameraThread = null;
            }
            // Produtores param antes de o codec ser liberado.
            if (capture != null) try { capture.close(); } catch (RuntimeException ignored) { }
            if (device != null) try { device.close(); } catch (RuntimeException ignored) { }
            if (display != null) try { display.release(); } catch (RuntimeException ignored) { }
            if (mediaProjection != null) {
                if (callback != null) try {
                    mediaProjection.unregisterCallback(callback);
                } catch (RuntimeException ignored) { }
                try { mediaProjection.stop(); } catch (RuntimeException ignored) { }
            }
            if (thread != null) thread.quitSafely();
        }

        private void releaseCodec() {
            MediaCodec toRelease;
            Surface surface;
            synchronized (lock) {
                if (codecReleased) return;
                codecReleased = true;
                toRelease = codec;
                surface = inputSurface;
            }
            if (toRelease != null) {
                try { toRelease.stop(); } catch (RuntimeException ignored) { }
                try { toRelease.release(); } catch (RuntimeException ignored) { }
            }
            if (surface != null) try { surface.release(); } catch (RuntimeException ignored) { }
        }

        private void rememberParameterSets(MediaFormat format) {
            if (format == null) return;
            ByteBuffer csd0 = format.getByteBuffer("csd-0");
            ByteBuffer csd1 = format.getByteBuffer("csd-1");
            if (csd0 != null) sps = withStartCode(copy(csd0));
            if (csd1 != null) pps = withStartCode(copy(csd1));
        }

        private static byte[] copy(ByteBuffer buffer) {
            ByteBuffer view = buffer.duplicate();
            byte[] bytes = new byte[view.remaining()];
            view.get(bytes);
            return bytes;
        }

        private void drain() {
            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            try {
                while (!stopped.get()) {
                    int index;
                    try {
                        index = codec.dequeueOutputBuffer(info, 50_000);
                    } catch (RuntimeException failure) {
                        fail("O codificador de vídeo falhou.", failure);
                        break;
                    }
                    if (index == MediaCodec.INFO_TRY_AGAIN_LATER) continue;
                    if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                        rememberParameterSets(codec.getOutputFormat());
                        continue;
                    }
                    if (index < 0) continue;
                    byte[] raw = null;
                    try {
                        ByteBuffer buffer = codec.getOutputBuffer(index);
                        if (buffer != null && info.size > 0) {
                            buffer.position(info.offset);
                            buffer.limit(info.offset + info.size);
                            raw = copy(buffer);
                        }
                    } finally {
                        try { codec.releaseOutputBuffer(index, false); }
                        catch (RuntimeException ignored) { }
                    }
                    if (raw == null || raw.length == 0) continue;
                    if ((info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                        // Config não é frame: guarda SPS/PPS para os keyframes.
                        rememberFromConfig(annexB(raw));
                        continue;
                    }
                    if ((info.flags & MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) break;
                    deliver(raw, (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0);
                }
            } catch (RuntimeException failure) {
                fail("O codificador de vídeo falhou.", failure);
            } finally {
                active = false;
                releaseCodec();
            }
        }

        private void rememberFromConfig(byte[] config) {
            List<int[]> units = nalUnits(config);
            for (int i = 0; i < units.size(); i++) {
                int[] unit = units.get(i);
                int end = i + 1 < units.size() ? units.get(i + 1)[0] : config.length;
                if (unit[2] == 7) sps = Arrays.copyOfRange(config, unit[0], end);
                else if (unit[2] == 8) pps = Arrays.copyOfRange(config, unit[0], end);
            }
        }

        private void deliver(byte[] raw, boolean flaggedKeyframe) {
            byte[] frame = annexB(raw);
            List<int[]> units = nalUnits(frame);
            boolean idr = false, hasSps = false, hasPps = false;
            for (int[] unit : units) {
                idr |= unit[2] == 5;
                hasSps |= unit[2] == 7;
                hasPps |= unit[2] == 8;
            }
            boolean keyframe = flaggedKeyframe || idr;
            if (keyframe && (!hasSps || !hasPps) && (sps != null || pps != null))
                frame = concat(sps, pps, withoutParameterSets(frame, units));
            try {
                sink.onFrame(frame, keyframe, width, height);
            } catch (RuntimeException failure) {
                fail("Falha ao entregar o vídeo compartilhado.", failure);
            }
        }
    }
}
