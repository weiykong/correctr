// Correctr — AI text corrector & translator for the macOS menu bar.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod engine;
mod providers;
mod secrets;

#[cfg(target_os = "macos")]
mod ax;
#[cfg(target_os = "macos")]
mod keychain;

/// Live correction — in-process model fixing typos while typing (macOS only:
/// CGEventTap observation + bundled llama.cpp).
#[cfg(target_os = "macos")]
mod live;

use config::Config;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

pub struct AppState {
    pub config: Mutex<Config>,
    pub undo_stack: Mutex<Vec<String>>,
    /// Bundle id of the app that was frontmost when the request started — the
    /// place the result has to be pasted back into.
    pub target_app: Mutex<Option<String>>,
    /// Tracks which request is the current one.
    pub requests: RequestTracker,
    /// True while the hotkey handler is copying the selection.
    pub capturing: AtomicBool,
    /// The request that is currently streaming, so a new request — or a
    /// dismissal — can abort it instead of leaving it running (and billing).
    pub inflight: Mutex<Option<Inflight>>,
    /// The clipboard as it was before the current request touched it.
    pub clipboard: Mutex<ClipboardGuard>,
    /// Live-correction control block (macOS only — the module is cfg-gated).
    #[cfg(target_os = "macos")]
    pub live: Mutex<live::LiveControl>,
}

/// The request that is currently running.
pub struct Inflight {
    /// Which request this is.
    pub generation: u64,
    /// Set when the request is cancelled. The task checks it at every step,
    /// so a request that is cancelled before its handle could be parked still
    /// stops.
    pub cancelled: Arc<AtomicBool>,
    /// The running task, parked as soon as it exists.
    pub handle: Option<tauri::async_runtime::JoinHandle<()>>,
}

/// Which request is the current one.
///
/// Two overlapping requests would race for the clipboard and interleave their
/// chunks in the same HUD, so every request gets a number and everything
/// belonging to an older one is discarded.
#[derive(Default)]
pub struct RequestTracker {
    generation: AtomicU64,
}

impl RequestTracker {
    /// Start a new request and retire the previous one.
    pub fn begin(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Retire the current request, so nothing it produces is applied.
    pub fn retire(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Retire the current request, but only if it is still the given one —
    /// a newer request must not be cancelled by an older one's cleanup.
    pub fn retire_if_current(&self, generation: u64) {
        if self.is_current(generation) {
            self.retire();
        }
    }

    /// Is this request still the one the user is waiting for?
    pub fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::SeqCst) == generation
    }

