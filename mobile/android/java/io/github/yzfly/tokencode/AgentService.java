package io.github.yzfly.tokencode;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Intent;
import android.os.IBinder;

/** Keeps the process alive while a turn runs with the app in the background. */
public final class AgentService extends Service {
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        NotificationManager manager = getSystemService(NotificationManager.class);
        manager.createNotificationChannel(new NotificationChannel("agent", getString(R.string.channel), NotificationManager.IMPORTANCE_LOW));
        PendingIntent open = PendingIntent.getActivity(this, 0, new Intent(this, MainActivity.class), PendingIntent.FLAG_IMMUTABLE);
        Notification notification = new Notification.Builder(this, "agent")
                .setSmallIcon(R.drawable.ic_notify)
                .setContentTitle(getString(R.string.running))
                .setContentIntent(open)
                .setOngoing(true)
                .build();
        startForeground(1, notification);
        Agent.get().start(this);
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        Agent.get().stop();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
