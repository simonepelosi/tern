package so.stencil.platform;

import static android.view.ViewGroup.LayoutParams.MATCH_PARENT;
import static so.stencil.platform.StencilActivity.nativeWebEvent;
import static so.stencil.platform.StencilActivity.nativeWebSnapshot;

import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.PixelFormat;
import android.graphics.PorterDuff;
import android.media.Image;
import android.media.ImageReader;
import android.net.Uri;
import android.net.http.SslError;
import android.os.Handler;
import android.os.Looper;
import android.util.AndroidRuntimeException;
import android.util.LongSparseArray;
import android.view.MotionEvent;
import android.view.Surface;
import android.view.View;
import android.view.ViewGroup;
import android.webkit.CookieManager;
import android.webkit.RenderProcessGoneDetail;
import android.webkit.SslErrorHandler;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebStorage;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.webkit.WebViewDatabase;
import java.util.concurrent.Executor;
import java.util.concurrent.Executors;

/** The activity's embedded pages. Only snapshot readback leaves the UI thread. */
final class WebViews {
    // nativeWebEvent kinds.
    private static final int TITLE = 0, URL = 1, PROGRESS = 2, FAILED = 3, GONE = 4,
            HISTORY = 5, FOCUS = 6, PAINTED = 7, SCROLLED = 8, SNAPSHOT = 9, POINTER_FOCUS = 10;
    private static final String[] ALLOWED_PREFIXES = {
        "https://", "http://", "data:text/html,", "data:text/html;"
    };

    private final StencilActivity activity;
    private final LongSparseArray<Page> pages = new LongSparseArray<>();
    private boolean paused;

    WebViews(StencilActivity activity) {
        this.activity = activity;
    }

    // loadUrl bypasses shouldOverrideUrlLoading; enforce the same policy at both entries.
    static boolean allowed(String url) {
        if (url.equalsIgnoreCase("about:blank")) {
            return true;
        }
        for (String prefix : ALLOWED_PREFIXES) {
            if (url.regionMatches(true, 0, prefix, 0, prefix.length())) {
                return true;
            }
        }
        return false;
    }

    private WebView newView() {
        try {
            return new WebView(activity);
        } catch (AndroidRuntimeException | UnsupportedOperationException e) {
            // Missing or disabled system WebView provider, or a device without one.
            return null;
        }
    }

    /** The layer survives a lost renderer. Reload builds a fresh WebView in its place. */
    private final class Page extends WebViewClient {
        final long id;
        final String profile;
        final WebLayer layer = new WebLayer(activity);
        WebView web;
        String address;
        String pending; // What the main frame is loading, until it commits.
        boolean isolated, scrollbars = true, interactive = true, focusPending, scrollPending;
        boolean pressing; // A press is giving the page focus.
        float scale;
        double scrollY;

        Page(long id, String url, String store, boolean privatePage) {
            this.id = id;
            profile = WebProfiles.name(store, privatePage);
            address = url;
            layer.setVisibility(View.INVISIBLE);
            layer.setDescendantFocusability(ViewGroup.FOCUS_BLOCK_DESCENDANTS);
        }

        private void emit(int kind, String value, double a, double b) {
            nativeWebEvent(id, kind, value, a, b);
        }

        private void emit(int kind, double a) {
            emit(kind, null, a, 0);
        }

        private void fail(String message, int code) {
            emit(FAILED, message, code, 0);
            emit(PROGRESS, 1);
        }

        void load(String url) {
            if (!allowed(url)) {
                fail(null, 0);
                return;
            }
            address = url;
            if (web == null) {
                web = newView();
                if (web == null) {
                    fail(null, 1);
                    return;
                }
                if (profile != null && !(isolated = WebProfiles.attach(web, profile))) {
                    web.destroy();
                    web = null;
                    fail(null, 2);
                    return;
                }
                attach(web);
            }
            pending = url;
            web.loadUrl(url);
        }

