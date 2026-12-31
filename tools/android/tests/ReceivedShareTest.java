package so.stencil.platform;

import java.io.ByteArrayInputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;

/**
 * Host regression for what a share sheet's images become: which items a share
 * delivers, the names of their copies and the share directories they go to.
 */
public final class ReceivedShareTest {
    private ReceivedShareTest() {}

    private static void check(boolean ok, String what) {
        if (!ok) {
            throw new AssertionError(what);
        }
    }

    private static void equal(Object actual, Object expected, String what) {
        check(expected.equals(actual), what + ": " + actual + ", not " + expected);
    }

    /** EXTRA_STREAM wins over ClipData; nulls and repeats go; at most MAX_ITEMS, in order. */
    private static void checkItems() {
        equal(ReceivedShare.items(Arrays.asList("a", null, "b", "a"), Arrays.asList("c")),
                Arrays.asList("a", "b"), "stream items");
        equal(ReceivedShare.items(Arrays.asList((String) null), Arrays.asList("c", "d")),
                Arrays.asList("c", "d"), "clip items when the stream has none");
        List<Integer> many = new ArrayList<>();
        for (int i = 0; i < 25; i++) {
            many.add(i);
        }
        List<Integer> items = ReceivedShare.items(many, new ArrayList<Integer>());
        equal(items.size(), ReceivedShare.MAX_ITEMS, "capped items");
        equal(items.get(ReceivedShare.MAX_ITEMS - 1), ReceivedShare.MAX_ITEMS - 1, "first items kept");
    }

    /** Names are one safe segment, gain the type's extension and never collide. */
    private static void checkNames() {
        HashSet<String> taken = new HashSet<>();
        equal(ReceivedShare.fileName("IMG_1.JPG", "jpg", taken), "IMG_1.JPG", "kept name");
        equal(ReceivedShare.fileName("img_1.jpg", "jpg", taken), "img_1-2.jpg", "case-insensitive repeat");
        equal(ReceivedShare.fileName("IMG_1.JPG", "jpg", taken), "IMG_1-3.JPG", "second repeat");
        equal(ReceivedShare.fileName("Screenshot", "png", taken), "Screenshot.png", "extension from type");
        equal(ReceivedShare.fileName(null, "png", taken), "image.png", "unnamed");
        equal(ReceivedShare.fileName(null, null, taken), "image", "unnamed, unknown type");
        equal(ReceivedShare.fileName("../../files/secret", "png", taken), "_.._files_secret.png",
                "path separators");
        equal(ReceivedShare.fileName("..", "gif", taken), "image.gif", "parent directory");
        equal(ReceivedShare.fileName(".hidden", null, taken), "hidden", "hidden file");
        equal(ReceivedShare.fileName("a\u202Egnp.exe", null, taken), "a_gnp.exe", "bidi override");
        equal(ReceivedShare.fileName("x\0y.jpg", null, taken), "x_y.jpg", "control character");
        equal(ReceivedShare.fileName("photo", "../x", taken), "photo", "unsafe extension");
        equal(ReceivedShare.fileName("v1.2 final", "png", taken), "v1.2 final.png",
                "a dot that starts no extension");

        StringBuilder long_ = new StringBuilder();
        for (int i = 0; i < 300; i++) {
            long_.append('\u00e9');
        }
        String name = ReceivedShare.fileName(long_ + ".heic", null, taken);
        check(name.endsWith(".heic"), "long name keeps its extension: " + name);
        check(name.getBytes(java.nio.charset.StandardCharsets.UTF_8).length <= 200,
                "long name fits: " + name.length());
    }

    /** Nonblank selections keep their whitespace; text types are told from the rest. */
    private static void checkText() {
        equal(ReceivedShare.text(" https://x.com/a/1\n"), " https://x.com/a/1\n", "shared link");
        equal(ReceivedShare.text(new StringBuilder("\n\tif ready:\n\t    return value  \n")),
                "\n\tif ready:\n\t    return value  \n", "indented code selection");
        check(ReceivedShare.text(" \t\r\n") == null, "blank text is none");
        check(ReceivedShare.text("") == null, "empty text is none");
        check(ReceivedShare.text(null) == null, "no text is none");
        check(ReceivedShare.isText("text/plain") && ReceivedShare.isText("TEXT/x-log"), "text types");
        check(!ReceivedShare.isText("image/png") && !ReceivedShare.isText(null), "other types");
    }

    /** Shares older than a day go when the next is made; younger ones stay. */
    private static void checkDirs() throws IOException {
        File root = Files.createTempDirectory("received").toFile();
        try {
            long day = ReceivedShare.KEEP_MILLIS;
            long now = 10 * day;
            File old = ReceivedShare.newShareDir(root, now - day - 1);
            File young = ReceivedShare.newShareDir(root, now - day + 1);
            ReceivedShare.copy(new ByteArrayInputStream(new byte[] {1, 2, 3}), new File(old, "a.png"));
            File first = ReceivedShare.newShareDir(root, now);
            File second = ReceivedShare.newShareDir(root, now);
            check(!old.exists(), "a share over a day old is deleted");
            check(young.isDirectory(), "a share under a day old stays");
            check(first.isDirectory() && second.isDirectory() && !first.equals(second),
                    "shares made at once get their own directories");
            check(young.getName().compareTo(first.getName()) < 0
                    && first.getName().compareTo(second.getName()) < 0, "shares sort by age");
            check(first.list().length == 0, "a new share is empty");

            File copy = new File(first, "b.png");
            ReceivedShare.copy(new ByteArrayInputStream(new byte[] {4, 5}), copy);
            check(Arrays.equals(Files.readAllBytes(copy.toPath()), new byte[] {4, 5}), "copied bytes");
            File broken = new File(first, "c.png");
            try {
                ReceivedShare.copy(new InputStream() {
                    @Override
                    public int read() throws IOException {
                        throw new IOException("gone");
                    }
                }, broken);
                throw new AssertionError("a failed read was copied");
            } catch (IOException expected) {
                check(!broken.exists(), "a failed copy leaves no file");
            }
        } finally {
            delete(root);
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

    public static void main(String[] args) throws IOException {
        checkItems();
        checkNames();
        checkText();
        checkDirs();
        System.out.println("Android received share regression passed");
    }
}
