package dev.lira.clean;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import java.io.File;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.util.List;
import java.util.regex.Pattern;

/** Exposes verified downloaded APKs strictly read-only for the Android package installer. */
public final class ApkProvider extends ContentProvider {
    private static final Pattern APK_NAME = Pattern.compile("^Lira-Clean-[0-9]+\\.[0-9]+\\.[0-9]+\\.apk$");
    private static final String APK_MIME = "application/vnd.android.package-archive";

    static Uri contentUri(Context context, String fileName) {
        if (fileName == null || !APK_NAME.matcher(fileName).matches()) return null;
        return new Uri.Builder()
                .scheme("content")
                .authority(context.getPackageName() + ".apk")
                .appendPath("updates")
                .appendPath(fileName)
                .build();
    }

    static boolean verifyOpenable(Context context, Uri uri) {
        if (uri == null) return false;
        try (ParcelFileDescriptor descriptor = context.getContentResolver().openFileDescriptor(uri, "r")) {
            return descriptor != null && descriptor.getStatSize() > 4;
        } catch (IOException | SecurityException ignored) {
            return false;
        }
    }

    private File resolveApk(Uri uri) throws FileNotFoundException {
        Context context = getContext();
        if (context == null || uri == null) throw new FileNotFoundException("Context unavailable.");
        String authority = context.getPackageName() + ".apk";
        if (!"content".equals(uri.getScheme()) || !authority.equals(uri.getAuthority())) {
            throw new FileNotFoundException("Invalid authority.");
        }
        List<String> segments = uri.getPathSegments();
        if (segments.size() != 2 || !"updates".equals(segments.get(0))) {
            throw new FileNotFoundException("Invalid path.");
        }
        String fileName = segments.get(1);
        if (!APK_NAME.matcher(fileName).matches()) {
            throw new FileNotFoundException("Invalid APK filename.");
        }
        File updatesDir = new File(new File(context.getFilesDir(), "profile"), "updates");
        File candidate = new File(updatesDir, fileName);
        try {
            File canonicalDir = updatesDir.getCanonicalFile();
            File canonicalFile = candidate.getCanonicalFile();
            if (!canonicalDir.equals(canonicalFile.getParentFile()) || !canonicalFile.isFile()) {
                throw new FileNotFoundException("APK not found.");
            }
            return canonicalFile;
        } catch (IOException error) {
            throw new FileNotFoundException(error.getMessage());
        }
    }

    @Override public boolean onCreate() { return true; }

    @Override public String getType(Uri uri) {
        try {
            resolveApk(uri);
            return APK_MIME;
        } catch (FileNotFoundException ignored) {
            return null;
        }
    }

    @Override public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        if (!"r".equals(mode) && !"rt".equals(mode)) {
            throw new SecurityException("Read-only provider.");
        }
        return ParcelFileDescriptor.open(resolveApk(uri), ParcelFileDescriptor.MODE_READ_ONLY);
    }

    @Override public Cursor query(Uri uri, String[] projection, String selection, String[] selectionArgs, String sortOrder) {
        File file;
        try { file = resolveApk(uri); }
        catch (FileNotFoundException ignored) { return null; }
        String[] columns = projection == null ? new String[]{OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE} : projection;
        MatrixCursor cursor = new MatrixCursor(columns, 1);
        Object[] row = new Object[columns.length];
        for (int index = 0; index < columns.length; index++) {
            if (OpenableColumns.DISPLAY_NAME.equals(columns[index])) row[index] = file.getName();
            else if (OpenableColumns.SIZE.equals(columns[index])) row[index] = file.length();
        }
        cursor.addRow(row);
        return cursor;
    }

    @Override public Uri insert(Uri uri, ContentValues values) { throw new UnsupportedOperationException(); }
    @Override public int delete(Uri uri, String selection, String[] selectionArgs) { throw new UnsupportedOperationException(); }
    @Override public int update(Uri uri, ContentValues values, String selection, String[] selectionArgs) { throw new UnsupportedOperationException(); }
}
