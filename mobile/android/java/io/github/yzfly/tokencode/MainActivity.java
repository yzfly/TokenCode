package io.github.yzfly.tokencode;

import android.app.Activity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.graphics.Color;
import android.view.View;
import android.webkit.JavascriptInterface;
import android.webkit.ValueCallback;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceRequest;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;
import android.widget.Button;
import android.widget.TextView;

public final class MainActivity extends Activity implements Agent.Listener {
    private static final int PICK_FILES = 1;
    private WebView web;
    private View splash;
    private TextView status;
    private Button restart;
    private String shown;
    private ValueCallback<Uri[]> picking;

    /** Tells the shell the page's background, so the system bars match the theme the page is showing. */
    private static final String REPORT_THEME =
            "(function(){if(window.__tcShell)return;window.__tcShell=1;"
            + "var last='';function tell(){var c=getComputedStyle(document.body).backgroundColor;"
            + "if(c!==last){last=c;TokenCodeShell.background(c);}}"
            + "new MutationObserver(tell).observe(document.documentElement,{attributes:true});"
            + "matchMedia('(prefers-color-scheme: dark)').addEventListener('change',tell);"
            + "setInterval(tell,1500);tell();})()";

    /** Closes the topmost dialog or drawer; false when there is none. */
    private static final String CLOSE_OVERLAY =
            "(function(){var d=document.querySelector('dialog[open]');"
            + "if(d){if(d.dispatchEvent(new Event('cancel',{cancelable:true})))d.close();return true;}"
            + "var s=document.getElementById('scrim');if(s){var c=getComputedStyle(s);"
            + "if(c.display!=='none'&&c.visibility!=='hidden'&&c.pointerEvents!=='none'&&c.opacity!=='0'){s.click();return true;}}"
            + "return false;})()";

    private final class Shell {
        @JavascriptInterface
        public void background(String css) {
            String[] parts = css.replaceAll("[^0-9.,]", "").split(",");
            if (parts.length < 3) {
                return;
            }
            try {
                int color = Color.rgb(Math.round(Float.parseFloat(parts[0])), Math.round(Float.parseFloat(parts[1])), Math.round(Float.parseFloat(parts[2])));
                runOnUiThread(() -> tint(color));
            } catch (NumberFormatException ignored) {
            }
        }
    }

    private void tint(int color) {
        boolean light = Color.luminance(color) > 0.5f;
        getWindow().setStatusBarColor(color);
        getWindow().setNavigationBarColor(color);
        getWindow().getDecorView().setBackgroundColor(color);
        int flags = View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR | View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR;
        View decor = getWindow().getDecorView();
        decor.setSystemUiVisibility(light ? decor.getSystemUiVisibility() | flags : decor.getSystemUiVisibility() & ~flags);
        web.setBackgroundColor(color);
    }

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        setContentView(R.layout.main);
        web = findViewById(R.id.web);
        splash = findViewById(R.id.splash);
        status = findViewById(R.id.status);
        restart = findViewById(R.id.restart);
        restart.setOnClickListener(v -> launch());

        WebSettings settings = web.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setSupportZoom(false);
        settings.setTextZoom(100);
        web.setBackgroundColor(getColor(R.color.surface));
        web.setOverScrollMode(View.OVER_SCROLL_NEVER);
        web.setVerticalScrollBarEnabled(false);
        web.addJavascriptInterface(new Shell(), "TokenCodeShell");
        web.setWebViewClient(new WebViewClient() {
            @Override
            public boolean shouldOverrideUrlLoading(WebView view, WebResourceRequest request) {
                Uri uri = request.getUrl();
                if ("127.0.0.1".equals(uri.getHost())) {
                    return false;
                }
                try {
                    startActivity(new Intent(Intent.ACTION_VIEW, uri));
                } catch (Exception ignored) {
                }
                return true;
            }

            @Override
            public void onPageFinished(WebView view, String url) {
                view.evaluateJavascript(REPORT_THEME, null);
                web.setVisibility(View.VISIBLE);
                splash.setVisibility(View.GONE);
            }
        });
        web.setWebChromeClient(new WebChromeClient() {
            @Override
            public boolean onShowFileChooser(WebView view, ValueCallback<Uri[]> callback, FileChooserParams params) {
                if (picking != null) {
                    picking.onReceiveValue(null);
                }
                picking = callback;
                Intent intent = new Intent(Intent.ACTION_GET_CONTENT).setType("*/*").addCategory(Intent.CATEGORY_OPENABLE)
                        .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, params.getMode() == FileChooserParams.MODE_OPEN_MULTIPLE);
                try {
                    startActivityForResult(intent, PICK_FILES);
                } catch (Exception e) {
                    picking = null;
                    callback.onReceiveValue(null);
                }
                return true;
            }
        });
        launch();
    }

    private void launch() {
        restart.setVisibility(View.GONE);
        status.setText(R.string.starting);
        startForegroundService(new Intent(this, AgentService.class));
        Agent.get().listen(this);
    }

    @Override
    public void onState(Agent agent) {
        if (agent.url != null) {
            if (!agent.url.equals(shown)) {
                shown = agent.url;
                web.loadUrl(shown);
            }
            return;
        }
        if (agent.failure != null) {
            shown = null;
            web.setVisibility(View.INVISIBLE);
            splash.setVisibility(View.VISIBLE);
            status.setText(agent.failure.isEmpty() ? getString(R.string.stopped) : agent.failure);
            restart.setVisibility(View.VISIBLE);
        }
    }

    @Override
    protected void onActivityResult(int request, int result, Intent data) {
        if (request != PICK_FILES || picking == null) {
            return;
        }
        Uri[] uris = null;
        if (result == RESULT_OK && data != null) {
            if (data.getClipData() != null) {
                uris = new Uri[data.getClipData().getItemCount()];
                for (int i = 0; i < uris.length; i++) {
                    uris[i] = data.getClipData().getItemAt(i).getUri();
                }
            } else if (data.getData() != null) {
                uris = new Uri[]{data.getData()};
            }
        }
        picking.onReceiveValue(uris);
        picking = null;
    }

    @Override
    public void onBackPressed() {
        web.evaluateJavascript(CLOSE_OVERLAY, closed -> {
            if (!"true".equals(closed)) {
                moveTaskToBack(true);
            }
        });
    }

    @Override
    protected void onDestroy() {
        Agent.get().listen(null);
        super.onDestroy();
    }
}