    /// The generation of the current request.
    pub fn current(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

/// The pasteboard state of the request in flight.
///
/// The hotkey path copies the selection onto the pasteboard to read it, which
/// destroys whatever the user had there.
#[derive(Clone, Default)]
pub struct ClipboardGuard {
    /// Clipboard content before Correctr touched the pasteboard at all.
    pub previous: Option<String>,
    /// The content the result ends up replacing: the copied selection, or the
    /// clipboard text that was corrected.
    pub replaced: Option<String>,
    /// Text Correctr itself copied onto the pasteboard. Only set on the paths
    /// that actually wrote to it.
    pub copied: Option<String>,
}

pub fn run() {
    let (initial_config, key_warning) = config::load();
    tauri::Builder::default()
        .plugin(tauri_plugin_log::Builder::new().build())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_opener::init())
        .manage(AppState {
            config: Mutex::new(initial_config),
            undo_stack: Mutex::new(Vec::new()),
            target_app: Mutex::new(None),
            requests: RequestTracker::default(),
            capturing: AtomicBool::new(false),
            inflight: Mutex::new(None),
            clipboard: Mutex::new(ClipboardGuard::default()),
            #[cfg(target_os = "macos")]
            live: Mutex::new(live::LiveControl::new()),
        })
        .setup(move |app| {
            if let Some(warning) = &key_warning {
                log::error!("{warning}");
                notify(app.handle(), "Correctr — Keychain", warning);
            }
            // Menu-bar only: no Dock icon — the tray is the app's whole presence.
            // The settings window still opens on demand from the tray menu.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle().clone();

            // ── Tray menu ──────────────────────────────────────────────
            build_tray(&handle)?;
            let tray = app.tray_by_id("main").expect("tray");

            tray.on_menu_event(|app, event| {
                let id = event.id().as_ref().to_string();
                handle_menu_event(app, &id);
            });

            // ── Global hotkey ──────────────────────────────────────────
            // Registering the combo is Carbon `RegisterEventHotKey` — no
            // permission needed. What needs Accessibility is the synthetic ⌘C
            // the handler posts afterwards, so a hotkey can be bound and still
            // do nothing until the grant is in. We check both up front.
            // Register from config, not a hardcoded default — a combo saved in
            // Settings must survive a restart. A combo the plugin cannot parse
            // falls back to the default rather than leaving the app dead.
            let saved = app
                .state::<AppState>()
                .config
                .lock()
                .unwrap()
                .hotkey
                .clone();
            let combo = match validate_hotkey(&saved) {
                Ok(combo) => combo,
                Err(e) => {
                    // Older builds could save a bare key. Fall back to a valid
                    // combo and persist it so Settings, the tray and the
                    // registration all describe the same hotkey.
                    log::warn!("saved hotkey {saved:?} is not usable ({e}) — using default");
                    let state = app.state::<AppState>();
                    let mut cfg = state.config.lock().unwrap();
                    cfg.hotkey = normalize_hotkey(DEFAULT_HOTKEY);
                    let _ = config::save(&cfg);
                    normalize_hotkey(DEFAULT_HOTKEY)
                }
            };
            match register_hotkey(&handle, &combo) {
                Ok(()) => log::info!("hotkey registered: {combo}"),
                Err(e) => {
                    log::error!("hotkey registration failed: {e}");
                    set_status(&handle, "✗ hotkey");
                }
            }

            // ── Launch at login ─────────────────────────────────────────
            // Re-assert the saved choice: the LaunchAgent entry records the app
            // bundle path, so a rebuild or a moved app leaves it pointing at the
            // old binary.
            if app.state::<AppState>().config.lock().unwrap().autorun {
                if let Err(e) = app.autolaunch().enable() {
                    log::warn!("launch at login: {e}");
                }
            }

            // ── Permission guidance ─────────────────────────────────────
            if !accessibility_granted() {
                set_status(&handle, "⚠ Accessibility");
                // One prompt per launch. It both registers the app in the
                // Accessibility list (a bare AXIsProcessTrusted() check does
                // not add it, so the user would find no switch to flip) and
                // replaces a custom notification with the system one.
                #[cfg(target_os = "macos")]
                {
                    let trusted = prompt_accessibility();
                    log::info!("accessibility prompt raised (trusted now: {trusted})");
                    if trusted {
                        match reregister_saved_hotkey(&handle) {
                            Ok(()) => set_status(&handle, ""),
                            Err(err) => {
                                log::error!("{err}");
                                set_status(&handle, "✗ hotkey");
                            }
                        }
                    }
                }
                // Watch for the switch being flipped — sparse checks only.
                if !accessibility_granted() {
                    watch_accessibility(handle.clone());
                }
            }

            // ── Live correction (opt-in, macOS only) ───────────────────
            // Start it when the saved flag says so; `start` re-checks the
            // Accessibility grant and the model file and reverts the flag
            // (with a notification) when either is missing.
            #[cfg(target_os = "macos")]
            if app
                .state::<AppState>()
                .config
                .lock()
                .unwrap()
                .live_correction
            {
                live::start(&handle);
            }

            // Kill switch for live correction: Ctrl+Cmd+L toggles it instantly.
            // Best-effort — a clash with a custom hotkey must not break setup.
            #[cfg(target_os = "macos")]
            {
                let live_handle = handle.clone();
                if let Err(e) = handle.global_shortcut().on_shortcut("ctrl+cmd+l", {
                    move |_app, _sc, event| {
                        if event.state() == ShortcutState::Pressed {
                            live::toggle(&live_handle);
                        }
                    }
                }) {
                    log::warn!("live-correction kill hotkey not registered: {e}");
                }
            }

            // Create (hidden) settings and preview windows eagerly so first open is instant.
            create_settings_window(app.handle(), false)?;
            create_preview_window(app.handle())?;

            // Dev aid: `CORRECTR_SHOW_SETTINGS=1` opens the settings window on launch.
            if std::env::var("CORRECTR_SHOW_SETTINGS").is_ok() {
                show_settings(app.handle());
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            get_skills,
            add_skill,
            remove_skill,
            get_providers,
            list_models,
            add_custom_provider,
            remove_custom_provider,
            test_connection,
            run_action,
            correct_clipboard,
            translate_clipboard,
            undo_clipboard,
            get_hotkey,
            set_hotkey,
            hotkey_status,
            get_autorun,
            set_autorun,
            reveal_config,
            accept_preview,
            dismiss_preview,
            get_undo_available
        ])
        .run(tauri::generate_context!())
        .expect("error while running Correctr");
}

// ── Tray ─────────────────────────────────────────────────────────────

fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let menu = build_tray_menu(app)?;
    let _ = TrayIconBuilder::with_id("main")
        .icon(tauri::image::Image::from_bytes(include_bytes!(
            "../icons/tray.png"
        ))?)
        .icon_as_template(true)
        .tooltip("Correctr")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .build(app)?;
    Ok(())
}

fn build_tray_menu(app: &tauri::AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let state = app.state::<AppState>();
    let cfg = state.config.lock().unwrap().clone();
    let resolved = engine::resolve(&cfg);

    let status = MenuItem::with_id(
        app,
        "status",
        format!("● {} ({})", resolved.name, short_model(&resolved.model)),
        false,
        None::<&str>,
    )?;

    // Show the saved combo. Only pass it as an accelerator when it validates,
    // so a bad string cannot fail the whole menu build.
    let hotkey_accel = if validate_hotkey(&cfg.hotkey).is_ok() {
        Some(cfg.hotkey.as_str())
    } else {
        None
    };
    let correct = MenuItem::with_id(
        app,
        "correct",
        "Correct Selection / Clipboard",
        true,
        // Display only — the binding itself lives in the plugin. Validation
        // prevents a bad saved combo from failing the whole menu build.
        hotkey_accel,
    )?;

    // Translate submenu
    let translate = Submenu::with_id(app, "translate", "Translate", true)?;
    for lang in &cfg.languages {
        let item = MenuItem::with_id(
            app,
            format!("translate:{lang}"),
            format!("To {lang}"),
            true,
            None::<&str>,
        )?;
        translate.append(&item)?;
    }
    translate.append(&PredefinedMenuItem::separator(app)?)?;
    translate.append(&MenuItem::with_id(
        app,
        "settings:languages",
        "Configure Languages…",
        true,
        None::<&str>,
    )?)?;

    // Skills submenu
    let skills = Submenu::with_id(app, "skills", "Transform & Skills", true)?;
    for skill in &cfg.skills {
        skills.append(&MenuItem::with_id(
            app,
            format!("skill:{}", skill.id),
            &skill.name,
            true,
            None::<&str>,
        )?)?;
    }
    if cfg.skills.is_empty() {
        skills.append(&MenuItem::with_id(
            app,
            "no-skills",
            "No Skills Configured",
            false,
            None::<&str>,
        )?)?;
    }

    let undo = MenuItem::with_id(app, "undo", "Undo Last Replacement", true, Some("Cmd+Z"))?;

    // Live-correction toggle. The checkmark follows the saved flag; Ctrl+Cmd+L
    // is the keyboard kill switch (registered best-effort in setup).
    #[cfg(target_os = "macos")]
    let live_item = MenuItem::with_id(
        app,
        "live",
        if cfg.live_correction {
            "✓ Live Correction"
        } else {
            "Live Correction"
        },
        true,
        Some("Ctrl+Cmd+L"),
    )?;

    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let sep3 = PredefinedMenuItem::separator(app)?;
    let settings_item = MenuItem::with_id(app, "settings", "Settings…", true, Some("Cmd+,"))?;
    let ax_settings_item = MenuItem::with_id(
        app,
        "ax-settings",
        "Accessibility Permissions…",
        true,
        None::<&str>,
    )?;
    let ax_reset_item = MenuItem::with_id(
        app,
        "ax-reset",
        "Reset Accessibility Grant…",
        true,
        None::<&str>,
    )?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit Correctr", true, Some("Cmd+Q"))?;

    let mut items: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> =
        vec![&status, &sep1, &correct, &translate, &skills, &undo];
    #[cfg(target_os = "macos")]
    items.push(&live_item);
    items.push(&sep2);
    items.push(&settings_item);
    items.push(&ax_settings_item);
    items.push(&ax_reset_item);
    items.push(&sep3);
    items.push(&quit_item);

    Menu::with_items(app, &items)
}

fn short_model(model: &str) -> String {
    if model.chars().count() <= 24 {
        model.to_string()
    } else {
        format!("{}…", model.chars().take(23).collect::<String>())
    }
}

fn refresh_tray(app: &tauri::AppHandle) {
    if let Ok(menu) = build_tray_menu(app) {
        if let Some(tray) = app.tray_by_id("main") {
            let _ = tray.set_menu(Some(menu));
        }
    }
}

fn handle_menu_event(app: &tauri::AppHandle, id: &str) {
    match id {
        "correct" => correct_clipboard(app.clone()),
        "undo" => undo_clipboard(app.clone()),
        #[cfg(target_os = "macos")]
        "live" => live::toggle(app),
        "settings" => show_settings(app),
        "provider" => show_settings(app),
        "quit" => app.exit(0),
        "ax-settings" => {
            let _ = app.opener().open_url(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                None::<&str>,
            );
            // Poll gently while the user is expected to flip the switch, so the
            // tray label clears on its own — spaced far enough apart to leave
            // tccd free for the pane that is opening.
            watch_accessibility(app.clone());
        }
        "ax-reset" => {
            // Clears a stale TCC row (the usual reason the Accessibility pane
            // hangs after repeated rebuilds: the stored code requirement no
            // longer matches the freshly signed bundle).
            let ok = std::process::Command::new("/usr/bin/tccutil")
                .args(["reset", "Accessibility", "app.correctr"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            notify(
                app,
                "Correctr",
                if ok {
                    "Accessibility grant cleared — relaunch, then tick Correctr again"
                } else {
                    "Could not reset the Accessibility grant"
                },
            );
        }
        "settings:languages" => show_settings(app),
        _ if id.starts_with("translate:") => {
            let lang = id.strip_prefix("translate:").unwrap_or("English");
            translate_clipboard(app.clone(), lang.to_string());
        }
        _ if id.starts_with("skill:") => {
            let skill_id = id.strip_prefix("skill:").unwrap_or("");
            run_skill(app.clone(), skill_id.to_string());
        }
        _ => {}
    }
}

// ── Window management ────────────────────────────────────────────────

fn create_settings_window(app: &tauri::AppHandle, visible: bool) -> tauri::Result<()> {
    if app.get_webview_window("settings").is_some() {
        return Ok(());
    }
    let builder = tauri::WebviewWindowBuilder::new(
        app,
        "settings",
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("Correctr")
    .inner_size(680.0, 620.0)
    .min_inner_size(600.0, 520.0)
    .visible(visible)
    .decorations(false)
    .transparent(true)
    .shadow(true);
    builder.build()?;
    Ok(())
}

fn create_preview_window(app: &tauri::AppHandle) -> tauri::Result<tauri::WebviewWindow> {
    if let Some(win) = app.get_webview_window("preview") {
        return Ok(win);
    }
    let win = tauri::WebviewWindowBuilder::new(
        app,
        "preview",
        tauri::WebviewUrl::App("preview.html".into()),
    )
    .title("Correctr Preview")
    .inner_size(300.0, 110.0)
    .min_inner_size(220.0, 70.0)
    .visible(false)
    .decorations(false)
    .transparent(true)
    .always_on_top(true)
    // A borderless, non-opaque NSWindow with hasShadow=true draws its shadow
    // from the window's backing store, which for a blurred webview is a full
    // rectangle — the user sees it as a hard outline around the glass panel.
    .shadow(false)
    .build()?;

    Ok(win)
}

fn show_preview_window(app: &tauri::AppHandle) {
    if let Ok(win) = create_preview_window(app) {
        let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize {
            width: 280.0,
            height: 90.0,
        }));
        place_preview(&win, app);
        let _ = win.show();
        let _ = win.set_focus();
        // macOS delivers key events only to the key window's *first
        // responder*. Window-level set_focus() orders the HUD in front but
        // leaves the first responder on the window itself, so ↵/Esc keydowns
        // never reach the webview — only the Accept button (a mouse event,
        // delivered by hit-test) worked. A WebviewWindow is AsRef to its inner
        // webview; focusing that makes WKWebView the first responder, so the
        // advertised ↵ Accept / Esc rules actually fire.
        let wv: &tauri::webview::Webview<tauri::Wry> = win.as_ref();
        let _ = wv.set_focus();
    }
}

/// Put the preview next to the text the user selected instead of the middle of
/// the screen. Falls back to centring when the Accessibility query gives us
/// nothing (some apps do not expose selection bounds).
fn place_preview(win: &tauri::WebviewWindow, app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let Some(anchor) = ax::selection_rect() else {
            let _ = win.center();
            return;
        };

        let scale = win.scale_factor().unwrap_or(1.0);
        let (ww, wh) = win
            .outer_size()
            .map(|s| (s.width as f64 / scale, s.height as f64 / scale))
            .unwrap_or((280.0, 90.0));

        // Monitors come back as physical pixels; convert to the same points the
        // Accessibility API speaks.
        let monitors = app.available_monitors().unwrap_or_default();
        let mut area: Option<(f64, f64, f64, f64)> = None; // x0, y0, w, h in points
        for m in &monitors {
            let ms = m.scale_factor();
            let x0 = m.position().x as f64 / ms;
            let y0 = m.position().y as f64 / ms;
            let w = m.size().width as f64 / ms;
            let h = m.size().height as f64 / ms;
            if anchor.0 >= x0 && anchor.0 < x0 + w && anchor.1 >= y0 && anchor.1 < y0 + h {
                area = Some((x0, y0, w, h));
                break;
            }
        }
        let (x0, y0, w, h) = match area.or_else(|| {
            monitors.first().map(|m| {
                let ms = m.scale_factor();
                (
                    m.position().x as f64 / ms,
                    m.position().y as f64 / ms,
                    m.size().width as f64 / ms,
                    m.size().height as f64 / ms,
                )
            })
        }) {
            Some(a) => a,
            None => {
                let _ = win.center();
                return;
            }
        };

        const GAP: f64 = 10.0;
        const EDGE: f64 = 8.0;
        let menu_bar = 34.0;

        // Prefer below the selection: the window grows downward as text streams
        // in, and growing away from the text keeps the diff readable.
        let below = anchor.1 + anchor.3 + GAP;
        let above = anchor.1 - wh - GAP;
        let y = if below + wh <= y0 + h - EDGE {
            below
        } else if above >= y0 + menu_bar {
            above
        } else {
            (y0 + h - wh - EDGE).max(y0 + menu_bar)
        };

        let max_x = x0 + w - ww - EDGE;
        let x = anchor.0.clamp(x0 + EDGE, max_x.max(x0 + EDGE));

        log::info!(
            "preview anchor=({:.0},{:.0},{:.0},{:.0}) size=({:.0}x{:.0}) monitor=({:.0},{:.0},{:.0},{:.0}) -> pos=({:.0},{:.0})",
            anchor.0, anchor.1, anchor.2, anchor.3, ww, wh, x0, y0, w, h, x, y
        );

        let _ = win.set_position(tauri::Position::Logical(tauri::LogicalPosition::new(x, y)));
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (win, app);
        let _ = win.center();
    }
}

fn hide_preview_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("preview") {
        let _ = win.hide();
    }
}

