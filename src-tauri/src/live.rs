// Live correction — a local in-process model fixes typos as you type.
//
// Two threads, started together when the user enables the feature in the tray:
//
//   • tap thread    — a LISTEN-ONLY CGEventTap on keyDown events. It never
//     blocks or modifies keystrokes (the app receives every key immediately);
//     it only watches, accumulates the current word, and queues a correction
//     request when a word is finished by a boundary character.
//   • worker thread — owns the llama.cpp model + context (not Send, so they
//     live here and nowhere else). Drains the queue, keeps only the newest
//     pending word (words that went stale while the model thought are dropped),
//     runs greedy decoding (~265 ms mean on M1 CPU — measured by
//     correctr-live-spike, 2026-12-14), and applies the fix with the same
//     synthetic-keyboard machinery the hotkey path uses: backspace ×N, paste
//     the replacement from the clipboard, restore the clipboard.
//
// Safety rails (all deliberate — this watches every keystroke system-wide):
//   • Opt-in only (config `live_correction`, default false, tray toggle).
//   • Per-app exclusion list (`live_excluded_apps`, bundle ids).
//   • The frontmost app is re-checked at apply time; if it changed while the
//     model was thinking, the correction is dropped.
//   • Any keystroke after a fix consumes the Backspace-undo slot, so an undo
//     can only ever revert the fix that was *just* applied, within a short
//     window and only if nothing was typed in between.
//   • Output gate: the replacement must be a single token within a small edit
//     distance of the typed word. Anything else is dropped silently.
//   • Kill switch: the tray toggle and Ctrl+Cmd+L stop it instantly.
//
// Known limitation (documented, accepted for the MVP): with an IME active the
// tap sees raw keystrokes, not the committed text. Pinyin-style input mostly
// passes the model unchanged and the gates reject the rest, but heavy-IME
// workflows should add the editor to `live_excluded_apps`.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tauri::Manager;

use llama_cpp_2::{
    context::params::LlamaContextParams,
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::params::LlamaModelParams,
    model::LlamaModel,
    token::LlamaToken,
};

use crate::keys::{self, VK_ANSI_V};
use crate::{accessibility_granted, notify};

/// Bundled model file name (fetched by scripts/fetch-model.sh).
pub const MODEL_FILE: &str = "Qwen3-0.6B-Q4_K_M.gguf";

// ── CGEventTap FFI (listen-only observation; nothing is ever filtered) ─────

const CG_EVENT_TAP_LOCATION: u32 = 0; // kCGHIDEventTap
const CG_TAP_PLACE_HEAD: u32 = 0; // kCGHeadInsertEventTap
const CG_TAP_OPTION_LISTEN_ONLY: u32 = 1;
const CG_EVENT_KEY_DOWN: i64 = 10; // kCGEventKeyDown
const CG_KEYBOARD_EVENT_KEYCODE: i32 = 9; // kCGKeyboardEventKeycode
const VK_BACKSPACE: u16 = 51; // kVK_Delete
/// Command, option or control held ⇒ a shortcut chord, not typing. Ignore.
const FLAG_CMD: u64 = 1 << 20;
const FLAG_OPTION: u64 = 1 << 19;
const FLAG_CONTROL: u64 = 1 << 18;

type TapCallback =
    extern "C" fn(*mut std::ffi::c_void, i64, *mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: TapCallback,
        user_info: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void;
    fn CGEventTapEnable(tap: *mut std::ffi::c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut std::ffi::c_void, field: i32) -> i64;
    fn CGEventGetFlags(event: *mut std::ffi::c_void) -> u64;
    fn CGEventKeyboardGetUnicodeString(
        event: *mut std::ffi::c_void,
        max_string_length: u64,
        actual_length: *mut u64,
        keyboard_translated_string: *mut u16,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *mut std::ffi::c_void,
        port: *mut std::ffi::c_void,
        order: isize,
    ) -> *mut std::ffi::c_void;
    fn CFRunLoopGetCurrent() -> *mut std::ffi::c_void;
    fn CFRunLoopAddSource(
        rl: *mut std::ffi::c_void,
        source: *mut std::ffi::c_void,
        mode: *const std::ffi::c_void,
    );
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: *mut std::ffi::c_void);
    fn CFRelease(cf: *mut std::ffi::c_void);
    static kCFRunLoopCommonModes: *const std::ffi::c_void;
}

