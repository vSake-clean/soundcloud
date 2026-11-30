use glib::translate::ToGlibPtr;
use glib::object::ObjectType;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use webkit2gtk::{
    CacheModel, MemoryPressureSettings, CookieManagerExt, CookiePersistentStorage, HardwareAccelerationPolicy, NavigationPolicyDecision,
    NavigationPolicyDecisionExt, PolicyDecisionExt, PolicyDecisionType, SettingsExt, URIRequestExt,
    WebContext, WebContextExt, WebView, WebViewExt, WebsiteDataManager, WebsiteDataManagerExt,
};

const APP_ID: &str = "pl.vsake.SoundCloud";
const START_URL: &str = "https://soundcloud.com/discover";
const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";

// Ads, trackers, consent banner & telemetry: less JS on the heap = less RAM.
const BLOCK_HOSTS: &[&str] = &[
    "doubleclick.net", "googlesyndication.com", "googletagservices.com", "googletagmanager.com",
    "google-analytics.com", "adservice.google.com", "imasdk.googleapis.com", "cookielaw.org",
    "onetrust.com", "prodregistryv2.org", "quantserve.com", "quantcount.com", "scorecardresearch.com",
    "adsrvr.org", "amazon-adsystem.com", "criteo.com", "criteo.net", "adnxs.com", "rubiconproject.com",
    "pubmatic.com", "openx.net", "moatads.com", "taboola.com", "outbrain.com", "hotjar.com", "segment.io", "branch.io", "chartbeat.com", "chartbeat.net",
    "nr-data.net", "sentry.io", "clarity.ms",
];

