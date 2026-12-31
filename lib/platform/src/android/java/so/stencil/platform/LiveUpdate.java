package so.stencil.platform;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.Context;
import android.content.Intent;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.service.notification.StatusBarNotification;
import android.util.Log;
import java.io.IOException;
import java.util.Locale;
import java.util.Map;

/**
 * A host's live update: one ongoing notification per grant, tagged
 * {@code <grant>.activity}, that says what the host's agents do while the user is
 * not in the app. Native code shows the states it makes itself through it
 * (Host::live_activity, live.rs) and the messaging service those a host pushes,
 * also in a process the system started only for the message: so it is all Java,
 * the text opening with the key the app left in PushStore (LiveUpdateState). A
 * state says what its text says and nothing else: one that does not open with
 * its grant's key is not shown, whoever handed it over.
 *
 * The title is the agent's label, the sub text the phone's own label for the host
 * (the key store's, as on pushed notifications) and the text the agent's
 * message; while an agent works or waits the notification is ongoing and counts
 * the time since that began. An approval that can be answered adds Allow and Deny.
 * Both open the app with the answer (ACTION_ANSWER), which posts it: so the device
 * is unlocked first, for Deny too. A tap on the rest opens the app like a tap on
 * any of its notifications. A state that ended a turn is an ordinary notification
 * the user can swipe away, and an ended update leaves after the time it was given.
 *
 * Android 16 promotes it to a Live Update (the status bar chip, the top of the
 * shade and the lock screen): the chip counts the time, or says "Allow?" while an
 * approval waits, and a working agent shows an indeterminate bar. Older systems
 * show the same notification in the standard place.
 *
 * It has its own channel, of high importance: a post that alerts sounds and peeks
 * like one that tells of a pane waiting, which it stands in for, and does so again
 * on every such post. Every other post is silent, as a child of a group whose
 * summary alone may alert (there is none), which unlike setOnlyAlertOnce also
 * quiets a first post.
 *
 * A grant's states are numbered inside their text: one not above the last shown
 * is not shown, by the ledger pushed notifications keep (PushStore), under the
 * update's id, which only a state that opened ever advances. The app's own
 * states and the pushed ones share the numbers, and so the ledger. When the
 * ledger forgets the update's id for newer ones, its number becomes the grant's
 * floor there: a state must still exceed it.
 *
 * Whatever it is given, it posts and removes only the notification tagged with
 * the grant's update id: a pushed state reaches no other.
 *
 * The app posts from native code's thread and the service from Firebase's, hence
 * the lock.
 */
final class LiveUpdate {
    /** The activity's intent for a pressed answer: EXTRA_ANSWER to EXTRA_ASK of EXTRA_GRANT. */
    static final String ACTION_ANSWER = "so.stencil.platform.action.LIVE_UPDATE_ANSWER";
    /** The grant whose live update was answered (String). */
    static final String EXTRA_GRANT = "so.stencil.platform.extra.LIVE_UPDATE_GRANT";
    /** The id of the approval answered (String). */
    static final String EXTRA_ASK = "so.stencil.platform.extra.LIVE_UPDATE_ASK";
    /** The answer: allow-once, allow-session, deny, or opt:0..opt:3 (String). */
    static final String EXTRA_ANSWER = "so.stencil.platform.extra.LIVE_UPDATE_ANSWER";

    /** show's answer: the state shows, or a newer one does. */
    static final int SHOWN = 0;
    /** show's answer: the user turned the app's notifications, or this channel, off. */
    static final int DISABLED = 1;
    /** show's answer: the state is none whose text the grant's key opens. */
    static final int MALFORMED = 2;

    private static final String TAG = "stencil";
    private static final String CHANNEL = "live-update";
    // Apart from the app's other notifications, which a system that groups by
    // itself would otherwise file it with.
    private static final String GROUP = "live-update";
    // Android 16, which promotes ongoing notifications that ask for it.
    private static final int PROMOTED_SDK = 36;
    // What Notification.Builder.setRequestPromotedOngoing sets, a method only
    // Android 16 QPR1's SDK has: Android 16 reads the extra all the same.
    private static final String REQUEST_PROMOTED = "android.requestPromotedOngoing";
    // post's timeout for an update that has not ended.
    private static final long LIVE = -1;

    private LiveUpdate() {}

