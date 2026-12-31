package so.stencil.platform;

import android.content.Context;
import android.content.SharedPreferences;
import android.util.AndroidRuntimeException;
import android.webkit.WebView;
import androidx.webkit.Profile;
import androidx.webkit.ProfileStore;
import androidx.webkit.WebStorageCompat;
import androidx.webkit.WebViewCompat;
import androidx.webkit.WebViewFeature;
import java.util.UUID;

/** Android WebView profiles. All operations run on the UI thread. */
final class WebProfiles {
    private static final String TEMPORARY = "stencil-temporary-";
    private static final String NAMED = "stencil-named-";
    // Whether a temporary profile was made since the last sweep that left none.
    private static final String LEFTOVERS = "temporary";

    private WebProfiles() {}

    // Null selects the user's default store. Never interpret a script-supplied
    // name as a provider profile name, even if it looks like a temporary one.
    static String name(String store, boolean temporary) {
        if (temporary) return TEMPORARY + UUID.randomUUID();
        return store == null ? null : NAMED + store;
    }

    static boolean attach(WebView view, String name) {
        if (name == null) return true;
        if (!WebViewFeature.isFeatureSupported(WebViewFeature.MULTI_PROFILE)) return false;
        if (name.startsWith(TEMPORARY)) {
            SharedPreferences prefs = prefs(view.getContext());
            // On disk before the profile is: a crash must not lose track of it.
            if (!prefs.getBoolean(LEFTOVERS, false)) {
                prefs.edit().putBoolean(LEFTOVERS, true).commit();
            }
        }
        WebViewCompat.setProfile(view, name);
        return true;
    }

    private static SharedPreferences prefs(Context context) {
        return context.getSharedPreferences("stencil-web-profiles", Context.MODE_PRIVATE);
    }

    // Run before the first page of a new process, even on launches without
    // embeds. A provider can retain a destroyed view's profile until exit.
    // Asking the provider loads it, so only after a run that made one.
    static void onStartup(Context context) {
        SharedPreferences prefs = prefs(context);
        if (!prefs.getBoolean(LEFTOVERS, false)) return;
        try {
            if (WebView.getCurrentWebViewPackage() == null
                    || !WebViewFeature.isFeatureSupported(WebViewFeature.MULTI_PROFILE)) return;
            ProfileStore store = ProfileStore.getInstance();
            boolean clean = true;
            for (String old : store.getAllProfileNames()) {
                if (!old.startsWith(TEMPORARY)) continue;
                try {
                    store.deleteProfile(old);
                } catch (IllegalStateException retained) {
                    clean = false; // The next launch tries again.
                }
            }
            if (clean) prefs.edit().remove(LEFTOVERS).apply();
        } catch (AndroidRuntimeException | UnsupportedOperationException unavailable) {
            // A missing provider must not prevent the terminal from starting.
        }
    }

    // NativeActivity may exit the process from super.onDestroy(). Do not post
    // deletion to the next main-loop turn. Retry retained profiles next launch.
    static void close(String name) {
        if (name == null || !name.startsWith(TEMPORARY)) return;
        try {
            ProfileStore.getInstance().deleteProfile(name);
        } catch (IllegalStateException retained) {
            clear(name, null);
        }
    }

    static void clear(String name, Runnable done) {
        if (!WebViewFeature.isFeatureSupported(WebViewFeature.MULTI_PROFILE)) return;
        Profile profile = ProfileStore.getInstance().getProfile(name);
        if (profile == null) return;
        if (WebViewFeature.isFeatureSupported(WebViewFeature.DELETE_BROWSING_DATA)) {
            WebStorageCompat.deleteBrowsingData(profile.getWebStorage(), () -> {
                if (done != null) done.run();
            });
        } else {
            profile.getWebStorage().deleteAllData();
            profile.getCookieManager().removeAllCookies(removed -> {
                if (done != null) done.run();
            });
        }
    }
}