fn block_rules() -> String {
    let rules: Vec<String> = BLOCK_HOSTS
        .iter()
        .map(|h| {
            let h = h.replace('.', "\\\\.");
            format!(r#"{{"trigger":{{"url-filter":"^https?://[^/]*{h}[:/]"}},"action":{{"type":"block"}}}}"#)
        })
        .collect();
    format!("[{}]", rules.join(","))
}

/// Compile + install the content blocker (no safe binding in the crate).
fn install_blocker(view: &WebView, store_dir: &std::path::Path) {
    use webkit2gtk_sys as ffi;
    unsafe extern "C" fn done(
        src: *mut glib::gobject_ffi::GObject,
        res: *mut gio::ffi::GAsyncResult,
        ucm: glib::ffi::gpointer,
    ) {
        let mut err = std::ptr::null_mut();
        let f = ffi::webkit_user_content_filter_store_save_finish(src as *mut _, res, &mut err);
        if !f.is_null() {
            ffi::webkit_user_content_manager_add_filter(ucm as *mut _, f);
            ffi::webkit_user_content_filter_unref(f);
        } else if !err.is_null() {
            eprintln!("blocker: {}", std::ffi::CStr::from_ptr((*err).message).to_string_lossy());
            glib::ffi::g_error_free(err);
        }
        glib::gobject_ffi::g_object_unref(ucm as *mut _);
        glib::gobject_ffi::g_object_unref(src);
    }
    let Some(ucm) = view.user_content_manager() else { return };
    let path = std::ffi::CString::new(store_dir.to_str().unwrap()).unwrap();
    let bytes = glib::Bytes::from_owned(block_rules().into_bytes());
    unsafe {
        let store = ffi::webkit_user_content_filter_store_new(path.as_ptr());
        let ucm_ptr: *mut ffi::WebKitUserContentManager = ucm.to_glib_full();
        ffi::webkit_user_content_filter_store_save(
            store,
            c"sc-block".as_ptr(),
            bytes.to_glib_none().0,
            std::ptr::null_mut(),
            Some(done),
            ucm_ptr as _,
        );
    }
}

// WebKit runtime feature flags (2.42+ API, not in the -sys crate).
mod feat {
    use std::ffi::{c_char, c_int, c_void, CStr};
    extern "C" {
        fn webkit_settings_get_all_features() -> *mut c_void;
        fn webkit_feature_list_get_length(l: *mut c_void) -> usize;
        fn webkit_feature_list_get(l: *mut c_void, i: usize) -> *mut c_void;
        fn webkit_feature_get_identifier(f: *mut c_void) -> *const c_char;
        fn webkit_settings_set_feature_enabled(s: *mut c_void, f: *mut c_void, on: c_int);
        fn webkit_settings_get_feature_enabled(s: *mut c_void, f: *mut c_void) -> c_int;
    }
    /// Apply `wanted` (identifier, enabled); with `dump` print every flag.
    pub fn apply(settings: *mut c_void, wanted: &[(String, bool)], dump: bool) {
        unsafe {
            let list = webkit_settings_get_all_features();
            for i in 0..webkit_feature_list_get_length(list) {
                let f = webkit_feature_list_get(list, i);
                let id = CStr::from_ptr(webkit_feature_get_identifier(f)).to_string_lossy();
                if let Some((_, on)) = wanted.iter().find(|(w, _)| *w == id) {
                    webkit_settings_set_feature_enabled(settings, f, *on as c_int);
                }
                if dump {
                    eprintln!("FEAT {id}={}", webkit_settings_get_feature_enabled(settings, f));
                }
            }
        }
    }
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn main() -> glib::ExitCode {
    // DMA-BUF renderer pulls Mesa/EGL into the UI process (~10 MB) for nothing
    // when we render in software anyway.
    if env("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
    let app_id = env("SC_APP_ID").unwrap_or_else(|| APP_ID.into());
    let app = gtk::Application::new(Some(&app_id), gio::ApplicationFlags::empty());
    app.connect_activate(|app| {
        // Already running? Just bring the window back (instant, no reload).
        if let Some(win) = app.windows().first() {
            win.show();
            win.present();
            return;
        }
        build(app);
    });
    app.run()
}

fn build(app: &gtk::Application) {
    let data = env("SC_DATA").map(Into::into).unwrap_or_else(|| glib::user_data_dir().join("soundcloud-rs"));
    let cache = env("SC_CACHE_DIR").map(Into::into).unwrap_or_else(|| glib::user_cache_dir().join("soundcloud-rs"));

    // Memory pressure: make WebKit purge caches / GC aggressively once the
    // web process grows past the limit (never kill – music must keep playing).
    let limit: u32 = env("SC_LIMIT").and_then(|v| v.parse().ok()).unwrap_or(160);
    let mut mps = MemoryPressureSettings::new();
    mps.set_memory_limit(limit);
    mps.set_conservative_threshold(0.33);
    mps.set_strict_threshold(0.5);
    mps.set_poll_interval(5.0);
    WebsiteDataManager::set_memory_pressure_settings(&mut mps.clone());
    let mgr = WebsiteDataManager::builder()
        .base_data_directory(data.to_str().unwrap())
        .base_cache_directory(cache.to_str().unwrap())
        .build();
    if let Some(cm) = mgr.cookie_manager() {
        cm.set_persistent_storage(
            data.join("cookies.sqlite").to_str().unwrap(),
            CookiePersistentStorage::Sqlite,
        );
        // Google Sign-In needs accounts.google.com cookies inside SoundCloud's
        // iframe; WebKit's default (no third-party) breaks it.
        cm.set_accept_policy(webkit2gtk::CookieAcceptPolicy::Always);
    }
    let ctx = WebContext::builder()
        .website_data_manager(&mgr)
        .memory_pressure_settings(&mps)
        .build();
    ctx.set_cache_model(match env("SC_CACHE").as_deref() {
        Some("browser") => CacheModel::WebBrowser,
        _ => CacheModel::DocumentViewer, // smallest in-memory caches
    });

    let view = WebView::with_context(&ctx);
    if let Some(s) = WebViewExt::settings(&view) {
        s.set_user_agent(Some(&env("SC_UA").unwrap_or_else(|| UA.into())));
        s.set_enable_media(true);
        s.set_enable_mediasource(true);
        s.set_enable_encrypted_media(true);
        s.set_enable_webaudio(true);
        s.set_enable_smooth_scrolling(true);
        s.set_media_playback_requires_user_gesture(false);
        s.set_hardware_acceleration_policy(match env("SC_HW").as_deref() {
            Some("always") => HardwareAccelerationPolicy::Always,
            Some("ondemand") => HardwareAccelerationPolicy::OnDemand,
            _ => HardwareAccelerationPolicy::Never,
        });
        s.set_enable_developer_extras(false);
        s.set_enable_write_console_messages_to_stdout(env("SC_CONSOLE").is_some());
        // SoundCloud opens the Google/Apple/Facebook login popup asynchronously
        // (outside the click), which WebKit blocks by default -> "Please enable
        // popup windows". Allow it; popups open in a small in-app window.
        s.set_javascript_can_open_windows_automatically(true);
        // Trim features SoundCloud doesn't need.
        s.set_enable_page_cache(false);
        s.set_enable_webgl(false);
        s.set_enable_webrtc(false);
        s.set_enable_dns_prefetching(false);
        s.set_enable_back_forward_navigation_gestures(false);

        // Feature flags. SC_FEAT="Name=0,Other=1" overrides for experiments.
        let mut wanted: Vec<(String, bool)> = vec![
            ("ServiceWorkers".into(), false), // extra process + RAM, SC works without
            ("SpeculationRulesPrefetch".into(), false), // don't prefetch pages we never open
            ("Gamepads".into(), false),
            ("SpeechSynthesisAPI".into(), false),
        ];
        if let Some(v) = env("SC_FEAT") {
            for kv in v.split(',') {
                if let Some((k, val)) = kv.split_once('=') {
                    wanted.retain(|(w, _)| w != k);
                    wanted.push((k.into(), val == "1"));
                }
            }
        }
        feat::apply(s.as_ptr() as *mut _, &wanted, env("SC_FEATURES").is_some());
    }

    // Plain target=_blank links -> default browser. Script popups (window.open,
    // e.g. "Sign in with Google/Apple/Facebook") stay in-app so login works.
    view.connect_decide_policy(|_, decision, kind| {
        if kind != PolicyDecisionType::NewWindowAction {
            return false;
        }
        let Some(nav) = decision.downcast_ref::<NavigationPolicyDecision>() else { return false };
        let Some(action) = nav.navigation_action() else { return false };
        if action.navigation_type() != webkit2gtk::NavigationType::LinkClicked {
            return false; // window.open -> handled by `create` below
        }
        if let Some(uri) = action.request().and_then(|r| r.uri()) {
            let _ = gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>);
        }
        decision.ignore();
        true
    });
    view.connect_create(|parent, _action| {
        let popup = WebView::with_related_view(parent);
        let pwin = gtk::Window::new(gtk::WindowType::Toplevel);
        pwin.set_title("SoundCloud – logowanie");
        pwin.set_default_size(520, 680);
        if let Some(top) = parent.toplevel().and_then(|t| t.downcast::<gtk::Window>().ok()) {
            pwin.set_transient_for(Some(&top));
        }
        pwin.add(&popup);
        let w = pwin.clone();
        popup.connect_ready_to_show(move |_| w.show_all());
        // Test hook: run JS in the popup every 3 s (benchmarks/login tests only).
        if let Some(js) = env("SC_POPUP_JS") {
            let v = popup.clone();
            glib::timeout_add_seconds_local(3, move || {
                v.evaluate_javascript(&js, None, None, None::<&gio::Cancellable>, |_| {});
                glib::ControlFlow::Continue
            });
        }
        let w = pwin.clone();
        popup.connect_close(move |_| unsafe { w.destroy() });
        Some(popup.upcast())
    });

    if env("SC_NOBLOCK").is_none() {
        install_blocker(&view, &cache.join("filters"));
    }

    if env("SC_LOGREQ").is_some() {
        view.connect_resource_load_started(|_, _res, req| {
            if let Some(u) = req.uri() { eprintln!("REQ {u}"); }
        });
    }

    // Test hook: run JS after load (used for benchmarking playback).
    if let Some(js) = env("SC_JS") {
        view.connect_load_changed(move |v, ev| {
            if ev == webkit2gtk::LoadEvent::Finished {
                let js = js.clone();
                let v = v.clone();
                glib::timeout_add_seconds_local_once(8, move || {
                    v.evaluate_javascript(&js, None, None, None::<&gio::Cancellable>, |_| {});
                });
            }
        });
    }

    view.load_uri(&env("SC_URL").unwrap_or_else(|| START_URL.into()));

    let win = gtk::ApplicationWindow::new(app);
    win.set_title("SoundCloud");
    win.set_icon_name(Some("soundcloud"));
    win.set_default_size(1280, 820);
    win.add(&view);

    // Closing hides the window – music keeps playing, relaunch is instant.
    win.connect_delete_event(|w, _| {
        w.hide();
        glib::Propagation::Stop
    });

    // Ctrl+Q quits for real, Ctrl+R / F5 reloads, Alt+Left/Right history.
    let app_c = app.clone();
    let view_c = view.clone();
    win.connect_key_press_event(move |_, ev| {
        let st = ev.state();
        let ctrl = st.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = st.contains(gdk::ModifierType::MOD1_MASK);
        match ev.keyval() {
            gdk::keys::constants::q | gdk::keys::constants::Q if ctrl => app_c.quit(),
            gdk::keys::constants::r if ctrl => view_c.reload(),
            gdk::keys::constants::F5 => view_c.reload(),
            gdk::keys::constants::Left if alt => view_c.go_back(),
            gdk::keys::constants::Right if alt => view_c.go_forward(),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });

    win.show_all();

    // Test hook: hide window after N s (simulates closing it while music plays).
    if let Some(n) = env("SC_HIDE").and_then(|v| v.parse::<u32>().ok()) {
        let w = win.clone();
        glib::timeout_add_seconds_local_once(n, move || w.hide());
    }
}