        private void attach(WebView view) {
            WebSettings s = view.getSettings();
            s.setAllowFileAccess(false);
            s.setAllowContentAccess(false);
            s.setJavaScriptEnabled(true);
            s.setDomStorageEnabled(true);
            s.setUseWideViewPort(true);
            s.setLoadWithOverviewMode(true);
            s.setBuiltInZoomControls(true);
            s.setDisplayZoomControls(false);
            view.setWebViewClient(this);
            view.setWebChromeClient(new WebChromeClient() {
                @Override
                public void onReceivedTitle(WebView src, String title) {
                    if (src == web) emit(TITLE, title == null ? "" : title, 0, 0);
                }

                @Override
                public void onProgressChanged(WebView src, int progress) {
                    if (src == web) emit(PROGRESS, progress / 100.0);
                }
            });
            view.setDownloadListener((url, agent, disp, mime, len) -> {
                if (view == web) fail(null, 0);
            });
            view.setOnFocusChangeListener((v, focused) -> {
                if (v != web) return;
                if (focused && pressing) emit(POINTER_FOCUS, 0);
                else emit(FOCUS, focused ? 1 : 0);
            });
            view.setOnTouchListener((v, event) -> {
                if (event.getActionMasked() == MotionEvent.ACTION_DOWN) {
                    pressing = true;
                    v.requestFocus();
                    pressing = false;
                }
                return false; // WebView handles selection, scroll, and pinch.
            });
            scale = view.getResources().getDisplayMetrics().density;
            scrollY = 0;
            view.setOnScrollChangeListener((v, x, y, oldX, oldY) -> {
                if (v == web && y != oldY && !scrollPending) {
                    scrollPending = true;
                    v.postOnAnimation(reportScroll);
                }
            });
            applyScrollbars();
            layer.addView(view, MATCH_PARENT, MATCH_PARENT);
            if (paused) view.onPause();
            updateFocus();
        }

        void applyScrollbars() {
            if (web != null) {
                web.setVerticalScrollBarEnabled(scrollbars);
                web.setHorizontalScrollBarEnabled(scrollbars);
            }
        }

        void updateFocus() {
            boolean enabled = interactive && layer.getVisibility() == View.VISIBLE;
            layer.setDescendantFocusability(enabled ? ViewGroup.FOCUS_AFTER_DESCENDANTS
                    : ViewGroup.FOCUS_BLOCK_DESCENDANTS);
            if (!enabled) {
                layer.clearFocus();
            } else if (focusPending && web != null) {
                focusPending = false;
                web.requestFocus();
            }
        }

        void release() {
            if (web == null) return;
            layer.clearFocus();
            WebView old = web;
            web = null;
            old.removeCallbacks(reportScroll);
            scrollPending = false;
            layer.removeView(old);
            old.destroy();
        }

        void close() {
            release();
            layer.detach();
            if (isolated) WebProfiles.close(profile);
        }

        @Override
        public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
            boolean main = view == web && request.isForMainFrame();
            String url = request.getUrl().toString();
            if (allowed(url)) {
                if (main) pending = url;
                return false;
            }
            if (main) fail(null, 0);
            return true;
        }

        @Override
        public void onReceivedError(WebView view, WebResourceRequest req, WebResourceError err) {
            if (view == web && req.isForMainFrame()) fail(err.getDescription().toString(), 0);
        }

        // A canceled load reports no error of its own. The page fails only when
        // the refused certificate is its server's, not a subresource's.
        @Override
        public void onReceivedSslError(WebView view, SslErrorHandler handler, SslError error) {
            handler.cancel();
            if (view != web || pending == null) return;
            String server = Uri.parse(pending).getAuthority();
            if (server != null && server.equalsIgnoreCase(Uri.parse(error.getUrl()).getAuthority())) {
                fail(error.toString(), 0);
            }
        }

        @Override
        public boolean onRenderProcessGone(WebView view, RenderProcessGoneDetail detail) {
            if (view == web) {
                release();
                emit(HISTORY, 0);
                emit(GONE, detail.didCrash() ? 1 : 0);
            }
            return true;
        }

