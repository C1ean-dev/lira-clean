package dev.lira.clean;

import android.content.pm.PackageInfo;
import android.content.pm.PackageManager;
import android.content.pm.Signature;
import android.os.Build;
import java.security.MessageDigest;
import java.util.HashSet;
import java.util.Set;

/**
 * Compara a assinatura do APK baixado com a do aplicativo instalado.
 *
 * O Android só atualiza por cima quando os certificados são os mesmos; sem
 * esta checagem, uma prévia assinada com outra chave (por exemplo a chave
 * temporária de um runner do CI) caía no "App não instalado" do sistema, sem
 * explicar o motivo. A comparação usa o SHA-256 de cada certificado atual.
 */
final class UpdateSignature {
    static final int COMPATIBLE = 0;
    static final int DIFFERENT = 1;
    static final int UNREADABLE = 2;

    private UpdateSignature() {}

    /** Lógica pura, separada da leitura via PackageManager para ser testável. */
    static int compare(Set<String> installed, Set<String> archive) {
        if (installed == null || installed.isEmpty() || archive == null || archive.isEmpty()) {
            return UNREADABLE;
        }
        return installed.equals(archive) ? COMPATIBLE : DIFFERENT;
    }

    static int check(PackageManager packages, String packageName, String archivePath) {
        if (packages == null || packageName == null || archivePath == null || archivePath.isEmpty()) {
            return UNREADABLE;
        }
        int flags = Build.VERSION.SDK_INT >= 28
                ? PackageManager.GET_SIGNING_CERTIFICATES
                : PackageManager.GET_SIGNATURES;
        try {
            PackageInfo installed = packages.getPackageInfo(packageName, flags);
            PackageInfo archive = packages.getPackageArchiveInfo(archivePath, flags);
            if (archive == null || !packageName.equals(archive.packageName)) return UNREADABLE;
            return compare(certificates(installed), certificates(archive));
        } catch (PackageManager.NameNotFoundException | RuntimeException unavailable) {
            return UNREADABLE;
        }
    }

    static Set<String> certificates(PackageInfo info) {
        Set<String> fingerprints = new HashSet<>();
        if (info == null) return fingerprints;
        Signature[] signatures;
        if (Build.VERSION.SDK_INT >= 28 && info.signingInfo != null) {
            // Assinantes atuais: são eles que o Android exige iguais na
            // atualização (histórico de rotação não autoriza outra chave).
            signatures = info.signingInfo.getApkContentsSigners();
        } else {
            signatures = info.signatures;
        }
        if (signatures == null) return fingerprints;
        for (Signature signature : signatures) {
            if (signature == null) continue;
            String fingerprint = fingerprint(signature.toByteArray());
            if (!fingerprint.isEmpty()) fingerprints.add(fingerprint);
        }
        return fingerprints;
    }

    static String fingerprint(byte[] certificate) {
        if (certificate == null || certificate.length == 0) return "";
        try {
            byte[] digest = MessageDigest.getInstance("SHA-256").digest(certificate);
            StringBuilder hex = new StringBuilder(digest.length * 2);
            for (byte value : digest) hex.append(String.format("%02x", value));
            return hex.toString();
        } catch (java.security.NoSuchAlgorithmException unavailable) {
            return "";
        }
    }
}