fn show_settings(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.show();
        let _ = win.set_focus();
    }
}

// ── Clipboard actions ────────────────────────────────────────────────

fn read_clipboard(app: &tauri::AppHandle) -> String {
    #[cfg(target_os = "macos")]
    if let Some(text) = pasteboard::get_text() {
        return text;
    }
    app.clipboard().read_text().unwrap_or_default()
}

/// Write to the clipboard and verify it landed. The write result used to be
/// discarded with `let _ =`, so a write that silently did nothing was still
/// reported to the user as "Result is on your clipboard ✓".
fn write_clipboard(app: &tauri::AppHandle, text: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let before = pasteboard::change_count();

    let plugin_err: Option<String> = match app.clipboard().write_text(text) {
        Ok(()) => None,
        Err(e) => Some(e.to_string()),
    };
    std::thread::sleep(std::time::Duration::from_millis(60));

    if read_clipboard(app) == text {
        log::info!("clipboard: wrote {} chars (plugin)", text.chars().count());
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        let direct = pasteboard::set_text(text);
        std::thread::sleep(std::time::Duration::from_millis(60));
        if read_clipboard(app) == text {
            log::info!(
                "clipboard: wrote {} chars (direct NSPasteboard, plugin err={plugin_err:?})",
                text.chars().count()
            );
            return Ok(());
        }
        let after = pasteboard::change_count();
        log::error!(
            "clipboard: both writes failed (plugin err={plugin_err:?}, setString ok={direct}, \
             changeCount {before} -> {after}, readback chars={:?})",
            pasteboard::get_text().map(|t| t.chars().count())
        );
        Err(match plugin_err {
            Some(e) => format!("Could not write the clipboard: {e}"),
            None => "Could not write the clipboard (NSPasteboard refused)".to_string(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    Err(plugin_err.unwrap_or_else(|| "clipboard write unverified".to_string()))
}

const UNDO_LIMIT: usize = 20;
/// Total characters the undo stack may pin. Entries are whole clipboard
/// texts; without a size cap, twenty full-page corrections keep megabytes
/// alive for the lifetime of the app (the stack never shrinks on its own).
const UNDO_MAX_CHARS: usize = 500_000;

fn push_undo(stack: &Mutex<Vec<String>>, text: &str) {
    let mut stack = stack.lock().unwrap();
    if stack.last().map(String::as_str) == Some(text) {
        return;
    }
    stack.push(text.to_string());
    let mut total: usize = stack.iter().map(|s| s.chars().count()).sum();
    // Always keep at least the newest entry, even if it alone exceeds the cap.
    while stack.len() > 1 && (stack.len() > UNDO_LIMIT || total > UNDO_MAX_CHARS) {
        total -= stack[0].chars().count();
        stack.remove(0);
    }
}

// ── macOS pasteboard (NSPasteboard via the Objective-C runtime) ────────
// The change counter tells "the user re-copied the same text" apart from
// "nothing was copied", which a text comparison cannot. It also gives a
// direct write path, so a clipboard write that silently does nothing can be
// detected instead of being reported to the user as success.
#[cfg(target_os = "macos")]
mod pasteboard {
    use std::ffi::{CStr, CString};
    use std::mem::transmute;
    use std::os::raw::{c_char, c_void};

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        /// Declared with NO signature on purpose — it is only ever used as an
        /// address, cast to the arity actually being called. A variadic
        /// declaration passes the extra arguments on the stack on Apple
        /// arm64 while objc_msgSend reads them from registers, which raises
        /// an Objective-C exception that unwinds into Rust and aborts.
        fn objc_msgSend();
    }

    fn cls(name: &str) -> *mut c_void {
        unsafe { objc_getClass(CString::new(name).unwrap().as_ptr()) }
    }

    fn sel(name: &str) -> *mut c_void {
        unsafe { sel_registerName(CString::new(name).unwrap().as_ptr()) }
    }

    #[inline]
    unsafe fn send0(recv: *mut c_void, sel: *mut c_void) -> isize {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
            transmute(objc_msgSend as *const ());
        f(recv, sel)
    }

    #[inline]
    unsafe fn send1(recv: *mut c_void, sel: *mut c_void, a: *const c_void) -> isize {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> isize =
            transmute(objc_msgSend as *const ());
        f(recv, sel, a)
    }

    #[inline]
    unsafe fn send2(
        recv: *mut c_void,
        sel: *mut c_void,
        a: *const c_void,
        b: *const c_void,
    ) -> isize {
        let f: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *const c_void,
            *const c_void,
        ) -> isize = transmute(objc_msgSend as *const ());
        f(recv, sel, a, b)
    }

    #[inline]
    unsafe fn send3(
        recv: *mut c_void,
        sel: *mut c_void,
        a: *const c_void,
        b: usize,
        c: usize,
    ) -> isize {
        let f: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *const c_void,
            usize,
            usize,
        ) -> isize = transmute(objc_msgSend as *const ());
        f(recv, sel, a, b, c)
    }

    /// NSUTF8StringEncoding
    const NS_UTF8: usize = 4;

    fn nsstring(text: &str) -> *mut c_void {
        unsafe {
            let s = send0(cls("NSString"), sel("alloc")) as *mut c_void;
            send3(
                s,
                sel("initWithBytes:length:encoding:"),
                text.as_ptr() as *const c_void,
                text.len(),
                NS_UTF8,
            ) as *mut c_void
        }
    }

    /// The `public.utf8-plain-text` pasteboard type, as an NSString.
    fn plain_text_type() -> *mut c_void {
        let name = CString::new("public.utf8-plain-text").unwrap();
        unsafe {
            send1(
                cls("NSString"),
                sel("stringWithUTF8String:"),
                name.as_ptr() as *const c_void,
            ) as *mut c_void
        }
    }

    fn general_pasteboard() -> *mut c_void {
        unsafe { send0(cls("NSPasteboard"), sel("generalPasteboard")) as *mut c_void }
    }

    /// `NSPasteboard.changeCount` — ticks on every pasteboard mutation.
    pub fn change_count() -> i64 {
        unsafe { send0(general_pasteboard(), sel("changeCount")) as i64 }
    }

    /// The pasteboard's plain-text contents, if any.
    pub fn get_text() -> Option<String> {
        unsafe {
            let pb = general_pasteboard();
            if pb.is_null() {
                return None;
            }
            let s = send1(
                pb,
                sel("stringForType:"),
                plain_text_type() as *const c_void,
            ) as *mut c_void;
            if s.is_null() {
                return None;
            }
            let utf8 = send0(s, sel("UTF8String")) as *const c_char;
            if utf8.is_null() {
                return None;
            }
            Some(CStr::from_ptr(utf8).to_string_lossy().into_owned())
        }
    }

    /// Write text the way Cocoa does it: clearContents + setString:forType:.
    /// Returns false when NSPasteboard refused the write.
    pub fn set_text(text: &str) -> bool {
        unsafe {
            let pb = general_pasteboard();
            if pb.is_null() {
                return false;
            }
            send0(pb, sel("clearContents"));
            let ok = send2(
                pb,
                sel("setString:forType:"),
                nsstring(text) as *const c_void,
                plain_text_type() as *const c_void,
            );
            // setString:forType: returns BOOL — only the low 32 bits count.
            (ok as i32) != 0
        }
    }
}

// ── macOS modifier state + synthetic ⌘-keypresses ─────────────────────
// A global hotkey fires *while* the user is still holding its modifiers.
// Synthesizing ⌘C at that instant is delivered as ⌃⌘C, which no app treats
// as Copy: the pasteboard never ticks and the action reports "nothing
// selected". So wait for the real keys to come up, then post the copy from a
// private event source whose flags we set explicitly.
#[cfg(target_os = "macos")]
mod keys {
    use std::os::raw::c_void;
    use std::time::Duration;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceFlagsState(state: u32) -> u64;
        fn CGEventSourceCreate(state: i32) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, keydown: bool) -> *mut c_void;
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *mut c_void);
    }

    pub const VK_ANSI_C: u16 = 0x08;
    pub const VK_ANSI_V: u16 = 0x09;

    const VK_COMMAND: u16 = 0x37;
    const FLAG_SHIFT: u64 = 1 << 17; // kCGEventFlagMaskShift
    const FLAG_CONTROL: u64 = 1 << 18; // kCGEventFlagMaskControl
    const FLAG_OPTION: u64 = 1 << 19; // kCGEventFlagMaskAlternate
    const FLAG_COMMAND: u64 = 1 << 20; // kCGEventFlagMaskCommand
    /// Caps Lock (1<<16) and Fn (1<<23) are deliberately excluded — holding
    /// either of those must not stop us from sending the copy.
    const MODIFIER_MASK: u64 = FLAG_SHIFT | FLAG_CONTROL | FLAG_OPTION | FLAG_COMMAND;
    const HID_EVENT_TAP: u32 = 0; // kCGHIDEventTap
    const STATE_COMBINED_SESSION: u32 = 0; // kCGEventSourceStateCombinedSessionState
    const STATE_PRIVATE: i32 = -1; // kCGEventSourceStatePrivate

    /// True while any of ⇧⌃⌥⌘ is physically held (either side).
    pub fn modifier_down() -> bool {
        unsafe { (CGEventSourceFlagsState(STATE_COMBINED_SESSION) & MODIFIER_MASK) != 0 }
    }

    /// Block until every modifier key is physically up. Returns false if the
    /// user is still holding one after `max_ms`.
    pub fn wait_for_modifier_release(max_ms: u64) -> bool {
        let mut waited = 0;
        while waited < max_ms {
            if !modifier_down() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
            waited += 20;
        }
        false
    }

    /// Post ⌘<key> as real key events from a private event source, with the
    /// command flag set explicitly, so no held physical modifier leaks in.
    pub fn send_command_key(keycode: u16) {
        unsafe {
            let src = CGEventSourceCreate(STATE_PRIVATE);
            let source = src; // NULL is acceptable to CGEventCreateKeyboardEvent

            let post = |code: u16, down: bool| {
                let ev = CGEventCreateKeyboardEvent(source, code, down);
                if !ev.is_null() {
                    CGEventSetFlags(ev, FLAG_COMMAND);
                    CGEventPost(HID_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            };

            post(VK_COMMAND, true);
            std::thread::sleep(Duration::from_millis(20));
            post(keycode, true);
            std::thread::sleep(Duration::from_millis(20));
            post(keycode, false);
            std::thread::sleep(Duration::from_millis(20));
            post(VK_COMMAND, false);

            if !src.is_null() {
                CFRelease(src);
            }
        }
    }
}

/// Show a short status text next to the tray icon — the only feedback that
/// is guaranteed visible even when macOS notifications are blocked/denied.
fn set_status(app: &tauri::AppHandle, text: &str) {
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_title(Some(text));
    }
}

