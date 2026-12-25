// Live correction — a local in-process model fixes typos as you type.
//
// Two threads, started together when the user enables the feature in the tray:
//
//   • tap thread    — a LISTEN-ONLY CGEventTap on keyDown events (and mouse
//     clicks, only to notice that the caret may have moved). It never
//     blocks or modifies keystrokes (the app receives every key immediately);
//     it only watches, accumulates the current word, and queues a correction
//     request when a word is finished by a boundary character.
//   • worker thread — owns the llama.cpp model + context (not Send, so they
//     live here and nowhere else). Drains the queue, keeps only the newest
//     pending word (words that went stale while the model thought are dropped),
//     runs greedy decoding (~150–400 ms on M1 CPU — measured by
//     correctr-live-spike, 2026-12-14), and applies the fix with the same
//     synthetic keystrokes: backspace ×N, then type the replacement (not a
//     paste — smart paste in Cocoa apps drops the trailing space).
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
//   • A fix or undo is dropped if there was any input — a key, a shortcut, a
//     click — since the word it belongs to was finished.
//   • Typed words are never written to the log.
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
    context::params::LlamaContextParams, llama_backend::LlamaBackend, llama_batch::LlamaBatch,
    model::params::LlamaModelParams, model::LlamaModel, token::LlamaToken, LlamaCppError,
};

use crate::{accessibility_granted, notify};

/// Bundled model file name (fetched by scripts/fetch-model.sh).
pub const MODEL_FILE: &str = "Qwen3-0.6B-Q4_K_M.gguf";

// ── CGEventTap FFI (listen-only observation; nothing is ever filtered) ─────

const CG_EVENT_TAP_LOCATION: u32 = 0; // kCGHIDEventTap
const CG_TAP_PLACE_HEAD: u32 = 0; // kCGHeadInsertEventTap
const CG_TAP_OPTION_LISTEN_ONLY: u32 = 1;
const CG_EVENT_KEY_DOWN: i64 = 10; // kCGEventKeyDown
const CG_EVENT_LEFT_MOUSE_DOWN: i64 = 1;
const CG_EVENT_RIGHT_MOUSE_DOWN: i64 = 3;
/// Delivered whatever the mask says when macOS switches the tap off — after a
/// slow callback, or on secure-input toggles. Left alone, the tap stays dead.
const CG_EVENT_TAP_DISABLED_BY_TIMEOUT: i64 = 0xFFFF_FFFE;
const CG_EVENT_TAP_DISABLED_BY_USER_INPUT: i64 = 0xFFFF_FFFF;
const CG_KEYBOARD_EVENT_KEYCODE: i32 = 9; // kCGKeyboardEventKeycode
const VK_BACKSPACE: u16 = 51; // kVK_Delete
const VK_SPACE: u16 = 49;
const VK_RETURN: u16 = 36;
const VK_TAB: u16 = 48;
const CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
/// kCGEventSourceUserData: our own synthetic keystrokes carry SYNTHETIC_MARK
/// here, so the tap can ignore them instead of mistaking them for typing.
const CG_EVENT_SOURCE_USER_DATA: i32 = 42;
const SYNTHETIC_MARK: i64 = 0x00C0_4EC7;
/// Command, option or control held ⇒ a shortcut chord, not typing. Ignore.
const FLAG_CMD: u64 = 1 << 20;
const FLAG_OPTION: u64 = 1 << 19;
const FLAG_CONTROL: u64 = 1 << 18;

