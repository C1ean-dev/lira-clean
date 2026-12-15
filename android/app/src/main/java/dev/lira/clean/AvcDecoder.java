package dev.lira.clean;

import android.graphics.Bitmap;
import android.graphics.Rect;
import android.media.Image;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaFormat;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.Arrays;

/** Decodes self-contained AVC High pictures on the screen worker. */
final class AvcDecoder {
    private static final String MIME = MediaFormat.MIMETYPE_VIDEO_AVC;
    private static final String CODEC = findDecoder(MIME, false);
    private static final String VP9 = findDecoder(MediaFormat.MIMETYPE_VIDEO_VP9, true);
    private static final byte[] MAGIC = {'L', 'I', 'R', 'A', 'A', 'V', 'C'};
    private static final int HEADER = 12;
    private static final int INTERFRAME_HEADER = 21;
    private MediaCodec decoder;
    private int width, height;
    private long timestamp;
    private boolean needsKeyframe, scalable;

    private static String findDecoder(String mime, boolean svc) {
        for (MediaCodecInfo info : new MediaCodecList(MediaCodecList.REGULAR_CODECS).getCodecInfos()) {
            if (info.isEncoder()) continue;
            for (String type : info.getSupportedTypes()) {
                if (!mime.equalsIgnoreCase(type)) continue;
                MediaCodecInfo.CodecCapabilities caps = info.getCapabilitiesForType(type);
                boolean flexible = false, high = false;
                for (int format : caps.colorFormats)
                    flexible |= format == MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible;
                for (MediaCodecInfo.CodecProfileLevel profile : caps.profileLevels)
                    high |= profile.profile == MediaCodecInfo.CodecProfileLevel.AVCProfileHigh;
                if (flexible && (high || svc)) return info.getName();
            }
        }
        return null;
    }

    static boolean svcSupported() { return VP9 != null; }
    static int capabilities() { return (supported() ? 1 : 0) | (svcSupported() ? 2 : 0); }
    static boolean isSvc(byte[] data) {
        return data != null && data.length > 22 && data[0] == 'L' && data[1] == 'I'
            && data[2] == 'R' && data[3] == 'A' && data[4] == 'V' && data[5] == 'P'
            && data[6] == '9' && data[7] == 1;
    }
    static boolean supported() { return CODEC != null; }

    static boolean isAvc(byte[] data) {
        if (data == null || data.length < HEADER + 6) return false;
        for (int index = 0; index < MAGIC.length; index++)
            if (data[index] != MAGIC[index]) return false;
        return data[7] == 1 || (data[7] == 2 && data.length > INTERFRAME_HEADER + 4);
    }

    boolean needsKeyframe() { return needsKeyframe; }

    Bitmap decode(byte[] packet) {
        needsKeyframe = false;
        boolean svc = isSvc(packet);
        if ((svc ? !svcSupported() : !supported()) || packet.length > 640 * 480 * 3) return null;
        boolean interframe = svc || packet[7] == 2;
        int header = svc ? 22 : interframe ? INTERFRAME_HEADER : HEADER;
        boolean keyframe = svc ? packet[21] == 1 : !interframe || packet[20] == 1;
        int w = (packet[8] & 255) << 8 | (packet[9] & 255);
        int h = (packet[10] & 255) << 8 | (packet[11] & 255);
        if (w < 16 || w > 640 || h < 16 || h > 480 || (w & 1) != 0 || (h & 1) != 0
                || (!svc && startCode(packet, header) != header)) return null;
        if (!svc && keyframe && (packet.length < header + 6 || (packet[header + 4] & 31) != 7
                || (packet[header + 5] & 255) != 100)) return null;
        return decodePacket(packet, header, w, h, keyframe, svc, interframe);
    }

    /**
     * H.264 Annex-B cru da sala do Lira (tela pode passar de
     * 640×480): cabeçalho de 5 bytes do núcleo (largura/altura u16
     * BE + keyframe) seguido do frame. O bitmap é reduzido a no
     * máximo 1280 px de largura para caber na UI.
     */
    Bitmap decodeCompat(byte[] packet) {
        needsKeyframe = false;
        if (!supported() || packet == null || packet.length < 10 || packet.length > 8 * 1024 * 1024) return null;
        int w = (packet[0] & 255) << 8 | (packet[1] & 255);
        int h = (packet[2] & 255) << 8 | (packet[3] & 255);
        boolean keyframe = packet[4] == 1;
        if (w < 16 || w > 3840 || h < 16 || h > 2160 || startCode(packet, 5) != 5) return null;
        Bitmap bitmap = decodePacket(packet, 5, w, h, keyframe, false, true);
        if (bitmap != null && bitmap.getWidth() > 1280) {
            int scaledHeight = Math.max(1, bitmap.getHeight() * 1280 / bitmap.getWidth());
            Bitmap scaled = Bitmap.createScaledBitmap(bitmap, 1280, scaledHeight, true);
            if (scaled != bitmap) bitmap.recycle();
            return scaled;
        }
        return bitmap;
    }