#[cfg(target_os = "macos")]
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

fn accessibility_granted() -> bool {
    #[cfg(target_os = "macos")]
    unsafe {
        AXIsProcessTrusted()
    }
    #[cfg(not(target_os = "macos"))]
    true
}

/// Ask macOS to register this app in System Settings → Accessibility and show
/// the system prompt. Without this call the app can be missing from the list
/// entirely, leaving the user no switch to flip.
///
/// Call it at most once per launch: the prompt is modal and re-raising it on a
/// timer is what makes the Privacy pane feel broken.
#[cfg(target_os = "macos")]
fn prompt_accessibility() -> bool {
    use std::ffi::c_void;
    use std::os::raw::c_char;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            s: *const c_char,
            enc: u32,
        ) -> *const c_void;
        fn CFDictionaryCreate(
            alloc: *const c_void,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> *const c_void;
        fn CFRelease(cf: *mut c_void);
        static kCFBooleanTrue: *const c_void;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
    }

    const UTF8: u32 = 0x0800_0100; // kCFStringEncodingUTF8

    unsafe {
        let key = CFStringCreateWithCString(
            std::ptr::null(),
            c"AXTrustedCheckOptionPrompt".as_ptr(),
            UTF8,
        );
        if key.is_null() {
            return false;
        }
        let keys = [key];
        let values = [kCFBooleanTrue];
        let dict = CFDictionaryCreate(
            std::ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks as *const u8 as *const c_void,
            &kCFTypeDictionaryValueCallBacks as *const u8 as *const c_void,
        );
        let trusted = AXIsProcessTrustedWithOptions(dict);
        if !dict.is_null() {
            CFRelease(dict as *mut c_void);
        }
        CFRelease(key as *mut c_void);
        trusted
    }
}

/// Poll the Accessibility grant a few times, spaced out, then stop.
///
/// `AXIsProcessTrusted()` is an XPC round-trip to tccd. A tight loop (the old
/// code checked every 2 s for five minutes) keeps tccd busy exactly while
/// System Settings → Privacy & Security → Accessibility enumerates its client
/// list, and that pane then hangs with a beachball. Six checks spread over two
/// minutes is enough to notice the switch being flipped without competing for
/// tccd, and at most one watcher runs at a time.
fn watch_accessibility(app: tauri::AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WATCHING: AtomicBool = AtomicBool::new(false);

    if accessibility_granted() {
        match reregister_saved_hotkey(&app) {
            Ok(()) => set_status(&app, ""),
            Err(err) => {
                log::error!("{err}");
                set_status(&app, "✗ hotkey");
            }
        }
        return;
    }
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        for delay in [2u64, 4, 8, 16, 32, 60] {
            std::thread::sleep(std::time::Duration::from_secs(delay));
            if accessibility_granted() {
                match reregister_saved_hotkey(&app) {
                    Ok(()) => {
                        set_status(&app, "");
                        log::info!("accessibility permission granted — hotkey registered");
                    }
                    Err(err) => {
                        log::error!("{err}");
                        set_status(&app, "✗ hotkey");
                        notify(&app, "Correctr — hotkey", &err);
                    }
                }
                break;
            }
        }
        WATCHING.store(false, Ordering::SeqCst);
    });
}

fn set_busy(app: &tauri::AppHandle, busy: bool) {
    if let Some(tray) = app.tray_by_id("main") {
        let bytes: &[u8] = if busy {
            include_bytes!("../icons/tray-busy.png")
        } else {
            include_bytes!("../icons/tray.png")
        };
        if let Ok(img) = tauri::image::Image::from_bytes(bytes) {
            let _ = tray.set_icon(Some(img));
        }
        let _ = tray.set_tooltip(Some(if busy {
            "Correctr — working…"
        } else {
            "Correctr"
        }));
    }
}

fn notify(app: &tauri::AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
}

#[derive(serde::Serialize, Clone)]
struct PreviewStartPayload {
    original: String,
    initial: String,
    streaming: bool,
}

struct CaptureGuard(tauri::AppHandle);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        self.0
            .state::<AppState>()
            .capturing
            .store(false, Ordering::SeqCst);
    }
}

/// Start a request, superseding any request that is still running.
///
/// Two live requests would race for the clipboard and interleave their chunks
/// in the same HUD, so the older one is aborted and its generation retired:
/// anything it still produces is discarded instead of being applied.
fn begin_request(app: &tauri::AppHandle) -> (u64, Arc<AtomicBool>) {
    begin_request_in(&app.state::<AppState>())
}

/// Start a request on the given state, cancelling the one that was running.
fn begin_request_in(state: &AppState) -> (u64, Arc<AtomicBool>) {
    let generation = state.requests.begin();

    // Cancel the request that was running: two live requests would race for
    // the clipboard and interleave their chunks in the same HUD.
    let previous = state.inflight.lock().unwrap().take();
    if let Some(previous) = previous {
        log::info!("aborting the previous request");
        previous.cancelled.store(true, Ordering::SeqCst);
        if let Some(handle) = previous.handle {
            handle.abort();
        }
    }

    // Register the new request *before* its task exists, so a cancellation
    // that arrives in that window still reaches it.
    let cancelled = Arc::new(AtomicBool::new(false));
    *state.inflight.lock().unwrap() = Some(Inflight {
        generation,
        cancelled: cancelled.clone(),
        handle: None,
    });
    (generation, cancelled)
}

/// Is this request still the one the user is waiting for?
fn is_current(app: &tauri::AppHandle, generation: u64) -> bool {
    app.state::<AppState>().requests.is_current(generation)
}

/// Forget the request that is running, if it is still the given one.
fn clear_inflight(app: &tauri::AppHandle, generation: u64) {
    clear_inflight_in(&app.state::<AppState>(), generation)
}

/// Forget the request that is running, if it is still the given one.
fn clear_inflight_in(state: &AppState, generation: u64) {
    let mut slot = state.inflight.lock().unwrap();
    if matches!(&*slot, Some(i) if i.generation == generation) {
        *slot = None;
    }
}

/// Stop the request that is running, if any. Used when the preview is
/// dismissed or accepted: a request nobody is waiting for any more must not
/// keep streaming (and keep billing).
fn abort_inflight(app: &tauri::AppHandle) {
    if abort_inflight_in(&app.state::<AppState>()) {
        // The aborted task never reaches its own cleanup.
        set_busy(app, false);
    }
}

/// Cancel the request that is running. Returns whether there was one.
fn abort_inflight_in(state: &AppState) -> bool {
    let inflight = state.inflight.lock().unwrap().take();
    match inflight {
        Some(inflight) => {
            log::info!("cancelling the current request");
            inflight.cancelled.store(true, Ordering::SeqCst);
            // Retire the generation, so a result that was already on its way
            // cannot be applied after the request was cancelled.
            state.requests.retire_if_current(inflight.generation);
            if let Some(handle) = inflight.handle {
                handle.abort();
            }
            true
        }
        None => false,
    }
}

