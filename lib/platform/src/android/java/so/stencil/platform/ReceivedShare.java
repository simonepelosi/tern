package so.stencil.platform;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.Set;

/**
 * Where the images other apps share with this one are copied, and what each copy
 * is named: a directory per share under the cache's {@link #DIR}, named by the
 * time it was made so shares sort by age. Plain Java, so the host JVM tests it
 * (tools/android/test-input.sh).
 */
final class ReceivedShare {
    /** The cache directory holding the shares. */
    static final String DIR = "received";
    /** Most items one share delivers. */
    static final int MAX_ITEMS = 10;
    /** A share's copies are kept this long: the app may still be uploading them. */
    static final long KEEP_MILLIS = 24L * 60 * 60 * 1000;
    /** The name of an item whose provider names none. */
    static final String UNNAMED = "image";
    // Longest name in UTF-8 bytes, under the file system's 255 with room for "-NN".
    private static final int MAX_NAME_BYTES = 200;

    private ReceivedShare() {}

    /** Whether a share of type {@code type} is of text: a link, a quote, a text file. */
    static boolean isText(String type) {
        return type != null && type.regionMatches(true, 0, "text/", 0, 5);
    }

    /** The original selection, including indentation and line breaks; null if blank. */
    static String text(CharSequence extra) {
        String text = extra == null ? "" : extra.toString();
        return text.trim().isEmpty() ? null : text;
    }

    /**
     * The items a share carries, in the sender's order: its EXTRA_STREAM's, else
     * its ClipData's (senders fill in either or both); repeats and nulls dropped,
     * at most {@link #MAX_ITEMS}.
     */
    static <T> ArrayList<T> items(List<T> stream, List<T> clip) {
        ArrayList<T> items = new ArrayList<>();
        add(items, stream);
        if (items.isEmpty()) {
            add(items, clip);
        }
        return items;
    }

    private static <T> void add(ArrayList<T> items, List<T> from) {
        for (T item : from) {
            if (items.size() == MAX_ITEMS) {
                return;
            }
            if (item != null && !items.contains(item)) {
                items.add(item);
            }
        }
    }

    /**
     * A new, empty share directory under {@code root} made at {@code now}, after the
     * shares there older than {@link #KEEP_MILLIS} are deleted.
     */
    static File newShareDir(File root, long now) throws IOException {
        if (!root.mkdirs() && !root.isDirectory()) {
            throw new IOException("cannot make " + root);
        }
        prune(root, now);
        // Two shares within one millisecond take the next free one.
        for (long id = now; id < now + 1000; id++) {
            File dir = new File(root, String.format(Locale.ROOT, "%013d", id));
            if (dir.mkdir()) {
                return dir;
            }
        }
        throw new IOException("no free share directory in " + root);
    }

    /** Deletes the shares under {@code root} older than {@link #KEEP_MILLIS} at {@code now}. */
    static void prune(File root, long now) {
        File[] shares = root.listFiles();
        if (shares == null) {
            return;
        }
        for (File share : shares) {
            long made;
            try {
                made = Long.parseLong(share.getName());
            } catch (NumberFormatException e) {
                made = share.lastModified();
            }
            if (now - made > KEEP_MILLIS) {
                delete(share);
            }
        }
    }

    private static void delete(File file) {
        File[] children = file.listFiles();
        if (children != null) {
            for (File child : children) {
                delete(child);
            }
        }
        file.delete();
    }

    /**
     * The copy's name for an item its provider names {@code display} (null: none)
     * whose type's usual extension is {@code extension} (null: unknown): one safe
     * path segment, with that extension when the name has none, and unlike every
     * name in {@code taken} (lowercase, as case-insensitive file systems the copy
     * may travel to compare them), which it joins.
     */
    static String fileName(String display, String extension, Set<String> taken) {
        String name = segment(display == null ? "" : display);
        if (name.isEmpty()) {
            name = UNNAMED;
        }
        int dot = name.lastIndexOf('.');
        boolean named = dot > 0 && isExtension(name.substring(dot + 1));
        String base = named ? name.substring(0, dot) : name;
        String suffix = named ? name.substring(dot) : "";
        if (!named && extension != null && isExtension(extension)) {
            suffix = "." + extension;
        }
        base = truncate(base, MAX_NAME_BYTES - utf8Length(suffix));
        if (base.isEmpty()) {
            base = UNNAMED;
        }
        String candidate = base + suffix;
        for (int n = 2; taken.contains(candidate.toLowerCase(Locale.ROOT)); n++) {
            candidate = base + "-" + n + suffix;
        }
        taken.add(candidate.toLowerCase(Locale.ROOT));
        return candidate;
    }

    /**
     * {@code name} as one path segment that is no hidden file, "." or "..": path
     * separators, characters other systems reserve, control and format characters
     * (a right-to-left override could disguise the extension) and lone surrogates
     * become '_', and leading dots and surrounding spaces and dots go.
     */
    static String segment(String name) {
        StringBuilder out = new StringBuilder(name.length());
        for (int at = 0; at < name.length(); ) {
            int c = name.codePointAt(at);
            at += Character.charCount(c);
            int type = Character.getType(c);
            if (type == Character.CONTROL || type == Character.FORMAT
                    || type == Character.SURROGATE || "/\\:*?\"<>|".indexOf(c) >= 0) {
                out.append('_');
            } else {
                out.appendCodePoint(c);
            }
        }
        int start = 0;
        int end = out.length();
        while (start < end && (out.charAt(start) == '.' || Character.isWhitespace(out.charAt(start)))) {
            start++;
        }
        while (end > start && (out.charAt(end - 1) == '.' || Character.isWhitespace(out.charAt(end - 1)))) {
            end--;
        }
        return out.substring(start, end);
    }

    /** Whether {@code text} reads as a file extension: 1 to 10 ASCII letters and digits. */
    private static boolean isExtension(String text) {
        if (text.isEmpty() || text.length() > 10) {
            return false;
        }
        for (int at = 0; at < text.length(); at++) {
            char c = text.charAt(at);
            if (!(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9')) {
                return false;
            }
        }
        return true;
    }

    /** The longest prefix of {@code text} in whole code points of at most {@code bytes} UTF-8 bytes. */
    private static String truncate(String text, int bytes) {
        int used = 0;
        for (int at = 0; at < text.length(); ) {
            int c = text.codePointAt(at);
            int length = c < 0x80 ? 1 : c < 0x800 ? 2 : c < 0x10000 ? 3 : 4;
            if (used + length > bytes) {
                return text.substring(0, at);
            }
            used += length;
            at += Character.charCount(c);
        }
        return text;
    }

    private static int utf8Length(String text) {
        return text.getBytes(StandardCharsets.UTF_8).length;
    }

    /** Copies what is left of {@code in} to the new file {@code to}, which a failure deletes. */
    static void copy(InputStream in, File to) throws IOException {
        try (OutputStream out = new FileOutputStream(to)) {
            byte[] buffer = new byte[64 * 1024];
            for (int n; (n = in.read(buffer)) > 0; ) {
                out.write(buffer, 0, n);
            }
        } catch (IOException | RuntimeException e) {
            to.delete();
            throw e;
        }
    }
}
