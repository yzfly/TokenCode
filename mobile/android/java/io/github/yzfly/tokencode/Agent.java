package io.github.yzfly.tokencode;

import android.content.Context;
import android.os.Handler;
import android.os.Looper;
import android.system.Os;

import java.io.BufferedReader;
import java.io.File;
import java.io.InputStreamReader;
import java.net.ServerSocket;
import java.nio.charset.StandardCharsets;
import java.util.Map;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/** Runs `tokencode web` on this phone and reports the address it answers at. */
final class Agent {
    interface Listener {
        void onState(Agent agent);
    }

    private static final Pattern ADDRESS = Pattern.compile("http://127\\.0\\.0\\.1:\\d+/\\S*");
    private static final Agent INSTANCE = new Agent();
    private final Handler main = new Handler(Looper.getMainLooper());
    private Process process;
    private Listener listener;
    String url;
    String failure;

    static Agent get() {
        return INSTANCE;
    }

    void listen(Listener l) {
        listener = l;
        if (l != null) {
            l.onState(this);
        }
    }

    boolean running() {
        return process != null && process.isAlive();
    }

    synchronized void start(Context context) {
        if (running()) {
            return;
        }
        url = null;
        failure = null;
        Context app = context.getApplicationContext();
        try {
            File files = app.getFilesDir();
            File home = new File(files, "home");
            File work = new File(home, "workspace");
            File bin = new File(files, "bin");
            work.mkdirs();
            bin.mkdirs();
            // The agent's tool runs `bash`; the phone's shell stands in for it.
            File bash = new File(bin, "bash");
            if (!bash.exists()) {
                Os.symlink("/system/bin/sh", bash.getPath());
            }
            int port;
            try (ServerSocket probe = new ServerSocket(0)) {
                port = probe.getLocalPort();
            }
            String exe = new File(app.getApplicationInfo().nativeLibraryDir, "libtokencode.so").getPath();
            ProcessBuilder builder = new ProcessBuilder(exe, "web", "--port", String.valueOf(port), "--no-open");
            builder.directory(work);
            builder.redirectErrorStream(true);
            Map<String, String> env = builder.environment();
            env.put("HOME", home.getPath());
            env.put("FREEHAND_HOME", new File(home, ".freehand").getPath());
            env.put("TMPDIR", app.getCacheDir().getPath());
            env.put("PATH", bin.getPath() + ":" + System.getenv("PATH"));
            env.put("SHELL", "/system/bin/sh");
            String certs = new File("/apex/com.android.conscrypt/cacerts").isDirectory()
                    ? "/apex/com.android.conscrypt/cacerts" : "/system/etc/security/cacerts";
            env.put("SSL_CERT_DIR", certs);
            process = builder.start();
        } catch (Exception e) {
            failure = String.valueOf(e.getMessage());
            notifyListener();
            return;
        }
        final Process started = process;
        Thread reader = new Thread(() -> {
            StringBuilder tail = new StringBuilder();
            try (BufferedReader in = new BufferedReader(new InputStreamReader(started.getInputStream(), StandardCharsets.UTF_8))) {
                String line;
                while ((line = in.readLine()) != null) {
                    Matcher m = ADDRESS.matcher(line);
                    if (url == null && m.find()) {
                        url = m.group();
                        notifyListener();
                    } else if (tail.length() < 2000) {
                        tail.append(line).append('\n');
                    }
                }
            } catch (Exception ignored) {
            }
            url = null;
            failure = tail.toString().trim();
            notifyListener();
        }, "tokencode-output");
        reader.setDaemon(true);
        reader.start();
    }

    synchronized void stop() {
        if (process != null) {
            process.destroy();
            process = null;
        }
    }

    private void notifyListener() {
        main.post(() -> {
            if (listener != null) {
                listener.onState(this);
            }
        });
    }
}