    private Bitmap decodePacket(byte[] packet, int header, int w, int h,
                                boolean keyframe, boolean svc, boolean interframe) {
        try {
            if (decoder == null || w != width || h != height || svc != scalable) {
                close();
                if (!keyframe) {
                    needsKeyframe = true;
                    return null;
                }
                MediaFormat format = MediaFormat.createVideoFormat(
                        svc ? MediaFormat.MIMETYPE_VIDEO_VP9 : MIME, w, h);
                format.setInteger(MediaFormat.KEY_COLOR_FORMAT,
                        MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible);
                if (!svc) {
                int pps = startCode(packet, header + 4);
                int end = pps < 0 ? -1 : startCode(packet, pps + 4);
                if (end < 0 || (packet[pps + 4] & 31) != 8) return null;
                format.setByteBuffer("csd-0", ByteBuffer.wrap(Arrays.copyOfRange(packet, header, pps)));
                format.setByteBuffer("csd-1", ByteBuffer.wrap(Arrays.copyOfRange(packet, pps, end)));
                }
                decoder = MediaCodec.createByCodecName(svc ? VP9 : CODEC);
                decoder.configure(format, null, null, 0);
                decoder.start();
                width = w; height = h; scalable = svc;
            }
            int input = decoder.dequeueInputBuffer(5_000);
            if (input >= 0) {
                ByteBuffer buffer = decoder.getInputBuffer(input);
                if (buffer == null || buffer.capacity() < packet.length - header) {
                    close();
                    needsKeyframe = interframe;
                    return null;
                }
                buffer.clear();
                buffer.put(packet, header, packet.length - header);
                timestamp += 83_333;
                decoder.queueInputBuffer(input, 0, packet.length - header, timestamp, 0);
            } else if (interframe) {
                close();
                needsKeyframe = true;
                return null;
            }
            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            int output = decoder.dequeueOutputBuffer(info, 25_000);
            if (output == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED)
                output = decoder.dequeueOutputBuffer(info, 10_000);
            if (output < 0) return null;
            try (Image image = decoder.getOutputImage(output)) {
                return image == null ? null : bitmap(image, w, h);
            } finally {
                decoder.releaseOutputBuffer(output, false);
            }
        } catch (IOException | RuntimeException error) {
            close();
            needsKeyframe = interframe;
            return null;
        }
    }

    private static int startCode(byte[] bytes, int start) {
        for (int index = start; index + 4 < bytes.length; index++)
            if (bytes[index] == 0 && bytes[index + 1] == 0 && bytes[index + 2] == 0 && bytes[index + 3] == 1)
                return index;
        return -1;
    }

    private static Bitmap bitmap(Image image, int width, int height) {
        Rect crop = image.getCropRect();
        Image.Plane[] planes = image.getPlanes();
        if (planes.length != 3 || crop.width() != width || crop.height() != height) return null;
        ByteBuffer y = planes[0].getBuffer(), u = planes[1].getBuffer(), v = planes[2].getBuffer();
        int yStart = y.position(), uStart = u.position(), vStart = v.position();
        int[] pixels = new int[width * height];
        for (int row = 0; row < height; row++) {
            int line = row + crop.top;
            for (int col = 0; col < width; col++) {
                int column = col + crop.left;
                int luma = Math.max(0, sample(y, yStart, planes[0], line, column) - 16);
                int cb = sample(u, uStart, planes[1], line / 2, column / 2) - 128;
                int cr = sample(v, vStart, planes[2], line / 2, column / 2) - 128;
                int red = clamp((298 * luma + 409 * cr + 128) >> 8);
                int green = clamp((298 * luma - 100 * cb - 208 * cr + 128) >> 8);
                int blue = clamp((298 * luma + 516 * cb + 128) >> 8);
                pixels[row * width + col] = 0xff000000 | red << 16 | green << 8 | blue;
            }
        }
        return Bitmap.createBitmap(pixels, width, height, Bitmap.Config.ARGB_8888);
    }

    private static int sample(ByteBuffer buffer, int start, Image.Plane plane, int row, int col) {
        return buffer.get(start + row * plane.getRowStride() + col * plane.getPixelStride()) & 255;
    }

    private static int clamp(int value) { return Math.max(0, Math.min(255, value)); }

    void close() {
        if (decoder != null) {
            try { decoder.release(); } catch (RuntimeException ignored) { }
            decoder = null;
        }
        timestamp = 0;
    }
}