type TapCallback = extern "C" fn(
    *mut std::ffi::c_void,
    i64,
    *mut std::ffi::c_void,
    *mut std::ffi::c_void,
) -> *mut std::ffi::c_void;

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
    );
    fn CGEventSourceCreate(state_id: i32) -> *mut std::ffi::c_void;
    fn CGEventCreateKeyboardEvent(
        source: *mut std::ffi::c_void,
        keycode: u16,
        key_down: bool,
    ) -> *mut std::ffi::c_void;
    fn CGEventKeyboardSetUnicodeString(
        event: *mut std::ffi::c_void,
        length: u64,
        string: *const u16,
    );
    fn CGEventSetFlags(event: *mut std::ffi::c_void, flags: u64);
    fn CGEventSetIntegerValueField(event: *mut std::ffi::c_void, field: i32, value: i64);
    fn CGEventPost(tap: u32, event: *mut std::ffi::c_void);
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
    fn CFRunLoopRunInMode(
        mode: *const std::ffi::c_void,
        seconds: f64,
        return_after_source_handled: u8,
    ) -> i32;
    fn CFRelease(cf: *mut std::ffi::c_void);
    static kCFRunLoopCommonModes: *const std::ffi::c_void;
    static kCFRunLoopDefaultMode: *const std::ffi::c_void;
}

// ── Events crossing the tap → worker channel ───────────────────────────────

#[derive(Debug, PartialEq)]
enum LiveEvent {
    /// A word finished at a boundary character. `seq` is the input counter at
    /// that moment: if it has moved on, the caret is no longer right after
    /// the boundary and the word must not be touched.
    WordCompleted {
        word: String,
        boundary: char,
        seq: u64,
    },
    /// The user hit Backspace right after a fix — revert it.
    UndoRequested {
        original: String,
        replacement: String,
        boundary: char,
        seq: u64,
    },
}

/// One user input, as far as word tracking cares.
enum Input<'a> {
    Backspace,
    /// The character(s) a key press produced (may be empty, e.g. dead keys).
    Text(&'a str),
    /// Anything that may move the caret or edit text in ways we cannot follow:
    /// shortcut chords and mouse clicks.
    Other,
}

#[derive(Clone)]
struct LastFix {
    original: String,
    replacement: String,
    boundary: char,
    at: Instant,
}

/// Typing state, fed by the tap callback; the worker reads `seq` and records
/// `last_fix`.
struct WordState {
    word: String,
    /// Counts every user input, spaces and punctuation included. A fix deletes
    /// a fixed number of characters before the caret, so *any* input since the
    /// word was finished makes it unsafe to apply.
    seq: u64,
    last_fix: Option<LastFix>,
    undo_window_ms: u64,
}

impl WordState {
    fn new(undo_window_ms: u64) -> Self {
        WordState {
            word: String::new(),
            seq: 0,
            last_fix: None,
            undo_window_ms,
        }
    }

    fn on_input(&mut self, input: Input) -> Option<LiveEvent> {
        self.seq += 1;
        // Only a Backspace as the very next input undoes a fix.
        let pending_fix = self.last_fix.take();

        let text = match input {
            Input::Other => {
                self.word.clear();
                return None;
            }
            Input::Backspace => {
                self.word.clear();
                let fix = pending_fix?;
                if fix.at.elapsed().as_millis() >= u128::from(self.undo_window_ms) {
                    return None;
                }
                return Some(LiveEvent::UndoRequested {
                    original: fix.original,
                    replacement: fix.replacement,
                    boundary: fix.boundary,
                    seq: self.seq,
                });
            }
            Input::Text(text) => text,
        };

        let mut event = None;
        for c in text.chars() {
            // Only a boundary that is the last character typed leaves the
            // caret where a fix expects it.
            event = None;
            if is_word_char(c) {
                self.word.push(c);
                continue;
            }
            let finished = std::mem::take(&mut self.word);
            if is_boundary(c) && word_qualifies(&finished) {
                event = Some(LiveEvent::WordCompleted {
                    word: finished,
                    boundary: c,
                    seq: self.seq,
                });
            }
        }
        event
    }

    /// Remember a fix for the undo window — unless the user typed while it was
    /// being applied, in which case Backspace must stay a plain Backspace.
    fn record_fix(&mut self, seq: u64, original: &str, replacement: &str, boundary: char) {
        if self.seq == seq {
            self.last_fix = Some(LastFix {
                original: original.to_string(),
                replacement: replacement.to_string(),
                boundary,
                at: Instant::now(),
            });
        }
    }
}