        @Override
        public void doUpdateVisitedHistory(WebView view, String url, boolean reload) {
            if (view == web) {
                address = url;
                pending = null;
                emit(URL, url, 0, 0);
                emit(HISTORY, null, view.canGoBack() ? 1 : 0, view.canGoForward() ? 1 : 0);
            }
        }

        @Override
        public void onPageCommitVisible(WebView view, String url) {
            if (view == web) emit(PAINTED, 0);
        }

        @Override
        public void onScaleChanged(WebView view, float oldScale, float newScale) {
            if (view == web) scale = newScale;
        }

        private final Runnable reportScroll = () -> {
            scrollPending = false;
            if (web == null) return;
            double y = web.getScrollY() / (double) scale;
            if (Math.abs(y - scrollY) >= 1) {
                emit(SCROLLED, null, y, y > scrollY ? 1 : 0);
                scrollY = y;
            }
        };
    }

    void create(long id, String url, String store, boolean privatePage) {
        Page page = new Page(id, url, store, privatePage);
        pages.put(id, page);
        page.load(url);
    }

    void navigate(long id, String url) {
        Page page = pages.get(id);
        if (page != null) page.load(url);
    }

    void go(long id, int nav) {
        Page page = pages.get(id);
        if (page == null) return;
        if (page.web == null) {
            if (nav == 2) page.load(page.address);
            return;
        }
        switch (nav) {
            case 0: page.web.goBack(); break;
            case 1: page.web.goForward(); break;
            case 2:
                page.pending = page.address;
                page.web.reload();
                break;
            case 3:
                page.web.stopLoading();
                page.emit(PROGRESS, 1);
                break;
        }
    }

    void visible(long id, boolean on) {
        Page page = pages.get(id);
        if (page == null) return;
        if (!on) page.focusPending = false;
        page.layer.setVisibility(on ? View.VISIBLE : View.INVISIBLE);
        page.updateFocus();
    }

    void focus(long id, boolean on) {
        Page page = pages.get(id);
        if (page == null) return;
        // A click activating a passive page can precede its next placement.
        page.focusPending = on;
        if (on) page.updateFocus();
        else page.layer.clearFocus();
    }

    void place(long id, int x, int y, int width, int height, float[] look) {
        Page page = pages.get(id);
        if (page == null) return;
        page.layer.place(x, y, width, height, look);
        if (look != null) {
            page.interactive = look[1] != 0;
            page.scrollbars = look[3] != 0;
            page.applyScrollbars();
            page.updateFocus();
        }
    }

    void order(long[] ids) {
        for (long id : ids) {
            Page page = pages.get(id);
            if (page != null) page.layer.bringToFront();
        }
    }

    void destroy(long id) {
        Page page = pages.get(id);
        if (page != null) {
            pages.remove(id);
            page.close();
        }
    }

    void destroyAll() {
        for (int i = 0; i < pages.size(); i++) pages.valueAt(i).close();
        pages.clear();
    }

    void setPaused(boolean paused) {
        this.paused = paused;
        for (int i = 0; i < pages.size(); i++) {
            WebView web = pages.valueAt(i).web;
            if (web != null) {
                if (paused) web.onPause();
                else web.onResume();
            }
        }
    }

    void clearData(String store) {
        if (WebView.getCurrentWebViewPackage() == null) return;
        if (store != null) {
            WebProfiles.clear(WebProfiles.name(store, false), null);
            return;
        }
        CookieManager.getInstance().removeAllCookies(null);
        WebStorage.getInstance().deleteAllData();
        WebViewDatabase.getInstance(activity).clearHttpAuthUsernamePassword();
        // clearCache affects the calling view's profile.
        for (int i = 0; i < pages.size(); i++) {
            Page page = pages.valueAt(i);
            if (page.web != null && page.profile == null) {
                page.web.clearCache(true);
                return;
            }
        }
        WebView temporary = newView();
        if (temporary != null) {
            temporary.clearCache(true);
            temporary.destroy();
        }
    }

    // One readback per page, at most two surfaces across all pages. A 1440 x 3000
    // viewport becomes 737 x 1536 (4.3 MiB) without cropping its visible area.
    private static final int SNAPSHOT_EDGE = 1536;
    private static final Executor READBACK = Executors.newSingleThreadExecutor(
            task -> new Thread(task, "stencil-web-snapshot"));
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final LongSparseArray<Snapshot> snapshots = new LongSparseArray<>();

    static int snapshotExtent(int extent, int other) {
        int longest = Math.max(extent, other);
        if (longest <= SNAPSHOT_EDGE) return extent;
        return Math.max(1, (int) Math.round((double) SNAPSHOT_EDGE * extent / longest));
    }

    void snapshot(long id) {
        Snapshot pending = snapshots.get(id);
        if (pending != null) {
            pending.again = true;
            return;
        }
        Page page = pages.get(id);
        WebView web = page == null ? null : page.web;
        if (web == null || !web.isAttachedToWindow() || web.getWidth() == 0
                || web.getHeight() == 0 || snapshots.size() >= 2) {
            nativeWebEvent(id, SNAPSHOT, null, 0, 0);
            return;
        }
        Snapshot shot = new Snapshot(id, web);
        snapshots.put(id, shot);
        shot.draw();
    }

    private final class Snapshot {
        final long id;
        final WebView web;
        final Runnable timeout = () -> transfer(false);
        ImageReader reader;
        boolean again;

        Snapshot(long id, WebView web) {
            this.id = id;
            this.web = web;
        }

        void draw() {
            int w = web.getWidth(), h = web.getHeight();
            int width = snapshotExtent(w, h), height = snapshotExtent(h, w);
            try {
                // Record just the page, not a window crop: frozen pages still need
                // captures through an invisible parent, without holes or siblings.
                reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 1);
                reader.setOnImageAvailableListener(image -> transfer(true), ui);
                Surface surface = reader.getSurface();
                Canvas canvas = surface.lockHardwareCanvas();
                try {
                    canvas.drawColor(Color.TRANSPARENT, PorterDuff.Mode.CLEAR);
                    canvas.scale((float) width / w, (float) height / h);
                    canvas.translate(-web.getScrollX(), -web.getScrollY());
                    web.draw(canvas);
                } finally {
                    surface.unlockCanvasAndPost(canvas);
                }
                // A dropped render need not produce an image callback.
                ui.postDelayed(timeout, 1000);
            } catch (IllegalArgumentException | IllegalStateException | UnsupportedOperationException
                    | Surface.OutOfResourcesException | OutOfMemoryError e) {
                if (reader == null) finish();
                else transfer(false);
            }
        }

        void transfer(boolean ready) {
            ImageReader source = reader;
            if (source == null) return; // A callback raced the timeout.
            reader = null;
            ui.removeCallbacks(timeout);
            Page page = pages.get(id);
            boolean copy = ready && page != null && page.web == web;
            READBACK.execute(() -> {
                try (ImageReader owned = source;
                        Image image = copy ? owned.acquireNextImage() : null) {
                    if (image != null && image.getFormat() == PixelFormat.RGBA_8888) {
                        Image.Plane plane = image.getPlanes()[0];
                        if (plane.getPixelStride() == 4) {
                            nativeWebSnapshot(id, image.getWidth(), image.getHeight(),
                                    plane.getRowStride(), plane.getBuffer());
                        }
                    }
                } catch (IllegalArgumentException | IllegalStateException | UnsupportedOperationException
                        | OutOfMemoryError e) {
                    // No pixels staged: finish reports a failed capture.
                } finally {
                    ui.post(this::finish);
                }
            });
        }

        void finish() {
            snapshots.remove(id);
            Page page = pages.get(id);
            // Only the UI thread can tell if the renderer survived the readback.
            nativeWebEvent(id, SNAPSHOT, null, page == null ? -1 : page.web == web ? 1 : 0, 0);
            if (again && page != null) snapshot(id);
        }
    }
}