// ── Events crossing the tap → worker channel ───────────────────────────────

enum LiveEvent {
    /// A word finished at a boundary character. `context` holds the preceding
    /// words (chronological, ≤6) so the model can use them for disambiguation.
    WordCompleted {
        word: String,
        context: Vec<String>,
        boundary: char,
    },
    /// The user hit Backspace right after a fix — revert it.
    UndoRequested {
        original: String,
        replacement: String,
        boundary: char,
    },
}

#[derive(Clone)]
struct LastFix {
    original: String,
    replacement: String,
    boundary: char,
    at: Instant,
}

/// Typing state, mutated only by the tap callback (single thread).
struct WordState {
    word: String,
    /// Recent finished words, oldest first, capped at 8.
    context: Vec<String>,
    /// Keystrokes typed since the last boundary. Anything nonzero invalidates
    /// both a pending correction and the Backspace-undo window.
    chars_since_boundary: usize,
    last_fix: Option<LastFix>,
    undo_window_ms: u64,
}

/// What the tap callback needs. One Arc is created in `start()` and shared:
/// the tap thread leaks it as the refcon (and reclaims it when its run loop
/// exits), the worker keeps a clone to record fixes for the undo window.
struct TapCtx {
    state: Mutex<WordState>,
    tx: Sender<LiveEvent>,
}

/// Control block stored in AppState.
pub struct LiveControl {
    running: bool,
    shutdown: Arc<AtomicBool>,
    #[allow(dead_code)]
    tx: Option<Sender<LiveEvent>>,
    tap_handle: Option<std::thread::JoinHandle<()>>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
    /// The tap thread publishes its CFRunLoopRef here (as a `usize` — raw
    /// pointers are not Send, and LiveControl lives inside AppState) so
    /// `stop` can break it out of CFRunLoopRun() from another thread.
    runloop_slot: Mutex<Option<usize>>,
}

impl LiveControl {
    pub fn new() -> Self {
        LiveControl {
            running: false,
            shutdown: Arc::new(AtomicBool::new(false)),
            tx: None,
            tap_handle: None,
            worker_handle: None,
            runloop_slot: Mutex::new(None),
        }
    }
}

// ── Pure helpers (unit-tested at the bottom) ────────────────────────────────

/// A word is worth offering to the model when it is a plausible Latin token:
/// 3–24 letters, optionally joined by apostrophes/hyphens. Digits, URLs, code
/// and CJK never qualify.
fn word_qualifies(w: &str) -> bool {
    let n = w.chars().count();
    if n < 3 || n > 24 {
        return false;
    }
    w.chars()
        .all(|c| c.is_alphabetic() || c == '\'' || c == '-' || c == '’')
}

/// Characters that end a word and trigger a correction attempt.
fn is_boundary(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '.' | ',' | ';' | ':' | '!' | '?')
}

/// Characters that continue the current word.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '\'' || c == '-' || c == '’'
}