/// What the tap callback needs. One Arc is created in `start()` and shared:
/// the tap thread leaks it as the refcon (and reclaims it when its run loop
/// exits), the worker keeps a clone to record fixes for the undo window.
struct TapCtx {
    state: Mutex<WordState>,
    tx: Sender<LiveEvent>,
    /// The CFMachPortRef of our tap (as usize), so the callback can re-enable it.
    tap: std::sync::atomic::AtomicUsize,
}

/// Control block stored in AppState.
pub struct LiveControl {
    running: bool,
    shutdown: Arc<AtomicBool>,
    #[allow(dead_code)]
    tx: Option<Sender<LiveEvent>>,
    tap_handle: Option<std::thread::JoinHandle<()>>,
    worker_handle: Option<std::thread::JoinHandle<()>>,
}

impl LiveControl {
    pub fn new() -> Self {
        LiveControl {
            running: false,
            shutdown: Arc::new(AtomicBool::new(false)),
            tx: None,
            tap_handle: None,
            worker_handle: None,
        }
    }
}

// ── Pure helpers (unit-tested at the bottom) ────────────────────────────────

/// A word is worth offering to the model when it is a plausible Latin token:
/// 3–24 letters, optionally joined by apostrophes/hyphens. Digits, URLs, code
/// and CJK never qualify.
fn word_qualifies(w: &str) -> bool {
    let n = w.chars().count();
    if !(3..=24).contains(&n) {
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
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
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
    // Compare case-insensitively; match_case restores the typed casing.
    let o: Vec<char> = original.to_lowercase().chars().collect();
    let budget = max_dist(original);
    let mut best: Option<(usize, String)> = None;
    for tok in output.split_whitespace() {
        // Strip surrounding punctuation, keep the word-ish core.
        let tok =
            tok.trim_matches(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-' || c == '’'));
        if tok.is_empty() || tok == original {
            continue;
        }
        if is_risky_rewrite(original, tok) {
            continue;
        }
        let t: Vec<char> = tok.to_lowercase().chars().collect();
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
    best.map(|(_, t)| match_case(original, &t))
}

/// Edits that are one keystroke away but change a *real* word into another
/// real word — the model does these with a valid input ("its" → "it's",
/// "cant" → "can"). Never worth the risk while the user is typing.
fn is_risky_rewrite(original: &str, candidate: &str) -> bool {
    let strip = |s: &str| -> String {
        s.chars()
            .filter(|c| *c != '\'' && *c != '’')
            .flat_map(char::to_lowercase)
            .collect()
    };
    // Only an apostrophe added/removed: a contraction choice, not a typo.
    if strip(original) == strip(candidate) {
        return true;
    }
    // Truncation to a prefix ("cant" → "can", "used" → "use") — unless what
    // was cut is a doubled final letter, the classic key-repeat typo
    // ("untill" → "until").
    let (o, c) = (original.to_lowercase(), candidate.to_lowercase());
    if c.len() < o.len() && o.starts_with(&c) {
        let tail: Vec<char> = o[c.len()..].chars().collect();
        let doubled = tail.len() == 1 && c.ends_with(tail[0]);
        return !doubled;
    }
    false
}

/// Carry the typed word's capitalisation over to the replacement: the model
/// lowercases ("Thsi" → "this"); an all-caps word stays all caps.
fn match_case(original: &str, replacement: &str) -> String {
    let letters: Vec<char> = original.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.len() > 1 && letters.iter().all(|c| c.is_uppercase()) {
        return replacement.to_uppercase();
    }
    match (original.chars().next(), replacement.chars().next()) {
        (Some(o), Some(r)) if o.is_uppercase() && r.is_lowercase() => {
            let mut out: String = r.to_uppercase().collect();
            out.push_str(&replacement[r.len_utf8()..]);
            out
        }
        _ => replacement.to_string(),
    }
}

/// A plain few-shot completion over the bare word. Measured against the
/// bundled Qwen3-0.6B (correctr-live-spike/examples/wordprobe.rs, 2026-12-14):
/// an instruction-style prompt ("Fix the LAST WORD of the sentence…") made the
/// model echo every typo back unchanged — 0/12 fixed — while this form fixes
/// 12/12 and leaves correct words and names alone, at ~150 ms. Sentence
/// context made things worse (the model copied the examples' words), so the
/// prompt carries the word only. Including the correct-word lines matters:
/// they teach "unchanged" as a valid answer.
fn build_prompt(word: &str) -> String {
    format!(
        "Correct the spelling of each word.\n\
         hte -> the\n\
         house -> house\n\
         becuase -> because\n\
         running -> running\n\
         adress -> address\n\
         {word} ->"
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
    let ctx: &TapCtx = unsafe { &*(refcon as *const TapCtx) };
    if event_type == CG_EVENT_TAP_DISABLED_BY_TIMEOUT
        || event_type == CG_EVENT_TAP_DISABLED_BY_USER_INPUT
    {
        let tap = ctx.tap.load(Ordering::SeqCst);
        if tap != 0 {
            unsafe { CGEventTapEnable(tap as *mut std::ffi::c_void, true) };
            log::warn!("live: event tap was disabled by the system — re-enabled");
        }
        return event;
    }
    // Our own backspaces / retyped text: not the user's typing.
    if unsafe { CGEventGetIntegerValueField(event, CG_EVENT_SOURCE_USER_DATA) } == SYNTHETIC_MARK {
        return event;
    }

    let mut buf = [0u16; 16];
    let typed;
    // A mouse click may have moved the caret; a shortcut chord may do anything.
    let untracked = event_type != CG_EVENT_KEY_DOWN
        || unsafe { CGEventGetFlags(event) } & (FLAG_CMD | FLAG_OPTION | FLAG_CONTROL) != 0;
    let input = if untracked {
        Input::Other
    } else if unsafe { CGEventGetIntegerValueField(event, CG_KEYBOARD_EVENT_KEYCODE) }
        == VK_BACKSPACE as i64
    {
        Input::Backspace
    } else {
        // Extract the typed character(s) — layout- and shift-aware.
        let mut actual = 0u64;
        unsafe { CGEventKeyboardGetUnicodeString(event, 16, &mut actual, buf.as_mut_ptr()) };
        typed = String::from_utf16_lossy(&buf[..(actual as usize).min(16)]);
        Input::Text(&typed)
    };

    // Poisoned: stay silent rather than panic inside a C callback.
    if let Ok(mut ws) = ctx.state.lock() {
        if let Some(ev) = ws.on_input(input) {
            let _ = ctx.tx.send(ev);
        }
    }
    event
}

// ── Tap thread ──────────────────────────────────────────────────────────────

fn spawn_tap_thread(
    app: tauri::AppHandle,
    tap_ctx: Arc<TapCtx>,
    shutdown: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let refcon = Arc::into_raw(tap_ctx.clone()) as *mut std::ffi::c_void;

        let mask: u64 = (1 << CG_EVENT_KEY_DOWN)
            | (1 << CG_EVENT_LEFT_MOUSE_DOWN)
            | (1 << CG_EVENT_RIGHT_MOUSE_DOWN);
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
            abort_start(
                &app,
                &shutdown,
                "Live correction",
                "Could not create the keystroke tap. Try again after granting Accessibility.",
            );
            unsafe {
                drop(Arc::from_raw(refcon as *const TapCtx));
            }
            return;
        }

        tap_ctx.tap.store(tap as usize, Ordering::SeqCst);
        let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null_mut(), tap, 0) };
        if source.is_null() {
            log::error!("live: no run-loop source for the event tap");
            abort_start(
                &app,
                &shutdown,
                "Live correction",
                "Could not start the keystroke tap. Try again.",
            );
            unsafe {
                CFRelease(tap);
                drop(Arc::from_raw(refcon as *const TapCtx));
            }
            return;
        }
        let rl = unsafe { CFRunLoopGetCurrent() };
        unsafe {
            CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
            CFRelease(source);
            CGEventTapEnable(tap, true);
        }
        log::info!("live: event tap active (listen-only)");
        // Run in short slices and poll the shutdown flag rather than relying on
        // CFRunLoopStop from another thread: a stop that arrives before the
        // loop is actually running would otherwise be lost and hang forever.
        while !shutdown.load(Ordering::SeqCst) {
            unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.25, 0) };
        }

        tap_ctx.tap.store(0, Ordering::SeqCst);
        unsafe {
            CGEventTapEnable(tap, false);
            CFRelease(tap);
        }
        // Reclaim the leaked refcon; the worker's Arc (if any) keeps TapCtx alive.
        unsafe {
            drop(Arc::from_raw(refcon as *const TapCtx));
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
                abort_start(
                    &app,
                    &shutdown,
                    "Live correction: model missing",
                    &format!(
                        "Run scripts/fetch-model.sh to download {MODEL_FILE}, then toggle it on again."
                    ),
                );
                return;
            }
        };

        log::info!("live: loading model {}", model_path.display());
        // The backend is a process-wide singleton. After a quick off/on toggle
        // the previous worker may still be holding it: wait for it to let go.
        let backend = loop {
            if shutdown.load(Ordering::SeqCst) {
                return;
            }
            match LlamaBackend::init() {
                Ok(b) => break b,
                Err(LlamaCppError::BackendAlreadyInitialized) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    abort_start(
                        &app,
                        &shutdown,
                        "Live correction",
                        &format!("Failed to init llama backend: {e}"),
                    );
                    return;
                }
            }
        };
        let model =
            match LlamaModel::load_from_file(&backend, &model_path, &LlamaModelParams::default()) {
                Ok(m) => m,
                Err(e) => {
                    abort_start(
                        &app,
                        &shutdown,
                        "Live correction",
                        &format!("Failed to load model: {e}"),
                    );
                    return;
                }
            };
        let mut ctx = match model.new_context(
            &backend,
            LlamaContextParams::default().with_n_ctx(NonZeroU32::new(1024)),
        ) {
            Ok(c) => c,
            Err(e) => {
                abort_start(
                    &app,
                    &shutdown,
                    "Live correction",
                    &format!("Failed to create context: {e}"),
                );
                return;
            }
        };
        let vocab = model.vocab();
        log::info!("live: model ready");

        while !shutdown.load(Ordering::SeqCst) {
            // Collect pending events; keep only the newest (drop stale words —
            // by the time inference finishes, older words are old news).
            // Wait for the first event (with a timeout so shutdown is noticed),
            // then drain whatever else is already queued without waiting: a
            // debounce here only spends the pause the user leaves after a word.
            let mut ev = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(ev) => ev,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            while let Ok(newer) = rx.try_recv() {
                ev = newer;
            }

            match ev {
                LiveEvent::WordCompleted {
                    word,
                    boundary,
                    seq,
                } => {
                    maybe_correct(&app, &tap_ctx, &mut ctx, &vocab, &word, boundary, seq);
                }
                LiveEvent::UndoRequested {
                    original,
                    replacement,
                    boundary,
                    seq,
                } => {
                    if is_stale(&tap_ctx, seq) {
                        continue;
                    }
                    log::info!("live: undo");
                    let (n_backspaces, text) = undo_edit(&original, &replacement, boundary);
                    apply_fix(n_backspaces, &text);
                }
            }
        }
        log::info!("live: worker stopped");
    })
}

