package so.stencil.platform;

import android.app.Activity;
import android.app.Instrumentation;
import android.os.Bundle;
import android.webkit.CookieManager;
import android.webkit.WebView;
import androidx.webkit.ProfileStore;
import androidx.webkit.WebViewCompat;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/** Real provider and independent app data. No network or user account required. */
public final class WebProfilesTest extends Instrumentation {
    private static final String SITE = "https://example.org/";
    private static final String AGENT = WebProfiles.name("agent", false);
    private static final String OTHER = WebProfiles.name("stencil-temporary-other", false);
    private boolean relaunch;
    private WebView user, agent, other;

    @Override public void onCreate(Bundle args) {
        relaunch = Boolean.parseBoolean(args.getString("relaunch"));
        start();
    }

    private WebView open(String name) {
        WebView view = new WebView(getTargetContext());
        if (!WebProfiles.attach(view, name)) throw new AssertionError("No profile support");
        return view;
    }

    private static CookieManager cookies(WebView view) {
        return WebViewCompat.getProfile(view).getCookieManager();
    }

    private static void login(WebView view, String account) {
        cookies(view).setCookie(SITE, "session=" + account + "; Secure; HttpOnly; Max-Age=3600");
        cookies(view).flush();
        expect(view, account);
    }

    private static void expect(WebView view, String account) {
        String actual = cookies(view).getCookie(SITE);
        if (account == null ? actual != null : !("session=" + account).equals(actual)) {
            throw new AssertionError("Expected " + account + ", got " + actual);
        }
    }

    @Override public void onStart() {
        CountDownLatch cleared = new CountDownLatch(1);
        runOnMainSync(() -> {
            WebProfiles.onStartup(getTargetContext());
            if (relaunch) {
                for (String name : ProfileStore.getInstance().getAllProfileNames()) {
                    if (name.startsWith("stencil-temporary-")) {
                        throw new AssertionError("Temporary profile survived restart: " + name);
                    }
                }
                return;
            }
            user = open(null);
            login(user, "user");
            agent = open(AGENT);
            expect(agent, null);
            login(agent, "agent");
            other = open(OTHER);
            expect(other, null);
            login(other, "other");
            WebView second = open(AGENT);
            expect(second, "agent");
            second.destroy();
            WebProfiles.clear(AGENT, cleared::countDown);
        });
        if (!relaunch) {
            try {
                if (!cleared.await(10, TimeUnit.SECONDS)) throw new AssertionError("Clear timed out");
            } catch (InterruptedException e) {
                throw new AssertionError(e);
            }
        }
        runOnMainSync(() -> {
            if (relaunch) {
                user = open(null);
                agent = open(AGENT);
                other = open(OTHER);
            }
            expect(agent, null);
            expect(user, "user");
            expect(other, "other");
            user.destroy();
            agent.destroy();
            other.destroy();
            if (!relaunch) {
                String temporary = WebProfiles.name(null, true);
                WebView page = open(temporary);
                expect(page, null);
                login(page, "private");
                page.destroy();
                WebProfiles.close(temporary);
                // Leave a second profile behind, as after an abrupt process exit.
                WebView stale = open(WebProfiles.name(null, true));
                expect(stale, null);
                login(stale, "interrupted");
                stale.destroy();
            }
        });
        finish(Activity.RESULT_OK, new Bundle());
    }
}