/// Whether the pasteboard should be put back the way it was.
///
/// Only when Correctr overwrote it (the hotkey path copies the selection to
/// read it) and the pasteboard still holds exactly that copy — if the user
/// copied something else in the meantime, their newer content wins.
fn should_restore_clipboard(previous: Option<&str>, copied: Option<&str>, current: &str) -> bool {
    match (previous, copied) {
        (Some(_), Some(copied)) => current == copied,
        _ => false,
    }
}

/// Put the clipboard back the way the user had it.
fn restore_clipboard(app: &tauri::AppHandle) {
    let guard = app.state::<AppState>().clipboard.lock().unwrap().clone();
    let current = read_clipboard(app);
    if !should_restore_clipboard(
        guard.previous.as_deref(),
        guard.copied.as_deref(),
        current.as_str(),
    ) {
        return;
    }
    if let Some(previous) = guard.previous.as_deref() {
        if let Err(e) = write_clipboard(app, previous) {
            log::error!("could not restore the clipboard: {e}");
        }
    }
}

/// Record the clipboard states an undo has to be able to restore.
///
/// The result replaces whatever is on the pasteboard, so that is the state the
/// first undo brings back. The content from *before* the request is pushed
/// below it: the hotkey path copies the selection over the user's own
/// clipboard, and without this that content would be gone for good — the
/// second undo restores it.
fn push_undo_entries(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let (previous, replaced) = {
        let guard = state.clipboard.lock().unwrap();
        (guard.previous.clone(), guard.replaced.clone())
    };
    if let Some(previous) = previous {
        push_undo(&state.undo_stack, &previous);
    }
    if let Some(replaced) = replaced {
        push_undo(&state.undo_stack, &replaced);
    }
}

/// Run a request.
///
/// `previous` is the clipboard content as it was *before* Correctr touched it:
/// the hotkey path copies the selection over the user's own clipboard, and
/// that content is what an undo (or a dismissal) has to bring back.
/// `copied` is the text Correctr itself put on the pasteboard, if any.
fn spawn_llm(
    app: tauri::AppHandle,
    prompt: String,
    original_text: Option<String>,
    auto_paste: bool,
    previous: Option<String>,
    replaced: Option<String>,
    copied: Option<String>,
) {
    let (generation, cancelled) = begin_request(&app);
    {
        let state = app.state::<AppState>();
        let mut guard = state.clipboard.lock().unwrap();
        guard.previous = previous.filter(|t| !t.is_empty());
        guard.replaced = replaced.filter(|t| !t.is_empty());
        guard.copied = copied.filter(|t| !t.is_empty());
    }

    let app_task = app.clone();
    let task_cancelled = cancelled.clone();
    let handle = tauri::async_runtime::spawn(async move {
        if task_cancelled.load(Ordering::SeqCst) {
            return;
        }
        set_busy(&app_task, true);
        set_status(&app_task, "⏳");
        // Capture the app we must paste back into before the preview HUD (which
        // takes focus) is shown.
        remember_target(&app_task);
        let (resolved, preview_mode) = {
            let state = app_task.state::<AppState>();
            let cfg = state.config.lock().unwrap().clone();
            (engine::resolve(&cfg), cfg.preview_before_replace)
        };

        if preview_mode {
            show_preview_window(&app_task);
            let _ = app_task.emit(
                "preview-start",
                PreviewStartPayload {
                    original: original_text.clone().unwrap_or_default(),
                    initial: String::new(),
                    streaming: true,
                },
            );
        }

        let app_clone = app_task.clone();
        let chunk_cancelled = task_cancelled.clone();
        let result = providers::generate_stream(&resolved, &prompt, move |chunk| {
            // A newer request has taken over, or this one was cancelled: its
            // chunks belong to a different answer and must not be mixed in.
            if !is_current(&app_clone, generation) || chunk_cancelled.load(Ordering::SeqCst) {
                return;
            }
            if preview_mode {
                let _ = app_clone.emit("preview-chunk", chunk);
            }
        })
        .await;

        clear_inflight(&app_task, generation);
        if !is_current(&app_task, generation) || task_cancelled.load(Ordering::SeqCst) {
            log::info!("discarding a stale result");
            return;
        }
        set_busy(&app_task, false);
        match result {
            Ok(text) if !text.trim().is_empty() => {
                if preview_mode {
                    let _ = app_task.emit("preview-done", &text);
                    set_status(&app_task, "✨");
                } else {
                    // Undo restores the clipboard states from before the
                    // result replaced them — not just the selection we copied
                    // over the user's own content.
                    push_undo_entries(&app_task);
                    match write_clipboard(&app_task, &text) {
                        Ok(()) => {
                            let _ = app_task.emit("llm-done", &text);
                            set_status(&app_task, "✓");
                            notify(&app_task, "Correctr", "Result is on your clipboard ✓");
                            if auto_paste {
                                paste(&app_task);
                            }
                        }
                        Err(e) => {
                            log::error!("clipboard write failed: {e}");
                            let short: String = e.chars().take(48).collect();
                            set_status(&app_task, &format!("✗ {short}"));
                            notify(&app_task, "Correctr — clipboard error", &e);
                            let _ = app_task.emit("llm-error", e);
                        }
                    }
                }
            }
            Ok(_) => {
                // The request produced nothing, so the selection we copied
                // over the user's clipboard is still there: give theirs back.
                restore_clipboard(&app_task);
                if preview_mode {
                    let _ = app_task.emit("preview-error", "Model returned empty output");
                }
                set_status(&app_task, "✗ empty");
                notify(&app_task, "Correctr", "Model returned empty output");
            }
            Err(e) => {
                log::error!("LLM error: {e}");
                restore_clipboard(&app_task);
                if preview_mode {
                    let _ = app_task.emit("preview-error", &e);
                }
                let short: String = e.chars().take(48).collect();
                set_status(&app_task, &format!("✗ {short}"));
                notify(&app_task, "Correctr — error", &e);
                let _ = app_task.emit("llm-error", e);
            }
        }
    });

    // Park the handle so a newer request — or a dismissal — can abort the
    // request instead of letting it stream to the end.
    let state = app.state::<AppState>();
    let mut slot = state.inflight.lock().unwrap();
    match slot.as_mut() {
        Some(inflight) if inflight.generation == generation => {
            inflight.handle = Some(handle);
        }
        _ => {
            // A newer request took over while this one was starting: cancel
            // it instead of letting it stream for nothing.
            cancelled.store(true, Ordering::SeqCst);
            handle.abort();
        }
    }
}

/// Bundle id of the app that currently owns the keyboard focus.
///
/// `lsappinfo` is the only dependency-free way to ask LaunchServices; the
/// obvious alternatives (`osascript` + System Events) need an extra Automation
/// grant and are far slower.
#[cfg(target_os = "macos")]
fn frontmost_bundle_id() -> Option<String> {
    let asn = std::process::Command::new("/usr/bin/lsappinfo")
        .arg("front")
        .output()
        .ok()?;
    let asn = String::from_utf8_lossy(&asn.stdout).trim().to_string();
    if !asn.starts_with("ASN:") {
        return None;
    }
    let info = std::process::Command::new("/usr/bin/lsappinfo")
        .args(["info", "-only", "bundleid", &asn])
        .output()
        .ok()?;
    let out = String::from_utf8_lossy(&info.stdout);
    // "CFBundleIdentifier"="com.apple.TextEdit"
    let tail = out.split("\"=\"").nth(1)?;
    let id = tail.split('"').next()?.trim().to_string();
    if id.is_empty() {
        None
    } else {
        Some(id)
    }
}