/// Has there been any user input since `seq`?
fn is_stale(tap_ctx: &TapCtx, seq: u64) -> bool {
    tap_ctx.state.lock().unwrap().seq != seq
}

/// Re-check every gate that depends on the outside world, then infer.
fn maybe_correct(
    app: &tauri::AppHandle,
    tap_ctx: &Arc<TapCtx>,
    ctx: &mut llama_cpp_2::context::LlamaContext<'_>,
    vocab: &llama_cpp_2::vocab::LlamaVocab<'_>,
    word: &str,
    boundary: char,
    seq: u64,
) {
    // App exclusion + frontmost re-check: the user may have switched apps while
    // the model was thinking — then a fix belongs to a different app.
    let bundle = match crate::frontmost_bundle_id() {
        Some(b) => b,
        None => return,
    };
    {
        let st = app.state::<crate::AppState>();
        if st
            .config
            .lock()
            .unwrap()
            .live_excluded_apps
            .iter()
            .any(|id| id == &bundle)
        {
            return;
        }
    }

    // If the user typed on since the word finished, leave their text alone.
    if is_stale(tap_ctx, seq) {
        log::debug!("live: skip — typing resumed before inference");
        return;
    }

    let t0 = Instant::now();
    let prompt = build_prompt(word);
    let max_new = (word.chars().count() + 6).clamp(8, 24);
    let output = match generate(ctx, vocab, &prompt, max_new) {
        Some(o) => o,
        None => return,
    };

    let replacement = match extract_replacement(word, &output) {
        Some(r) if r != word => r,
        _ => {
            log::debug!("live: no fix ({} ms)", t0.elapsed().as_millis());
            return; // unchanged, or not within the edit-distance budget
        }
    };

    // Second staleness check, after inference (the common case: the user kept
    // typing while the model thought).
    if is_stale(tap_ctx, seq) {
        log::debug!("live: skip — typing resumed during inference");
        return;
    }

    // Never log the words themselves: the log is a plain-text file.
    log::info!("live: fix applied ({} ms)", t0.elapsed().as_millis());
    let (n_backspaces, text) = fix_edit(word, &replacement, boundary);
    apply_fix(n_backspaces, &text);

    if let Ok(mut ws) = tap_ctx.state.lock() {
        ws.record_fix(seq, word, &replacement, boundary);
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

/// Backspace count and text that turn `word` + boundary into the replacement.
fn fix_edit(word: &str, replacement: &str, boundary: char) -> (usize, String) {
    // The word + the boundary char that already landed after it.
    (word.chars().count() + 1, format!("{replacement}{boundary}"))
}

/// Backspace count and text that revert a fix. The tap is listen-only, so the
/// Backspace that asked for the undo has already deleted the boundary: only
/// the replacement itself is left to remove.
fn undo_edit(original: &str, replacement: &str, boundary: char) -> (usize, String) {
    (replacement.chars().count(), format!("{original}{boundary}"))
}

// ── Applying a fix with synthetic keystrokes ────────────────────────────────

/// Backspace ×`n`, then *type* `text` as synthetic keystrokes.
///
/// Not a clipboard paste: Cocoa text views (Notes, TextEdit, Mail…) apply
/// "smart paste" and trim the trailing space of pasted text, which glued the
/// corrected word onto the next one. Typed characters are inserted verbatim,
/// and the user's clipboard is never touched.
fn apply_fix(n_backspaces: usize, text: &str) {
    // One event source for the whole fix — creating and releasing one per
    // keystroke is measurable churn on the apply path (dozens of keys).
    let src = unsafe { CGEventSourceCreate(CG_EVENT_SOURCE_STATE_PRIVATE) };
    for _ in 0..n_backspaces {
        post_key(src, VK_BACKSPACE, None);
    }
    for c in text.chars() {
        let code = match c {
            ' ' => VK_SPACE,
            '\n' => VK_RETURN,
            '\t' => VK_TAB,
            _ => 0,
        };
        let mut units = [0u16; 2];
        post_key(src, code, Some(c.encode_utf16(&mut units)));
    }
    if !src.is_null() {
        unsafe { CFRelease(src) };
    }
}

/// One marked keypress (down + up, no modifiers) on the given event source.
/// With `text`, the event carries that Unicode string, which the receiving
/// app inserts as typed.
fn post_key(src: *mut std::ffi::c_void, keycode: u16, text: Option<&[u16]>) {
    unsafe {
        for down in [true, false] {
            let ev = CGEventCreateKeyboardEvent(src, keycode, down);
            if ev.is_null() {
                continue;
            }
            CGEventSetFlags(ev, 0);
            CGEventSetIntegerValueField(ev, CG_EVENT_SOURCE_USER_DATA, SYNTHETIC_MARK);
            if let Some(t) = text {
                CGEventKeyboardSetUnicodeString(ev, t.len() as u64, t.as_ptr());
            }
            CGEventPost(CG_EVENT_TAP_LOCATION, ev);
            CFRelease(ev);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// The worker or the tap could not start. Without this, after a worker failure the
/// tap thread kept watching every keystroke forever with no worker behind
/// it, while the tray and config claimed live correction was on.
fn abort_start(app: &tauri::AppHandle, shutdown: &Arc<AtomicBool>, title: &str, body: &str) {
    shutdown.store(true, Ordering::SeqCst); // stop the tap thread
    {
        let state = app.state::<crate::AppState>();
        let mut ctrl = state.live.lock().unwrap();
        // Already stopped, or superseded by a newer run: a late failure must
        // not switch that run off.
        if !ctrl.running || !Arc::ptr_eq(&ctrl.shutdown, shutdown) {
            return;
        }
        ctrl.running = false;
    }
    notify(app, title, body);
    revert_flag(app); // saved flag + tray back to "off"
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
    // Lock ordering: `ctrl` (the AppState.live lock) is held until this
    // function returns, across the config read and both spawns. A thread that
    // fails at once therefore blocks in abort_start until `running` is set,
    // and then clears it. Never take the live lock while holding the config
    // lock, and never call abort_start from here — both would deadlock.

    let (tx, rx) = mpsc::channel();
    // A fresh flag per run: threads from a previous run may still be winding
    // down (stop does not wait for them), and must keep seeing `true`.
    ctrl.shutdown = Arc::new(AtomicBool::new(false));
    ctrl.tx = Some(tx.clone());

    let tap_ctx = Arc::new(TapCtx {
        state: Mutex::new(WordState::new(
            state.config.lock().unwrap().live_undo_window_ms,
        )),
        tx: tx.clone(),
        tap: std::sync::atomic::AtomicUsize::new(0),
    });

    let tap_handle = spawn_tap_thread(app.clone(), tap_ctx.clone(), ctrl.shutdown.clone());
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
    ctrl.tx = None;
    let tap = ctrl.tap_handle.take();
    let worker = ctrl.worker_handle.take();
    drop(ctrl);

    // Never join on the caller's thread: this runs from the tray menu / hotkey
    // on the main thread, and the worker may be mid model-load or inference
    // for seconds. Both threads exit on their own once they see the flag.
    std::thread::spawn(move || {
        if let Some(t) = tap {
            let _ = t.join();
        }
        if let Some(w) = worker {
            let _ = w.join();
        }
        log::info!("live: stopped");
    });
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
        assert_eq!(
            extract_replacement("quik", "quick").as_deref(),
            Some("quick")
        );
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
        // Real-word rewrites the model makes on valid input are refused.
        assert_eq!(extract_replacement("its", "it's"), None);
        assert_eq!(extract_replacement("cant", "can"), None);
        // …but a genuine deletion typo still goes through.
        assert_eq!(
            extract_replacement("untill", "until").as_deref(),
            Some("until")
        );
        // Capitalisation of the typed word is kept.
        assert_eq!(extract_replacement("Thsi", "this").as_deref(), Some("This"));
        assert_eq!(extract_replacement("TEH", "the").as_deref(), Some("THE"));
        // Punctuation around the token is stripped.
        assert_eq!(
            extract_replacement("quik", "\"quick,\"").as_deref(),
            Some("quick")
        );
    }

    /// A text field plus the tap watching it. Like the real listen-only tap,
    /// every user key reaches the field whether or not it triggers an event.
    struct Field {
        text: String,
        ws: WordState,
    }

    impl Field {
        fn new() -> Self {
            Field {
                text: String::new(),
                ws: WordState::new(60_000),
            }
        }

        fn type_text(&mut self, s: &str) -> Option<LiveEvent> {
            let mut last = None;
            for c in s.chars() {
                self.text.push(c);
                last = self
                    .ws
                    .on_input(Input::Text(c.encode_utf8(&mut [0; 4])))
                    .or(last);
            }
            last
        }

        fn backspace(&mut self) -> Option<LiveEvent> {
            self.text.pop();
            self.ws.on_input(Input::Backspace)
        }

        fn apply(&mut self, (n_backspaces, text): (usize, String)) {
            for _ in 0..n_backspaces {
                self.text.pop();
            }
            self.text.push_str(&text);
        }

        /// What the worker does with a finished word, minus the model.
        /// Returns whether the fix was applied.
        fn fix(&mut self, ev: LiveEvent, replacement: &str) -> bool {
            let LiveEvent::WordCompleted {
                word,
                boundary,
                seq,
            } = ev
            else {
                panic!("not a finished word: {ev:?}");
            };
            if self.ws.seq != seq {
                return false;
            }
            self.apply(fix_edit(&word, replacement, boundary));
            self.ws.record_fix(seq, &word, replacement, boundary);
            true
        }
    }

    #[test]
    fn undo_restores_exactly_what_was_typed() {
        let mut f = Field::new();
        let ev = f.type_text("see teh ").unwrap();
        assert!(f.fix(ev, "the"));
        assert_eq!(f.text, "see the ");

        let Some(LiveEvent::UndoRequested {
            original,
            replacement,
            boundary,
            ..
        }) = f.backspace()
        else {
            panic!("Backspace right after a fix must undo it");
        };
        f.apply(undo_edit(&original, &replacement, boundary));
        assert_eq!(f.text, "see teh ");
        // An undo does not offer another undo.
        assert_eq!(f.backspace(), None);
    }

    #[test]
    fn any_input_after_the_word_drops_the_fix() {
        for typed in ["see teh, ", "see teh  ", "see teh...", "see teh x"] {
            let mut f = Field::new();
            let ev = f.type_text(typed).unwrap();
            assert!(!f.fix(ev, "the"), "{typed:?}");
            assert_eq!(f.text, typed);
        }
        // Shortcuts and mouse clicks can move the caret.
        let mut f = Field::new();
        let ev = f.type_text("see teh ").unwrap();
        f.ws.on_input(Input::Other);
        assert!(!f.fix(ev, "the"));
    }

    #[test]
    fn undo_is_only_offered_to_the_very_next_input() {
        // Something else came first.
        let mut f = Field::new();
        let ev = f.type_text("teh ").unwrap();
        assert!(f.fix(ev, "the"));
        f.ws.on_input(Input::Other);
        assert_eq!(f.backspace(), None);

        // The user typed while the fix was being applied.
        let mut ws = WordState::new(60_000);
        ws.on_input(Input::Text("teh "));
        let seq = ws.seq;
        ws.on_input(Input::Text("x"));
        ws.record_fix(seq, "teh", "the", ' ');
        assert_eq!(ws.on_input(Input::Backspace), None);
    }

    #[test]
    fn prompt_contains_the_target_word() {
        let p = build_prompt("dgo");
        assert!(p.ends_with("\ndgo ->"));
    }
}