/// Damerau-Levenshtein distance — adjacent transpositions count as ONE edit,
/// so "teh"→"the" and "recieve"→"receive" are single edits, while a genuine
/// rewording like "the"→"there" is two.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let (na, nb) = (a.len(), b.len());
    if na == 0 {
        return nb;
    }
    if nb == 0 {
        return na;
    }
    let mut d = vec![vec![0usize; nb + 1]; na + 1];
    for i in 0..=na {
        d[i][0] = i;
    }
    for j in 0..=nb {
        d[0][j] = j;
    }
    for i in 1..=na {
        for j in 1..=nb {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            d[i][j] = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[na][nb]
}

/// The maximum edit distance a "correction" may have from the typed word.
/// Tight on purpose: one edit for short words, two for longer ones. This is
/// the difference between fixing `quik` and silently rewording `the` into
/// `there`.
fn max_dist(original: &str) -> usize {
    if original.chars().count() < 6 {
        1
    } else {
        2
    }
}

/// Pull the single-word replacement out of the model output. The model is
/// asked for one word, but small models sometimes emit a phrase; in that case
/// take the token closest to the typed word (within the distance budget) and
/// reject everything else.
fn extract_replacement(original: &str, output: &str) -> Option<String> {
    let o: Vec<char> = original.chars().collect();
    let budget = max_dist(original);
    let mut best: Option<(usize, String)> = None;
    for tok in output.split_whitespace() {
        // Strip surrounding punctuation, keep the word-ish core.
        let tok = tok.trim_matches(|c: char| {
            !(c.is_alphanumeric() || c == '\'' || c == '-' || c == '’')
        });
        if tok.is_empty() || tok == original {
            continue;
        }
        let t: Vec<char> = tok.chars().collect();
        let d = edit_distance(&o, &t);
        if d <= budget {
            let better = match &best {
                Some((bd, _)) => d < *bd,
                None => true,
            };
            if better {
                best = Some((d, tok.to_string()));
            }
        }
    }
    best.map(|(_, t)| t)
}

fn build_prompt(context: &[String], word: &str) -> String {
    let mut sentence = context.join(" ");
    if !sentence.is_empty() {
        sentence.push(' ');
    }
    sentence.push_str(word);
    format!(
        "Fix spelling mistakes in the LAST WORD of the sentence below. \
         Change nothing else. Output ONLY that corrected word.\n\n\
         Sentence: {sentence}\n\
         Last word: {word}\n\
         Corrected word:"
    )
}

// ── Model discovery ─────────────────────────────────────────────────────────

fn model_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    // Bundled: Correctr.app/Contents/Resources/models/<file>
    if let Ok(rd) = app.path().resource_dir() {
        let p = rd.join("models").join(MODEL_FILE);
        if p.exists() {
            return Some(p);
        }
    }
    // Dev (cargo tauri dev / cargo run): src-tauri/models/<file>
    let dev = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("models")
        .join(MODEL_FILE);
    if dev.exists() {
        return Some(dev);
    }
    None
}

// ── The tap callback (runs on the tap thread; must stay fast) ───────────────

extern "C" fn tap_callback(
    _proxy: *mut std::ffi::c_void,
    event_type: i64,
    event: *mut std::ffi::c_void,
    refcon: *mut std::ffi::c_void,
) -> *mut std::ffi::c_void {
    if event_type != CG_EVENT_KEY_DOWN {
        return event;
    }
    let ctx: &TapCtx = unsafe { &*(refcon as *const TapCtx) };
    let flags = unsafe { CGEventGetFlags(event) };
    if flags & (FLAG_CMD | FLAG_OPTION | FLAG_CONTROL) != 0 {
        return event; // shortcut chord — not typing
    }
    let keycode = unsafe { CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_KEYCODE) };

    let mut ws = match ctx.state.lock() {
        Ok(g) => g,
        // Poisoned: stay silent rather than panic inside a C callback.
        Err(_) => return event,
    };

    // Consume any pending fix: only a Backspace as the very next key undoes it.
    let pending_fix = ws.last_fix.take();

    if keycode == VK_BACKSPACE as i64 {
        if let Some(fix) = pending_fix {
            if fix.at.elapsed().as_millis() < u128::from(ws.undo_window_ms)
                && ws.chars_since_boundary == 0
            {
                let _ = ctx.tx.send(LiveEvent::UndoRequested {
                    original: fix.original,
                    replacement: fix.replacement,
                    boundary: fix.boundary,
                });
            }
        }
        ws.word.clear();
        ws.chars_since_boundary = 0;
        return event;
    }

    // Extract the typed character(s) — layout- and shift-aware.
    let mut buf = [0u16; 16];
    let mut actual = 0u64;
    let ok = unsafe { CGEventKeyboardGetUnicodeString(event, 16, &mut actual, buf.as_mut_ptr()) };
    let s = if ok != 0 && actual > 0 {
        String::from_utf16_lossy(&buf[..(actual as usize).min(16)])
    } else {
        String::new()
    };

    for c in s.chars() {
        if is_word_char(c) {
            ws.word.push(c);
            ws.chars_since_boundary += 1;
        } else {
            // Word finished (or junk between words): flush.
            let finished = std::mem::take(&mut ws.word);
            if !finished.is_empty() {
                if is_boundary(c) && word_qualifies(&finished) {
                    let context: Vec<String> = ws
                        .context
                        .iter()
                        .skip(ws.context.len().saturating_sub(6))
                        .cloned()
                        .collect();
                    let _ = ctx.tx.send(LiveEvent::WordCompleted {
                        word: finished.clone(),
                        context,
                        boundary: c,
                    });
                }
                ws.context.push(finished);
                if ws.context.len() > 8 {
                    ws.context.remove(0);
                }
            }
            ws.word.clear();
            ws.chars_since_boundary = 0;
        }
    }
    event
}