    /**
     * Whether a live update would show: the user allows the app's notifications
     * and did not turn this channel off.
     */
    static boolean enabled(Context context) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        if (!manager.areNotificationsEnabled()) {
            return false;
        }
        NotificationChannel channel = manager.getNotificationChannel(CHANNEL);
        return channel == null || channel.getImportance() != NotificationManager.IMPORTANCE_NONE;
    }

    /**
     * Shows the content state {@code json} as {@code grant}'s live update, starting
     * it or replacing what it showed, with sound and a heads-up when {@code alert}:
     * SHOWN, DISABLED or MALFORMED.
     */
    static synchronized int show(Context context, String grant, String json, boolean alert,
            LiveUpdateState.Labels labels) {
        if (!enabled(context)) {
            return DISABLED;
        }
        PushStore store = StencilActivity.pushStore(context);
        LiveUpdateState state = LiveUpdateState.read(store, grant, json, now(), labels);
        if (state == null) {
            return MALFORMED;
        }
        if (newer(store, grant, state)) {
            post(context, grant, state, alert, LIVE, labels);
        }
        return SHOWN;
    }

    /**
     * Ends {@code grant}'s live update: at once when {@code seconds} is 0, else it
     * stops being ongoing and counting, and leaves after that long. Until then it
     * shows the content state {@code json}, or what it showed when that is null,
     * does not open or is not newer. No-op without one.
     */
    static synchronized void end(Context context, String grant, String json, long seconds,
            LiveUpdateState.Labels labels) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        String id = LiveUpdateState.id(grant);
        if (seconds <= 0) {
            manager.cancel(id, 0);
            return;
        }
        Notification shown = shown(manager, id);
        if (shown == null) {
            return;
        }
        PushStore store = StencilActivity.pushStore(context);
        LiveUpdateState state = json == null ? null
                : LiveUpdateState.read(store, grant, json, now(), labels);
        if (state != null && newer(store, grant, state)) {
            post(context, grant, state, false, seconds * 1000, labels);
            return;
        }
        // The same words, as an update that ended: nothing counts, runs or asks.
        manager.notify(id, 0, builder(context, id, shown.extras.getCharSequence(
                Notification.EXTRA_TITLE), shown.extras.getCharSequence(Notification.EXTRA_TEXT),
                shown.extras.getCharSequence(Notification.EXTRA_SUB_TEXT), shown.when)
                .setOnlyAlertOnce(true)
                .setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY)
                .setTimeoutAfter(seconds * 1000)
                .build());
    }

    /**
     * Shows what a host pushed for {@code grant}: the members of a message of the
     * kind {@code activity} are its {@code event} (start, update or end), the
     * content state as a JSON string ({@code state}), {@code alert} (1 or 0) and,
     * for an end, how many seconds the final state stays ({@code dismiss_s}; 0 takes
     * the update away).
     *
     * The service hands over only a message whose id is the grant's update's
     * (LiveUpdateState.owns). The event, the alert and the seconds travel beside
     * the state, unsealed: they decide how a state the host sealed is shown, never
     * what it says.
     *
     * Dropped: a message whose state does not open with its grant's key (so one for
     * a grant without a key, and one whose text is absent, damaged or another
     * grant's), which leaves the ledger as it was; one whose state is not newer
     * than the last shown; an end of an update that does not show; and any while
     * the user is in the app, which ended the update when it came forward and
     * shows the agents itself. Nothing shows while the app may not post, as only
     * an activity can ask the user.
     */
    static synchronized void pushed(Context context, String grant, Map<String, String> data) {
        if (StencilActivity.inFront()) {
            Log.i(TAG, "pushed live update dropped: the app is in front");
            return;
        }
        PushStore store = StencilActivity.pushStore(context);
        String json = data.get("state");
        LiveUpdateState.Labels labels = (key, count) -> androidLabel(context, key, count);
        LiveUpdateState state = json == null ? null
                : LiveUpdateState.read(store, grant, json, now(), labels);
        if (state == null) {
            Log.w(TAG, "pushed live update dropped: its state does not open as its grant's");
            return;
        }
        if (!newer(store, grant, state)) {
            Log.i(TAG, "pushed live update dropped: a newer one was shown");
            return;
        }
        if (!enabled(context)) {
            Log.i(TAG, "pushed live update not shown: the app's notifications are off");
            return;
        }
        boolean alert = "1".equals(data.get("alert"));
        if (!"end".equals(data.get("event"))) {
            post(context, grant, state, alert, LIVE, labels);
            return;
        }
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        String id = LiveUpdateState.id(grant);
        long seconds = seconds(data.get("dismiss_s"));
        if (seconds <= 0) {
            manager.cancel(id, 0);
        } else if (shown(manager, id) != null) {
            post(context, grant, state, alert, seconds * 1000, labels);
        }
    }

    /** Resolves labels in the service's current Android resource configuration. */
    private static String androidLabel(Context context, String key, long count) {
        switch (key) {
            case "channel": return context.getString(R.string.live_channel);
            case "allow": return context.getString(R.string.live_allow);
            case "allow_session": return context.getString(R.string.live_allow_session);
            case "deny": return context.getString(R.string.live_deny);
            case "ask": return context.getString(R.string.live_ask);
            case "working_title": return context.getString(R.string.live_working_title);
            case "waiting_title": return context.getString(R.string.live_waiting_title);
            case "finished_title": return context.getString(R.string.live_finished_title);
            case "failed_title": return context.getString(R.string.live_failed_title);
            case "working_detail": return context.getString(R.string.live_working_detail);
            case "waiting_detail": return context.getString(R.string.live_waiting_detail);
            case "finished_detail": return context.getString(R.string.live_finished_detail);
            case "failed_detail": return context.getString(R.string.live_failed_detail);
            case "working_count": return context.getString(R.string.live_working_count, count);
            case "waiting_count": return context.getString(R.string.live_waiting_count, count);
            default: throw new IllegalArgumentException(key);
        }
    }

    /** The clock used to decide whether an approval can still be answered. */
    private static long now() {
        return System.currentTimeMillis() / 1000;
    }

    /**
     * Whether {@code state} is newer than the last one {@code grant}'s live update
     * showed, which it then becomes. One the ledger cannot record shows all the
     * same, as a pushed notification does.
     */
    private static boolean newer(PushStore store, String grant, LiveUpdateState state) {
        try {
            return state.newer(store, grant);
        } catch (IOException error) {
            Log.w(TAG, "cannot record the live update's seq", error);
            return true;
        }
    }

    /** The whole seconds {@code text} names; 0 when it names none. */
    private static long seconds(String text) {
        try {
            return text == null ? 0 : Long.parseLong(text);
        } catch (NumberFormatException malformed) {
            return 0;
        }
    }

    /** The notification tagged {@code id} in the shade, or null. */
    private static Notification shown(NotificationManager manager, String id) {
        for (StatusBarNotification posted : manager.getActiveNotifications()) {
            if (id.equals(posted.getTag())) {
                return posted.getNotification();
            }
        }
        return null;
    }

    /**
     * Posts {@code state} as {@code grant}'s live update, replacing what it showed.
     * {@code timeout} is LIVE, or the milliseconds an ended update stays: only a
     * live one whose agent works or waits is ongoing, counts and asks to be
     * promoted.
     */
    private static void post(Context context, String grant, LiveUpdateState state,
            boolean alert, long timeout, LiveUpdateState.Labels labels) {
        NotificationManager manager = context.getSystemService(NotificationManager.class);
        // The system keeps an existing channel as the user set it up.
        NotificationChannel channel = new NotificationChannel(CHANNEL, labels.get("channel", 0),
                NotificationManager.IMPORTANCE_HIGH);
        channel.setDescription(context.getString(R.string.live_channel_description));
        manager.createNotificationChannel(channel);
        String id = LiveUpdateState.id(grant);
        boolean running = timeout == LIVE && state.running();
        Notification.Builder builder =
                builder(context, id, state.title, state.text, state.host, state.since * 1000)
                .setUsesChronometer(running)
                .setOngoing(running)
                .setOnlyAlertOnce(!alert);
        if (!alert) {
            builder.setGroupAlertBehavior(Notification.GROUP_ALERT_SUMMARY);
        }
        if (timeout != LIVE) {
            builder.setTimeoutAfter(timeout);
        }
        if (running && state.ask != null) {
            if (state.askInfo != null && !state.askInfo.options.isEmpty()) {
                int count = Math.min(state.askInfo.options.size(), 3);
                for (int i = 0; i < count; i++) {
                    builder.addAction(answer(context, grant, state.ask, "opt:" + i,
                            state.askInfo.options.get(i)));
                }
            } else {
                builder.addAction(answer(context, grant, state.ask, "allow-once",
                        labels.get("allow", 0)));
                if (state.askInfo != null && state.askInfo.scopes) {
                    builder.addAction(answer(context, grant, state.ask, "allow-session",
                            labels.get("allow_session", 0)));
                }
                builder.addAction(answer(context, grant, state.ask, "deny",
                        labels.get("deny", 0)));
            }
        }
        if (running && Build.VERSION.SDK_INT >= PROMOTED_SDK) {
            Promoted.request(builder, state, labels);
        }
        manager.notify(id, 0, builder.build());
    }

    /**
     * The notification {@code id} of a live update that says {@code title}, with
     * {@code text} below and {@code host} beside the app's name (null or empty:
     * none), dated {@code when} (Unix milliseconds). A tap opens StencilActivity,
     * started when the process has none.
     */
    private static Notification.Builder builder(Context context, String id, CharSequence title,
            CharSequence text, CharSequence host, long when) {
        Intent open = new Intent(StencilNotifications.ACTION_OPEN,
                StencilNotifications.identity(id, null), context, StencilActivity.class)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                .putExtra(StencilNotifications.EXTRA_ID, id);
        Notification.Builder builder = new Notification.Builder(context, CHANNEL)
                .setSmallIcon(StencilNotifications.icon(context))
                .setContentTitle(title)
                .setWhen(when)
                .setShowWhen(true)
                .setAutoCancel(true)
                .setGroup(GROUP)
                .setContentIntent(PendingIntent.getActivity(context, 0, open,
                        StencilNotifications.PENDING));
        if (text != null && text.length() != 0) {
            builder.setContentText(text).setStyle(new Notification.BigTextStyle().bigText(text));
        }
        if (host != null && host.length() != 0) {
            builder.setSubText(host);
        }
        return builder;
    }

    /** The button {@code label} that opens the app to give {@code answer} to {@code ask}. */
    private static Notification.Action answer(Context context, String grant, String ask,
            String answer, String label) {
        Intent press = new Intent(ACTION_ANSWER,
                StencilNotifications.identity(LiveUpdateState.id(grant), answer), context,
                StencilActivity.class)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                .putExtra(EXTRA_GRANT, grant)
                .putExtra(EXTRA_ASK, ask)
                .putExtra(EXTRA_ANSWER, answer);
        return new Notification.Action.Builder((Icon) null, label,
                PendingIntent.getActivity(context, 0, press, StencilNotifications.PENDING)).build();
    }

    /** What only Android 16 has, apart so that an older system never resolves it. */
    private static final class Promoted {
        private Promoted() {}

        /**
         * Asks the system to promote {@code builder}'s running update: the chip
         * shows its time, or that an approval waits, and a working agent's bar runs
         * in place of the expanded text.
         */
        static void request(Notification.Builder builder, LiveUpdateState state,
                LiveUpdateState.Labels labels) {
            builder.getExtras().putBoolean(REQUEST_PROMOTED, true);
            if (state.shortChip != null && !state.shortChip.isEmpty()) {
                builder.setShortCriticalText(state.shortChip);
            } else if (state.ask != null) {
                builder.setShortCriticalText(labels.get("ask", 0));
            }
            if (state.phase == LiveUpdateState.Phase.WORKING) {
                Notification.ProgressStyle style = new Notification.ProgressStyle();
                int count = state.agents.size();
                if (count > 0) {
                    int segmentLength = 100 / count;
                    for (LiveUpdateState.Agent agent : state.agents) {
                        style.addProgressSegment(
                                new Notification.ProgressStyle.Segment(segmentLength)
                                        .setColor(vendorOrPhaseColor(agent)));
                    }
                    int progress = state.leadProgress();
                    if (progress >= 0) {
                        int total = segmentLength * count;
                        style.setProgress((progress * total) / 100);
                    } else {
                        style.setProgressIndeterminate(true);
                    }
                } else {
                    style.setProgressIndeterminate(true);
                }
                builder.setStyle(style);
            }
        }

        private static int vendorOrPhaseColor(LiveUpdateState.Agent agent) {
            switch (agent.vendor.toLowerCase(Locale.US)) {
                case "anthropic": return 0xFFD97757;
                case "openai": return 0xFF10A37F;
                case "google": return 0xFF4285F4;
                case "xai": return 0xFF71717A;
                case "deepseek": return 0xFF4D6BFE;
                case "mistral": return 0xFFFF7000;
                case "meta": return 0xFF0668E1;
                case "qwen": return 0xFF615CED;
                default:
                    switch (agent.phase) {
                        case WAITING: return 0xFFF59E0B;
                        case FINISHED: return 0xFF22C55E;
                        case FAILED: return 0xFFEF4444;
                        default: return 0xFF3B82F6;
                    }
            }
        }
    }
}