/// Remember where the text came from, before our own window can take focus.
fn remember_target(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    {
        if let Some(id) = frontmost_bundle_id() {
            if id != "app.correctr" {
                log::info!("target app = {id}");
                *app.state::<AppState>().target_app.lock().unwrap() = Some(id);
                return;
            }
        }
        log::warn!("could not determine the target app");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;
}

/// Give the frontmost app back its focus, so the ⌘V we are about to send lands
/// in the editor the text came from instead of inside Correctr's own webview.
///
/// A tray-menu click and the always-on-top preview HUD both make Correctr the
/// active app; without this the paste is delivered to an empty webview and the
/// user sees the clipboard update but nothing typed anywhere.
fn release_focus(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    {
        // If the settings window is open the user is working inside Correctr —
        // hiding the whole app would close what they are looking at.
        let settings_open = app
            .get_webview_window("settings")
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false);
        if settings_open {
            return;
        }

        let _ = app.hide();

        // `hide()` deactivates Correctr, but activation order is not guaranteed
        // to hand focus back to the app the text came from — re-activate it
        // explicitly when we know which one it was.
        let target = app.state::<AppState>().target_app.lock().unwrap().clone();
        if let Some(id) = target {
            if id != "app.correctr" {
                let _ = std::process::Command::new("/usr/bin/open")
                    .args(["-b", &id])
                    .status();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;
}

fn paste(app: &tauri::AppHandle) {
    // Posting ⌘V requires the same Accessibility grant as the ⌘C that read the
    // selection. Say so instead of failing silently.
    if !accessibility_granted() {
        notify(
            app,
            "Correctr — cannot paste",
            "Grant Accessibility to Correctr, then press the hotkey again. The result is on your clipboard.",
        );
        return;
    }

    release_focus(app);

    #[cfg(target_os = "macos")]
    {
        // Same proven path as the ⌘C used to grab the selection: real key
        // events from a private source with the Command flag set explicitly.
        // enigo's synthetic modifier press is not reliable here.
        log::info!("paste: sending ⌘V");
        keys::send_command_key(keys::VK_ANSI_V);
        *app.state::<AppState>().target_app.lock().unwrap() = None;
    }

    #[cfg(not(target_os = "macos"))]
    if let Ok(mut enigo) = enigo::Enigo::new(&enigo::Settings::default()) {
        use enigo::{Direction, Key, Keyboard};
        let _ = enigo.key(Key::Meta, Direction::Press);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = enigo.key(Key::Other(0x09), Direction::Click);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let _ = enigo.key(Key::Meta, Direction::Release);
    }
}

#[tauri::command]
fn correct_clipboard(app: tauri::AppHandle) {
    let text = read_clipboard(&app);
    if text.trim().is_empty() {
        set_status(&app, "✗ copy first");
        notify(&app, "Correctr", "Clipboard is empty");
        return;
    }
    let prompt = engine::correct_prompt(&text);
    let auto_paste = app.state::<AppState>().config.lock().unwrap().auto_paste;
    // The clipboard holds the text being corrected: that is what an undo
    // restores, and nothing was copied over it.
    spawn_llm(
        app,
        prompt,
        Some(text.clone()),
        auto_paste,
        Some(text.clone()),
        Some(text),
        None,
    );
}

#[tauri::command]
fn translate_clipboard(app: tauri::AppHandle, lang: String) {
    let text = read_clipboard(&app);
    if text.trim().is_empty() {
        set_status(&app, "✗ copy first");
        notify(
            &app,
            "Correctr",
            "Clipboard is empty — copy some text first",
        );
        return;
    }
    let prompt = engine::translate_prompt(&text, &lang);
    let auto_paste = app.state::<AppState>().config.lock().unwrap().auto_paste;
    spawn_llm(
        app,
        prompt,
        Some(text.clone()),
        auto_paste,
        Some(text.clone()),
        Some(text),
        None,
    );
}

fn run_skill(app: tauri::AppHandle, skill_id: String) {
    let clip = read_clipboard(&app);
    let (prompt, auto_paste) = {
        let state = app.state::<AppState>();
        let cfg = state.config.lock().unwrap();
        let skill = cfg.skills.iter().find(|s| s.id == skill_id);
        match skill {
            Some(s) => (config::fill_template(&s.prompt, &clip), cfg.auto_paste),
            None => return,
        }
    };
    if prompt.trim().is_empty() {
        return;
    }
    spawn_llm(
        app,
        prompt,
        Some(clip.clone()),
        auto_paste,
        Some(clip.clone()),
        Some(clip),
        None,
    );
}

#[tauri::command]
fn undo_clipboard(app: tauri::AppHandle) {
    let prev = {
        let state = app.state::<AppState>();
        let mut stack = state.undo_stack.lock().unwrap();
        stack.pop()
    };
    match prev {
        Some(text) => match write_clipboard(&app, &text) {
            Ok(()) => notify(&app, "Correctr", "Restored previous clipboard"),
            Err(e) => notify(&app, "Correctr — clipboard error", &e),
        },
        None => notify(&app, "Correctr", "Nothing to undo"),
    }
}

fn hotkey_correct(app: tauri::AppHandle) {
    // Never block the Carbon event handler: waiting for the hotkey modifiers
    // to come up plus polling the pasteboard can take ~2 s. Ignore a second
    // press until this copy finishes; the LLM call has its own busy flag.
    if app
        .state::<AppState>()
        .capturing
        .swap(true, Ordering::SeqCst)
    {
        return;
    }
    std::thread::spawn(move || {
        let _capture = CaptureGuard(app.clone());
        if !accessibility_granted() {
            set_status(&app, "⚠ Accessibility");
            notify(
                &app,
                "Correctr — permission needed",
                "Grant Accessibility in System Settings → Privacy & Security → Accessibility",
            );
            return;
        }

        set_status(&app, "⏳");

        // 1. The hotkey fires while ⌃⌘ are still physically held. Synthesizing
        //    ⌘C right now is delivered as ⌃⌘C, which is not Copy anywhere, so
        //    nothing ever reached the pasteboard and the action reported
        //    "nothing selected". Let the real modifier keys come back up first.
        #[cfg(target_os = "macos")]
        {
            let released = keys::wait_for_modifier_release(1500);
            log::info!("hotkey: modifiers released={released}");
            if !released {
                set_status(&app, "✗ modifiers held");
                notify(
                    &app,
                    "Correctr",
                    "Release the hotkey modifiers, then press the shortcut again.",
                );
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(80));

        #[cfg(target_os = "macos")]
        let before_count = pasteboard::change_count();

        // 2. Ask the focused app for its selection with a real ⌘C.
        //
        //    That copy overwrites whatever the user had on the pasteboard, so
        //    snapshot it first: it is what an undo — or a dismissed preview —
        //    has to bring back.
        let clipboard_before = read_clipboard(&app);
        #[cfg(target_os = "macos")]
        keys::send_command_key(keys::VK_ANSI_C);
        #[cfg(not(target_os = "macos"))]
        if let Ok(mut enigo) = enigo::Enigo::new(&enigo::Settings::default()) {
            use enigo::{Direction, Key, Keyboard};
            let _ = enigo.key(Key::Meta, Direction::Press);
            let _ = enigo.key(Key::Other(0x08), Direction::Click);
            let _ = enigo.key(Key::Meta, Direction::Release);
        }

        // 3. Wait for the pasteboard to tick, then read the selection. The
        //    change counter — not a text comparison — distinguishes "the user
        //    re-copied the same text" from "nothing was copied".
        let mut selected = String::new();
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            #[cfg(target_os = "macos")]
            let copied = pasteboard::change_count() != before_count;
            #[cfg(not(target_os = "macos"))]
            let copied = true;
            if copied {
                let text = read_clipboard(&app);
                if !text.trim().is_empty() {
                    selected = text;
                }
                break;
            }
        }

        if selected.trim().is_empty() {
            // The ⌘C may have replaced the user's clipboard with an empty
            // selection: give them back what they had. An empty original is
            // not restored — there is nothing to put back, and writing an
            // empty string would only wipe the pasteboard.
            if !clipboard_before.is_empty() && read_clipboard(&app) != clipboard_before {
                let _ = write_clipboard(&app, &clipboard_before);
            }
            set_status(&app, "✗ nothing selected");
            notify(
                &app,
                "Correctr",
                "Nothing selected (hotkey) — select text first",
            );
            return;
        }

        log::info!("hotkey: captured {} chars", selected.chars().count());
        let auto_paste = app.state::<AppState>().config.lock().unwrap().auto_paste;
        spawn_llm(
            app,
            engine::correct_prompt(&selected),
            Some(selected.clone()),
            auto_paste,
            Some(clipboard_before),
            Some(selected.clone()),
            Some(selected),
        );
    });
}

// ── Commands ─────────────────────────────────────────────────────────

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> Config {
    state.config.lock().unwrap().clone()
}

#[tauri::command]
fn save_config(app: tauri::AppHandle, cfg: Config) -> Result<Config, String> {
    let state = app.state::<AppState>();
    {
        let mut guard = state.config.lock().unwrap();
        *guard = cfg.clone();
    }
    config::save(&cfg).map_err(|e| e.to_string())?;
    refresh_tray(&app);
    Ok(cfg)
}

#[tauri::command]
fn get_skills(state: State<'_, AppState>) -> Vec<config::Skill> {
    state.config.lock().unwrap().skills.clone()
}

#[tauri::command]
fn add_skill(
    app: tauri::AppHandle,
    name: String,
    description: String,
    prompt: String,
) -> Result<Vec<config::Skill>, String> {
    let skills = {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        let mut id = config::slugify(&name);
        let mut n = 2;
        while cfg.skills.iter().any(|s| s.id == id) {
            id = format!("{}-{}", config::slugify(&name), n);
            n += 1;
        }
        cfg.skills.push(config::Skill {
            id,
            name,
            description,
            prompt,
            builtin: false,
        });
        cfg.skills.clone()
    };
    {
        let cfg = app.state::<AppState>().config.lock().unwrap().clone();
        config::save(&cfg).map_err(|e| e.to_string())?;
    }
    refresh_tray(&app);
    Ok(skills)
}

#[tauri::command]
fn remove_skill(app: tauri::AppHandle, id: String) -> Result<Vec<config::Skill>, String> {
    let skills = {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        cfg.skills.retain(|s| s.id != id || s.builtin);
        cfg.skills.clone()
    };
    {
        let cfg = app.state::<AppState>().config.lock().unwrap().clone();
        config::save(&cfg).map_err(|e| e.to_string())?;
    }
    refresh_tray(&app);
    Ok(skills)
}

#[tauri::command]
fn get_providers() -> serde_json::Value {
    let resolved_ids: Vec<String> = Vec::new();
    serde_json::json!({
        "builtin": providers::PROVIDERS.iter().map(|p| serde_json::json!({
            "id": p.id,
            "name": p.name,
            "default_model": p.default_model,
            "known_models": p.known_models,
            "key_url": p.key_url,
            "requires_key": p.requires_key,
        })).collect::<Vec<_>>(),
        "resolved": resolved_ids,
    })
}

#[tauri::command]
async fn list_models(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let resolved = {
        let cfg = state.config.lock().unwrap().clone();
        engine::resolve(&cfg)
    };
    let models = providers::list_models(&resolved).await?;
    // Persist the fetched list so the dropdown survives restarts.
    {
        let mut cfg = state.config.lock().unwrap();
        cfg.models.insert(resolved.id.clone(), models.clone());
        let snapshot = cfg.clone();
        drop(cfg);
        config::save(&snapshot).map_err(|e| e.to_string())?;
    }
    Ok(models)
}

#[tauri::command]
fn add_custom_provider(
    app: tauri::AppHandle,
    name: String,
    base_url: String,
    api_key: String,
    model: String,
) -> Result<Config, String> {
    let cfg = {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        engine::add_custom_provider(&mut cfg, name, base_url, api_key, model);
        cfg.clone()
    };
    config::save(&cfg).map_err(|e| e.to_string())?;
    refresh_tray(&app);
    Ok(cfg)
}

#[tauri::command]
fn remove_custom_provider(app: tauri::AppHandle, id: String) -> Result<Config, String> {
    let cfg = {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        cfg.custom_providers.retain(|p| p.id != id);
        if cfg.provider == id {
            cfg.provider = "openai".into();
        }
        cfg.clone()
    };
    config::save(&cfg).map_err(|e| e.to_string())?;
    refresh_tray(&app);
    Ok(cfg)
}

#[tauri::command]
async fn test_connection(state: State<'_, AppState>) -> Result<String, String> {
    let resolved = {
        let cfg = state.config.lock().unwrap().clone();
        engine::resolve(&cfg)
    };
    match providers::list_models(&resolved).await {
        Ok(models) => Ok(format!(
            "{} connected — {} models",
            resolved.name,
            models.len()
        )),
        Err(e) => Err(e),
    }
}

#[tauri::command]
fn run_action(app: tauri::AppHandle, action: String) {
    match action.as_str() {
        "correct" => correct_clipboard(app),
        _ if action.starts_with("skill:") => {
            run_skill(app, action.trim_start_matches("skill:").to_string())
        }
        _ => {}
    }
}

#[tauri::command]
fn reveal_config() -> Result<(), String> {
    let path = config::config_path();
    std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
fn get_hotkey(state: State<'_, AppState>) -> String {
    state.config.lock().unwrap().hotkey.clone()
}

const DEFAULT_HOTKEY: &str = "Ctrl+Cmd+C";

/// Canonical form for the global-shortcut plugin: `ctrl+cmd+c` — modifiers
/// first (deduped, in the order given), the key last. Returns empty when no
/// non-modifier key is present.
fn normalize_hotkey(hotkey: &str) -> String {
    // The Settings field accepts `Ctrl+Cmd+C` and `⌃⌘C` alike, so each glyph has
    // to become its own token — replacing the glyphs with separators would drop
    // them and leave only the key.
    let mut expanded = String::new();
    for c in hotkey.chars() {
        match c {
            '⌃' => expanded.push_str(" ctrl "),
            '⌘' => expanded.push_str(" cmd "),
            '⌥' => expanded.push_str(" alt "),
            '⇧' => expanded.push_str(" shift "),
            c => expanded.push(c),
        }
    }

    let mut mods = Vec::new();
    let mut key = String::new();
    for raw in expanded.split(['+', ' ']) {
        let p = raw.trim().to_lowercase();
        if p.is_empty() {
            continue;
        }
        match p.as_str() {
            "ctrl" | "control" => mods.push("ctrl"),
            "cmd" | "command" | "meta" | "super" | "cmdorctrl" | "cmdorcontrol" => mods.push("cmd"),
            "alt" | "option" => mods.push("alt"),
            "shift" => mods.push("shift"),
            _ => key = p,
        }
    }
    if key.is_empty() {
        return String::new();
    }
    mods.push(key.as_str());
    mods.join("+")
}

/// Canonical combo checked against the plugin's own parser, so a typo is
/// reported *before* it is saved: the parser wants modifiers first and exactly
/// one key last, and rejects key names it does not know.
fn canonical_hotkey(hotkey: &str) -> Result<String, String> {
    let combo = normalize_hotkey(hotkey);
    if combo.is_empty() {
        return Err("Hotkey must include a key (e.g. Ctrl+Cmd+C)".into());
    }
    combo
        .parse::<Shortcut>()
        .map(|_| combo)
        .map_err(|e| e.to_string())
}

/// Full validation for the menu and Settings: parseable by the shortcut
/// plugin and containing a modifier so the hotkey doesn't capture typing.
fn validate_hotkey(hotkey: &str) -> Result<String, String> {
    let shortcut = canonical_hotkey(hotkey)?;
    let has_modifier = shortcut
        .split('+')
        .any(|part| matches!(part, "ctrl" | "cmd" | "alt" | "shift"));
    if !has_modifier {
        return Err("Hotkey must include a modifier (Ctrl, Cmd, Alt, or Shift)".into());
    }
    Ok(shortcut)
}

/// Rebind the configured shortcut after an Accessibility grant; an earlier
/// registration can be stale once macOS has changed the trust decision.
fn reregister_saved_hotkey(app: &tauri::AppHandle) -> Result<(), String> {
    let raw = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap()
        .hotkey
        .clone();
    let combo = validate_hotkey(&raw)?;
    if app.global_shortcut().is_registered(combo.as_str()) {
        let _ = app.global_shortcut().unregister(combo.as_str());
    }
    register_hotkey(app, &combo)
}

/// Registers `combo` and wires the handler. Both the startup path and Settings
/// go through here, so the tray status always reflects what is really bound.
fn register_hotkey(app: &tauri::AppHandle, combo: &str) -> Result<(), String> {
    let handle = app.clone();
    app.global_shortcut()
        .on_shortcut(combo, move |_app, _sc, event| {
            if event.state() == ShortcutState::Pressed {
                hotkey_correct(handle.clone());
            }
        })
        .map_err(|e| e.to_string())
}

#[derive(serde::Serialize, Clone)]
struct HotkeyStatus {
    hotkey: String,
    registered: bool,
    /// The combo itself is bound with Carbon `RegisterEventHotKey`, which needs
    /// no permission; the synthetic ⌘C it sends afterwards does.
    accessibility: bool,
}

#[tauri::command]
fn hotkey_status(app: tauri::AppHandle) -> HotkeyStatus {
    let combo =
        validate_hotkey(&app.state::<AppState>().config.lock().unwrap().hotkey).unwrap_or_default();
    HotkeyStatus {
        registered: !combo.is_empty() && app.global_shortcut().is_registered(combo.as_str()),
        accessibility: accessibility_granted(),
        hotkey: combo,
    }
}

#[tauri::command]
fn set_hotkey(app: tauri::AppHandle, hotkey: String) -> Result<String, String> {
    let combo = validate_hotkey(&hotkey)?;
    let gs = app.global_shortcut();
    let old = app
        .state::<AppState>()
        .config
        .lock()
        .unwrap()
        .hotkey
        .clone();
    let old_norm = normalize_hotkey(&old);

    // Drop the old combo first. Re-registering the same one would bind a second
    // Carbon ref under the same id while the plugin map keeps only the last, so
    // the old handler could keep firing alongside the new one.
    if !old_norm.is_empty() && old_norm != combo && gs.is_registered(old_norm.as_str()) {
        let _ = gs.unregister(old_norm.as_str());
    }
    if let Err(e) = register_hotkey(&app, &combo) {
        // Leave the user with a working hotkey rather than none at all.
        if !old_norm.is_empty() && old_norm != combo {
            let _ = register_hotkey(&app, &old_norm);
        }
        return Err(e);
    }

    {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        cfg.hotkey = combo.clone();
        config::save(&cfg).map_err(|e| e.to_string())?;
    }
    refresh_tray(&app);
    Ok(combo)
}

#[tauri::command]
fn get_autorun(app: tauri::AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn set_autorun(app: tauri::AppHandle, enabled: bool) -> Result<bool, String> {
    let autostart = app.autolaunch();
    if enabled {
        autostart.enable().map_err(|e| e.to_string())?;
    } else {
        autostart.disable().map_err(|e| e.to_string())?;
    }
    {
        let state = app.state::<AppState>();
        let mut cfg = state.config.lock().unwrap();
        cfg.autorun = enabled;
        config::save(&cfg).map_err(|e| e.to_string())?;
    }
    log::info!(
        "launch at login {}",
        if enabled { "enabled" } else { "disabled" }
    );
    autostart.is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn accept_preview(app: tauri::AppHandle, text: String) -> Result<(), String> {
    // The user may accept while the model is still streaming: stop the
    // request so it does not keep running (and keep billing) for a result
    // nobody is waiting for any more.
    abort_inflight(&app);
    hide_preview_window(&app);
    if text.trim().is_empty() {
        // Nothing to replace the text with: leave the clipboard alone rather
        // than wiping what the user had.
        set_status(&app, "✗ empty");
        return Ok(());
    }
    // Undo restores the clipboard states from before the result replaced them.
    push_undo_entries(&app);
    write_clipboard(&app, &text)?;
    let _ = app.emit("llm-done", &text);
    set_status(&app, "✓");
    // Accepting the preview *is* the "replace my text" gesture (↵), so paste
    // unconditionally — `auto_paste` only governs the no-preview flow, where it
    // decides whether we type the result for the user or just leave it on the
    // clipboard.
    paste(&app);
    Ok(())
}

#[tauri::command]
fn dismiss_preview(app: tauri::AppHandle) {
    // A dismissed preview means the result is not wanted: stop the request
    // instead of letting it stream to the end, and give back the clipboard
    // content that the synthetic ⌘C replaced.
    abort_inflight(&app);
    hide_preview_window(&app);
    restore_clipboard(&app);
    set_status(&app, "");
}

#[tauri::command]
fn get_undo_available(state: State<'_, AppState>) -> bool {
    !state.undo_stack.lock().unwrap().is_empty()
}

// ── Verification of the raw NSPasteboard path ─────────────────────────
// Exercises exactly what read_clipboard/write_clipboard use, including that a
// *separate process* can see the text (a same-process read-back alone would
// not prove the pasteboard really changed).
#[cfg(all(test, target_os = "macos"))]
mod pasteboard_tests {
    use super::pasteboard;

    #[test]
    fn write_read_and_change_count() {
        let original = pasteboard::get_text();
        let before = pasteboard::change_count();

        let probe = "Correctr pasteboard probe \u{2713} line2\n";
        assert!(pasteboard::set_text(probe), "set_text returned false");
        assert_eq!(
            pasteboard::get_text().as_deref(),
            Some(probe),
            "read-back after set_text"
        );
        assert_ne!(
            pasteboard::change_count(),
            before,
            "changeCount must tick on write"
        );

        let out = std::process::Command::new("/usr/bin/pbpaste")
            .output()
            .expect("pbpaste");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            probe,
            "another process must see the text"
        );

        if let Some(o) = original {
            let _ = pasteboard::set_text(&o);
            assert_eq!(pasteboard::get_text().as_deref(), Some(o.as_str()));
        }
    }
}

#[cfg(test)]
mod hotkey_tests {
    use super::{canonical_hotkey, normalize_hotkey, validate_hotkey};

    #[test]
    fn canonicalizes_modifiers_then_key() {
        assert_eq!(normalize_hotkey("Ctrl+Cmd+C"), "ctrl+cmd+c");
        assert_eq!(normalize_hotkey("  Control + Command + X "), "ctrl+cmd+x");
        assert_eq!(normalize_hotkey("Cmd+Shift+Z"), "cmd+shift+z");
        assert_eq!(normalize_hotkey("C+Ctrl+Cmd"), "ctrl+cmd+c");
    }

    #[test]
    fn validator_requires_a_modifier() {
        assert!(validate_hotkey("C").is_err());
        assert!(validate_hotkey("abc").is_err());
        assert_eq!(validate_hotkey("Ctrl+Cmd+C").unwrap(), "ctrl+cmd+c");
    }

    #[test]
    fn accepts_the_symbol_form_the_settings_field_shows() {
        assert_eq!(normalize_hotkey("⌃⌘C"), "ctrl+cmd+c");
        assert_eq!(normalize_hotkey("⌘⇧Z"), "cmd+shift+z");
        assert_eq!(normalize_hotkey("CmdOrCtrl+Space"), "cmd+space");
    }

    #[test]
    fn key_must_be_present() {
        assert_eq!(normalize_hotkey("Ctrl+Shift"), "");
        assert_eq!(normalize_hotkey(""), "");
    }

    #[test]
    fn canonical_form_is_what_the_plugin_parses() {
        assert_eq!(canonical_hotkey("⌃⌘C").unwrap(), "ctrl+cmd+c");
        assert_eq!(canonical_hotkey("Ctrl+Cmd+C").unwrap(), "ctrl+cmd+c");
    }

    #[test]
    fn combos_the_plugin_would_reject_are_reported_before_saving() {
        assert!(canonical_hotkey("Ctrl+Shift").is_err());
        assert!(canonical_hotkey("").is_err());
        assert!(canonical_hotkey("Ctrl+Cmd+NotAKey").is_err());
        // Wrong order is not an error here: normalization reorders it into the
        // form the parser wants, so the user's typo still works.
        assert_eq!(canonical_hotkey("C+Ctrl+Cmd").unwrap(), "ctrl+cmd+c");
    }
}

#[cfg(test)]
mod clipboard_tests {
    use super::should_restore_clipboard;

    #[test]
    fn restores_only_when_the_pasteboard_still_holds_our_copy() {
        // The user copied "mine", we copied "theirs" over it, and the
        // request did not replace anything: put "mine" back.
        assert!(should_restore_clipboard(
            Some("mine"),
            Some("theirs"),
            "theirs"
        ));
    }

    #[test]
    fn does_not_restore_when_the_user_copied_something_else_meanwhile() {
        assert!(!should_restore_clipboard(
            Some("mine"),
            Some("theirs"),
            "something else"
        ));
    }

    #[test]
    fn does_not_restore_when_nothing_was_copied_over_it() {
        // The clipboard path never copies: there is nothing to undo.
        assert!(!should_restore_clipboard(Some("mine"), None, "mine"));
    }

    #[test]
    fn does_not_restore_when_there_was_nothing_to_restore() {
        assert!(!should_restore_clipboard(None, Some("theirs"), "theirs"));
    }
}

#[cfg(test)]
mod generation_tests {
    use super::{abort_inflight_in, begin_request_in, clear_inflight_in, AppState, RequestTracker};
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    fn state() -> AppState {
        AppState {
            config: Mutex::new(super::config::Config::default()),
            undo_stack: Mutex::new(Vec::new()),
            target_app: Mutex::new(None),
            requests: RequestTracker::default(),
            capturing: AtomicBool::new(false),
            inflight: Mutex::new(None),
            clipboard: Mutex::new(super::ClipboardGuard::default()),
            #[cfg(target_os = "macos")]
            live: Mutex::new(super::live::LiveControl::new()),
        }
    }

    #[test]
    fn a_new_request_retires_the_previous_one() {
        let tracker = RequestTracker::default();
        let first = tracker.begin();
        assert!(tracker.is_current(first));
        let second = tracker.begin();
        assert!(!tracker.is_current(first));
        assert!(tracker.is_current(second));
    }

    #[test]
    fn retiring_drops_the_current_request() {
        let tracker = RequestTracker::default();
        let generation = tracker.begin();
        tracker.retire();
        assert!(!tracker.is_current(generation));
    }

    #[test]
    fn a_new_request_cancels_the_running_one() {
        let state = state();
        let (first, first_cancelled) = begin_request_in(&state);
        let (second, second_cancelled) = begin_request_in(&state);

        assert!(first_cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!second_cancelled.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!state.requests.is_current(first));
        assert!(state.requests.is_current(second));
    }

    #[test]
    fn aborting_cancels_the_running_request() {
        let state = state();
        let (generation, cancelled) = begin_request_in(&state);
        assert!(abort_inflight_in(&state));
        assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));
        // The result of a cancelled request must not be applied.
        assert!(!state.requests.is_current(generation));
        // Nothing is running any more.
        assert!(!abort_inflight_in(&state));
    }

    #[test]
    fn a_finished_request_does_not_clear_the_slot_of_its_successor() {
        let state = state();
        let (first, _) = begin_request_in(&state);
        let (second, _) = begin_request_in(&state);
        // The first request finishes late and tries to clean up.
        clear_inflight_in(&state, first);
        assert!(
            state.inflight.lock().unwrap().is_some(),
            "the running request must still be registered"
        );
        clear_inflight_in(&state, second);
        assert!(state.inflight.lock().unwrap().is_none());
    }
}

#[cfg(test)]
mod undo_tests {
    use super::{push_undo, UNDO_LIMIT};
    use std::sync::Mutex;

    #[test]
    fn dedupes_consecutive_entries() {
        let stack = Mutex::new(Vec::new());
        push_undo(&stack, "a");
        push_undo(&stack, "a");
        push_undo(&stack, "b");
        assert_eq!(stack.lock().unwrap().len(), 2);
    }

    #[test]
    fn caps_at_limit_keeping_newest() {
        let stack = Mutex::new(Vec::new());
        for i in 0..(UNDO_LIMIT + 5) {
            push_undo(&stack, &format!("v{i}"));
        }
        let s = stack.lock().unwrap();
        assert_eq!(s.len(), UNDO_LIMIT);
        assert_eq!(s[0], "v5"); // the five oldest were dropped
        assert_eq!(s[s.len() - 1], format!("v{}", UNDO_LIMIT + 4));
    }

    #[test]
    fn caps_by_total_size_keeping_newest() {
        let stack = Mutex::new(Vec::new());
        let entry = "x".repeat(400_000);
        push_undo(&stack, &entry);
        push_undo(&stack, &entry); // 800k chars > UNDO_MAX_CHARS
        push_undo(&stack, &entry);
        {
            let s = stack.lock().unwrap();
            // Each eviction targets the oldest; only what fits the cap survives.
            assert_eq!(s.len(), 1);
            assert_eq!(s[0], entry);
        }
        // A single oversized entry is never dropped entirely: it stays even
        // when it alone exceeds the cap. (The guard above is dropped first —
        // push_undo takes the same lock.)
        let entry2 = "y".repeat(600_000);
        push_undo(&stack, &entry2);
        let s = stack.lock().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0], entry2);
    }
}