// ── Tap thread ──────────────────────────────────────────────────────────────

fn spawn_tap_thread(
    tap_ctx: Arc<TapCtx>,
    runloop_slot: Arc<Mutex<Option<usize>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let refcon = Arc::into_raw(tap_ctx.clone()) as *mut std::ffi::c_void;

        let mask: u64 = 1 << CG_EVENT_KEY_DOWN;
        let tap = unsafe {
            CGEventTapCreate(
                CG_EVENT_TAP_LOCATION,
                CG_TAP_PLACE_HEAD,
                CG_TAP_OPTION_LISTEN_ONLY,
                mask,
                tap_callback,
                refcon,
            )
        };
        if tap.is_null() {
            log::error!("live: CGEventTapCreate failed — is Accessibility granted?");
            unsafe {
                drop(Arc::from_raw(refcon));
            }
            return;
        }

        let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null_mut(), tap, 0) };
        if source.is_null() {
            log::error!("live: no run-loop source for the event tap");
            unsafe {
                CFRelease(tap);
                drop(Arc::from_raw(refcon));
            }
            return;
        }
        let rl = unsafe { CFRunLoopGetCurrent() };
        unsafe {
            CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
            CFRelease(source);
            CGEventTapEnable(tap, true);
        }
        // Publish so `stop` can break CFRunLoopRun() out from under us.
        *runloop_slot.lock().unwrap() = Some(rl as usize);

        log::info!("live: event tap active (listen-only)");
        unsafe { CFRunLoopRun() };

        unsafe {
            CGEventTapEnable(tap, false);
            CFRelease(tap);
        }
        // Reclaim the leaked refcon; the worker's Arc (if any) keeps TapCtx alive.
        unsafe {
            drop(Arc::from_raw(refcon));
        }
        log::info!("live: event tap stopped");
    })
}

// ── Worker thread ───────────────────────────────────────────────────────────

