package so.stencil.platform;

import android.graphics.Canvas;
import android.graphics.Paint;
import android.graphics.Path;
import android.graphics.PorterDuff;
import android.graphics.PorterDuffXfermode;
import android.graphics.Rect;
import android.graphics.Region;
import android.view.Gravity;
import android.view.MotionEvent;
import android.view.View;
import android.widget.FrameLayout;

/** One page above the native surface, with the same origin and pixel units. */
final class WebLayer extends FrameLayout {
    private final FrameLayout stack;
    private final Rect clip = new Rect();
    private final Path outline = new Path();
    private final Path holes = new Path();
    private final Paint clear = new Paint(Paint.ANTI_ALIAS_FLAG);
    private final float[] radii = new float[8];
    private final Region hit = new Region();
    private final Region scratch = new Region();
    private boolean hitDirty;
    private float[] style;

    WebLayer(StencilActivity activity) {
        super(activity);
        clear.setXfermode(new PorterDuffXfermode(PorterDuff.Mode.CLEAR));
        stack = activity.surfaceStack;
        stack.addView(this, new LayoutParams(0, 0, Gravity.TOP | Gravity.LEFT));
    }

    void detach() {
        stack.removeView(this);
    }

    @Override
    public void onViewAdded(View page) {
        super.onViewAdded(page);
        // A renderer restart replaces the child but not its placement.
        if (style != null) sizePage(page, getLayoutParams().width, getLayoutParams().height);
    }

    private void sizePage(View page, int width, int height) {
        // A tab can start without a layout; a 1px viewport makes Chromium stay zoomed in.
        int w = (int) style[4];
        int h = (int) style[5];
        if (w <= 0 || h <= 0 || width <= 0 || height <= 0) return;
        // Fit the cached layout viewport to the destination, not the reverse.
        LayoutParams viewport = (LayoutParams) page.getLayoutParams();
        if (viewport.width != w || viewport.height != h) {
            viewport.gravity = Gravity.TOP | Gravity.LEFT;
            viewport.width = w;
            viewport.height = h;
            page.setLayoutParams(viewport);
        }
        page.setPivotX(0);
        page.setPivotY(0);
        page.setScaleX((float) width / w);
        page.setScaleY((float) height / h);
    }

    void place(int x, int y, int width, int height, float[] look) {
        setTranslationX(x);
        setTranslationY(y);
        if (look != null) {
            // Alpha, pointer, wheel, scrollbars, viewport width and height;
            // four corner radii, then the surface clip and rounded holes.
            style = look;
            setAlpha(look[0]);
        }
        LayoutParams box = (LayoutParams) getLayoutParams();
        boolean resized = box.width != width || box.height != height;
        if (resized) {
            box.width = width;
            box.height = height;
            setLayoutParams(box);
        }
        if (resized || look != null) {
            if (getChildCount() != 0) sizePage(getChildAt(0), width, height);
            outline.rewind();
            if (style[6] != 0 || style[7] != 0 || style[8] != 0 || style[9] != 0) {
                roundRect(outline, 0, 0, width, height, 6);
            }
        }
        // A move without a style update still moves beneath the fixed clip and holes.
        int left = Math.max(0, Math.round(style[10] - x));
        int top = Math.max(0, Math.round(style[11] - y));
        int right = Math.min(width, Math.round(style[12] - x));
        int bottom = Math.min(height, Math.round(style[13] - y));
        if (!resized && look == null && style.length == 14
                && clip.left == left && clip.top == top
                && clip.right == right && clip.bottom == bottom) {
            return; // Translation alone does not invalidate the page's display list.
        }
        clip.set(left, top, right, bottom);
        holes.rewind();
        for (int i = 14; i < style.length; i += 8) {
            roundRect(holes, style[i] - x, style[i + 1] - y,
                    style[i + 2] - x, style[i + 3] - y, i + 4);
        }
        hitDirty = true;
        invalidate();
    }

    private void roundRect(Path path, float left, float top, float right, float bottom, int start) {
        for (int i = 0; i < 4; ++i) radii[2 * i] = radii[2 * i + 1] = style[start + i];
        path.addRoundRect(left, top, right, bottom, radii, Path.Direction.CW);
    }

    @Override
    protected void dispatchDraw(Canvas canvas) {
        if (!holes.isEmpty() && visibleRegion().isEmpty()) return;
        int save = canvas.save();
        if (canvas.clipRect(clip) && (outline.isEmpty() || canvas.clipPath(outline))) {
            // Hardware WebView can draw through a nonrectangular difference clip.
            // Cut overlays out of the finished page, never out of the views below it.
            if (!holes.isEmpty()) canvas.saveLayer(null, null);
            super.dispatchDraw(canvas);
            if (!holes.isEmpty()) canvas.drawPath(holes, clear);
        }
        canvas.restoreToCount(save);
    }

    private Region visibleRegion() {
        if (hitDirty) {
            if (outline.isEmpty()) hit.set(clip);
            else {
                scratch.set(clip);
                hit.setPath(outline, scratch);
            }
            if (!holes.isEmpty()) {
                scratch.setPath(holes, hit);
                hit.op(scratch, Region.Op.DIFFERENCE);
            }
            hitDirty = false;
        }
        return hit;
    }

    // Native input already let this event through; pick the topmost painted page.
    private boolean accepts(MotionEvent event) {
        return getAlpha() != 0 && style[event.getActionMasked() == MotionEvent.ACTION_SCROLL ? 2 : 1] != 0
                && visibleRegion().contains((int) event.getX(), (int) event.getY());
    }

    @Override
    public boolean dispatchTouchEvent(MotionEvent event) {
        return (event.getActionMasked() != MotionEvent.ACTION_DOWN || accepts(event))
                && super.dispatchTouchEvent(event);
    }

    @Override
    public boolean onInterceptHoverEvent(MotionEvent event) {
        return !accepts(event);
    }

    @Override
    protected boolean dispatchGenericPointerEvent(MotionEvent event) {
        return accepts(event) && super.dispatchGenericPointerEvent(event);
    }
}