fn spawn_worker_thread(
    app: tauri::AppHandle,
    rx: Receiver<LiveEvent>,
    shutdown: Arc<AtomicBool>,
    tap_ctx: Arc<TapCtx>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let model_path = match model_path(&app) {
            Some(p) => p,
            None => {
                notify(
                    &app,
                    "Live correction: model missing",
                    &format!(
                        "Run scripts/fetch-model.sh to download {MODEL_FILE}, then toggle it on again."
                    ),
                );
                return;
            }
        };

        log::info!("live: loading model {}", model_path.display());
        let backend = match LlamaBackend::init() {
            Ok(b) => b,
            Err(e) => {
                notify(&app, "Live correction", &format!("Failed to init llama backend: {e}"));
                return;
            }
        };
        let model = match LlamaModel::load_from_file(
            &backend,
            &model_path,
            &LlamaModelParams::default(),
        ) {
            Ok(m) => m,
            Err(e) => {
                notify(&app, "Live correction", &format!("Failed to load model: {e}"));
                return;
            }
        };
        let mut ctx = match model.new_context(
            &backend,
            LlamaContextParams::default().with_n_ctx(NonZeroU32::new(1024)),
        ) {
            Ok(c) => c,
            Err(e) => {
                notify(&app, "Live correction", &format!("Failed to create context: {e}"));
                return;
            }
        };
        let vocab = model.vocab();
        log::info!("live: model ready");

        while !shutdown.load(Ordering::SeqCst) {
            // Collect pending events; keep only the newest (drop stale words —
            // by the time inference finishes, older words are old news).
            let mut latest: Option<LiveEvent> = None;
            loop {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(ev) => latest = Some(ev),
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            let ev = match latest {
                Some(ev) => ev,
                None => continue,
            };

            match ev {
                LiveEvent::WordCompleted {
                    word,
                    context,
                    boundary,
                } => {
                    maybe_correct(&app, &tap_ctx, &mut ctx, &vocab, &word, &context, boundary);
                }
                LiveEvent::UndoRequested {
                    original,
                    replacement,
                    boundary,
                } => {
                    log::info!("live: undo {replacement:?} -> {original:?}");
                    apply_via_clipboard(
                        replacement.chars().count() + 1,
                        &format!("{original}{boundary}"),
                    );
                    if let Ok(mut ws) = tap_ctx.state.lock() {
                        ws.last_fix = None; // an undo must not offer another undo
                        ws.context.push(original);
                        if ws.context.len() > 8 {
                            ws.context.remove(0);
                        }
                    }
                }
            }
        }
        log::info!("live: worker stopped");
    })
}

/// Re-check every gate that depends on the outside world, then infer.
fn maybe_correct(
    app: &tauri::AppHandle,
    tap_ctx: &Arc<TapCtx>,
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    vocab: &llama_cpp_2::vocab::LlamaVocab<'_>,
    word: &str,
    context: &[String],
    boundary: char,
) {
    // App exclusion + frontmost re-check: the user may have switched apps while
    // the model was thinking — then a fix belongs to a different app.
    let bundle = match crate::frontmost_bundle_id() {
        Some(b) => b,
        None => return,
    };
    {
        let st = app.state::<crate::AppState>();
        if st.config.lock().unwrap().live_excluded_apps.iter().any(|id| id == &bundle) {
            return;
        }
    }

    // If the user typed on since the word finished, leave their text alone.
    if tap_ctx.state.lock().unwrap().chars_since_boundary != 0 {
        return;
    }

    let prompt = build_prompt(context, word);
    let max_new = (word.chars().count() + 6).clamp(8, 24);
    let output = match generate(ctx, vocab, &prompt, max_new) {
        Some(o) => o,
        None => return,
    };

    let replacement = match extract_replacement(word, &output) {
        Some(r) if r != word => r,
        _ => return, // unchanged, or not within the edit-distance budget
    };

    // Second staleness check, after inference (the common case: the user kept
    // typing while the model thought).
    if tap_ctx.state.lock().unwrap().chars_since_boundary != 0 {
        return;
    }

    log::info!("live: {word:?} -> {replacement:?} (in {bundle})");
    // The word + the boundary char that already landed after it.
    let n_backspaces = word.chars().count() + 1;
    apply_via_clipboard(n_backspaces, &format!("{replacement}{boundary}"));

    if let Ok(mut ws) = tap_ctx.state.lock() {
        ws.last_fix = Some(LastFix {
            original: word.to_string(),
            replacement: replacement.clone(),
            boundary,
            at: Instant::now(),
        });
        ws.context.push(replacement);
        if ws.context.len() > 8 {
            ws.context.remove(0);
        }
    }
}

/// Greedy decoding — the spike's proven loop, verbatim.
fn generate(
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    vocab: &llama_cpp_2::vocab::LlamaVocab<'_>,
    prompt: &str,
    max_new: usize,
) -> Option<String> {
    let prompt_tokens = vocab.tokenize(prompt.as_bytes(), false, false);
    if prompt_tokens.is_empty() || prompt_tokens.len() > 400 {
        return None;
    }
    ctx.clear_kv_cache();
    let mut batch = LlamaBatch::new(prompt_tokens.len() + max_new, 1);
    for (i, tok) in prompt_tokens.iter().enumerate() {
        batch
            .add(*tok, i as i32, &[0], i + 1 == prompt_tokens.len())
            .ok()?;
    }
    ctx.decode(&mut batch).ok()?;

    let mut gen: Vec<LlamaToken> = Vec::new();
    for step in 0..max_new {
        let mut tda = ctx.token_data_array();
        let tok = tda.sample_token_greedy();
        if vocab.is_eog(tok) {
            break;
        }
        gen.push(tok);
        let so_far = vocab.detokenize(&gen, true, false);
        if String::from_utf8_lossy(&so_far).contains('\n') {
            break;
        }
        let mut b2 = LlamaBatch::new(1, 1);
        b2.add(tok, (prompt_tokens.len() + step) as i32, &[0], true)
            .ok()?;
        ctx.decode(&mut b2).ok()?;
    }
    Some(
        String::from_utf8_lossy(&vocab.detokenize(&gen, true, false))
            .trim()
            .to_string(),
    )
}

// ── Applying a fix with synthetic keystrokes ────────────────────────────────

/// Backspace ×`n`, paste `text` from the clipboard, restore the clipboard.
/// Same machinery as the hotkey path, kept local so live correction never
/// fights the undo stack or the preview window.
fn apply_via_clipboard(n_backspaces: usize, text: &str) {
    let saved = crate::pasteboard::get_text();
    crate::pasteboard::set_text(text);
    for _ in 0..n_backspaces {
        keys::press_key(VK_BACKSPACE);
        std::thread::sleep(Duration::from_millis(2));
    }
    keys::send_command_key(VK_ANSI_V);
    std::thread::sleep(Duration::from_millis(150));
    match saved {
        Some(t) => crate::pasteboard::set_text(&t),
        None => crate::pasteboard::set_text(""),
    };
}

// ── Public control API ──────────────────────────────────────────────────────

/// Start watching keystrokes. Reverts the config flag (and refreshes the tray)
/// when a precondition is missing, so the tray never lies about the state.
pub fn start(app: &tauri::AppHandle) {
    if !accessibility_granted() {
        notify(
            app,
            "Live correction",
            "Accessibility permission is required. Grant it, then toggle Live Correction on again.",
        );
        revert_flag(app);
        return;
    }
    if model_path(app).is_none() {
        notify(
            app,
            "Live correction: model missing",
            &format!(
                "Run scripts/fetch-model.sh to download {MODEL_FILE}, then toggle it on again."
            ),
        );
        revert_flag(app);
        return;
    }

    let state = app.state::<crate::AppState>();
    let mut ctrl = state.live.lock().unwrap();
    if ctrl.running {
        return;
    }

    let (tx, rx) = mpsc::channel();
    ctrl.shutdown.store(false, Ordering::SeqCst);
    ctrl.tx = Some(tx.clone());

    let tap_ctx = Arc::new(TapCtx {
        state: Mutex::new(WordState {
            word: String::new(),
            context: Vec::new(),
            chars_since_boundary: 0,
            last_fix: None,
            undo_window_ms: state.config.lock().unwrap().live_undo_window_ms,
        }),
        tx: tx.clone(),
    });

    let runloop_slot = Arc::new(Mutex::new(None));
    let tap_handle = spawn_tap_thread(tap_ctx.clone(), runloop_slot.clone());
    let worker_handle = spawn_worker_thread(app.clone(), rx, ctrl.shutdown.clone(), tap_ctx);

    ctrl.tap_handle = Some(tap_handle);
    ctrl.worker_handle = Some(worker_handle);
    ctrl.running = true;
    log::info!("live: started");
}

/// Stop everything and free the model. Safe to call when not running.
pub fn stop(app: &tauri::AppHandle) {
    let state = app.state::<crate::AppState>();
    let mut ctrl = state.live.lock().unwrap();
    if !ctrl.running {
        return;
    }
    ctrl.running = false;
    ctrl.shutdown.store(true, Ordering::SeqCst);
    let rl = ctrl.runloop_slot.lock().unwrap().take();
    let tap = ctrl.tap_handle.take();
    let worker = ctrl.worker_handle.take();
    drop(ctrl); // never join while holding the state lock

    if let Some(rl) = rl {
        unsafe { CFRunLoopStop(rl as *mut std::ffi::c_void) };
    }
    if let Some(t) = tap {
        let _ = t.join();
    }
    if let Some(w) = worker {
        let _ = w.join();
    }
    log::info!("live: stopped");
}

/// Tray-menu / kill-hotkey entry point: flip the saved flag, start or stop,
/// refresh the tray so the checkmark follows reality.
pub fn toggle(app: &tauri::AppHandle) {
    let state = app.state::<crate::AppState>();
    let want = {
        let mut cfg = state.config.lock().unwrap();
        cfg.live_correction = !cfg.live_correction;
        let want = cfg.live_correction;
        if let Err(e) = crate::config::save(&cfg) {
            log::error!("live: saving config: {e}");
        }
        want
    };
    if want {
        start(app);
    } else {
        stop(app);
    }
    crate::refresh_tray(app);
}

fn revert_flag(app: &tauri::AppHandle) {
    let st = app.state::<crate::AppState>();
    let mut cfg = st.config.lock().unwrap();
    cfg.live_correction = false;
    if let Err(e) = crate::config::save(&cfg) {
        log::error!("live: reverting config: {e}");
    }
    drop(cfg);
    crate::refresh_tray(app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualifying_words() {
        assert!(word_qualifies("quik"));
        assert!(word_qualifies("café"));
        assert!(word_qualifies("state-of-the-art"));
        assert!(word_qualifies("l'homme"));
        assert!(!word_qualifies("ab")); // too short
        assert!(!word_qualifies("hello1")); // digits
        assert!(!word_qualifies("https://x.io/path")); // punctuation
        assert!(!word_qualifies("")); // empty
        assert!(!word_qualifies("你好")); // CJK never qualifies
    }

    #[test]
    fn boundaries_and_word_chars() {
        assert!(is_boundary(' '));
        assert!(is_boundary('.'));
        assert!(is_boundary(','));
        assert!(!is_boundary('x'));
        assert!(is_word_char('é'));
        assert!(is_word_char('-'));
        assert!(!is_word_char(' '));
    }

    #[test]
    fn edit_distance_basics() {
        let c = |s: &str| s.chars().collect::<Vec<_>>();
        assert_eq!(edit_distance(&c("kitten"), &c("sitting")), 3);
        assert_eq!(edit_distance(&c("abc"), &c("abc")), 0);
        assert_eq!(edit_distance(&c(""), &c("ab")), 2);
        // Adjacent transpositions count as one edit (Damerau).
        assert_eq!(edit_distance(&c("teh"), &c("the")), 1);
        assert_eq!(edit_distance(&c("recieve"), &c("receive")), 1);
        // …but a rewording does not.
        assert_eq!(edit_distance(&c("the"), &c("there")), 2);
    }

    #[test]
    fn replacement_extraction_is_conservative() {
        // Direct single-word answers.
        assert_eq!(extract_replacement("quik", "quick").as_deref(), Some("quick"));
        assert_eq!(extract_replacement("cafe", "café").as_deref(), Some("café"));
        // No change → nothing to apply.
        assert_eq!(extract_replacement("the", "the"), None);
        // A rewording (too far away) is rejected.
        assert_eq!(extract_replacement("the", "there"), None);
        // Unchanged word inside a phrase → nothing to apply.
        assert_eq!(extract_replacement("recieve", "recieve the package"), None);
        // Phrase output: the closest changed token wins.
        assert_eq!(
            extract_replacement("recieve", "receive the package").as_deref(),
            Some("receive")
        );
        // Length runaway is rejected by the budget.
        assert_eq!(extract_replacement("cat", "catastrophically"), None);
        // Punctuation around the token is stripped.
        assert_eq!(
            extract_replacement("quik", "\"quick,\"").as_deref(),
            Some("quick")
        );
    }

    #[test]
    fn prompt_contains_the_target_word() {
        let p = build_prompt(&["the".to_string(), "lazy".to_string()], "dog");
        assert!(p.contains("the lazy dog"));
        assert!(p.contains("Last word: dog"));
    }
}