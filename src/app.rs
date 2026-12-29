//! Desktop app: tray icon, listening pill + sounds, dictation history, note-taker.
//! Plain Win32 (no browser engine, no GUI toolkit), so it opens instantly and idles small.
use crate::{audio::{self, RATE}, context::{self, Ctx}, data_dir, flow, homework, log, schedule, stt};
use chrono::{DateTime, Local};
use serde_json::{json, Value};
use std::{cell::{Cell, RefCell}, fs, path::PathBuf, sync::{atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst}, mpsc, Arc, LazyLock, Mutex},
          thread::{self, JoinHandle}, time::{Duration, Instant}};
use whisper_rs::WhisperContext;
use windows::{core::*, Win32::{Foundation::*, Graphics::{Dwm::*, Gdi::*}, System::{LibraryLoader::GetModuleHandleW, Registry::*},
    UI::{Controls::{SetWindowTheme, DRAWITEMSTRUCT, ODS_FOCUS}, HiDpi::{GetDpiForSystem, GetDpiForWindow}, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*}}};

const SUMMARY_PROMPT: &str = r####"Summarise this transcript of a session between "You" (the user's microphone) and
"Computer" (audio the computer played: an AI assistant, a call, a video). Markdown only:
a 2-3 sentence overview, then "### Key points" bullets, then "### To-dos" bullets (or "None").
Use only what is in the transcript."####;
const DOUBLE_TAP: Duration = Duration::from_millis(600); // allowed between the two taps
const CTRL: u8 = 1; const WIN: u8 = 2; const ALT: u8 = 4; const SHIFT: u8 = 8;
const CTRL_WIN: u8 = CTRL | WIN; // dictate
const ALT_WIN: u8 = ALT | WIN; // homework note
const SHIFT_WIN: u8 = SHIFT | WIN; // schedule change
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");

// control ids (1 and 2 are IDOK/IDCANCEL, which IsDialogMessage sends for Enter/Esc)
const TAB_H: i32 = 11; const TAB_N: i32 = 12;
const H_HINT: i32 = 101; const H_LIST: i32 = 102; const H_TEXT: i32 = 103; const H_COPY: i32 = 104;
const H_RAW: i32 = 105; const H_FIX: i32 = 106; const H_HINT2: i32 = 107;
const N_HINT: i32 = 201; const N_BTN: i32 = 202; const N_STATUS: i32 = 203; const N_LIST: i32 = 204;
const N_OPEN: i32 = 205; const N_FOLDER: i32 = 206;
const M_OPEN: usize = 301; const M_NOTES: usize = 302; const M_COPY: usize = 303; const M_STARTUP: usize = 304; const M_QUIT: usize = 305;
const HISTORY_IDS: [i32; 7] = [H_HINT, H_LIST, H_TEXT, H_COPY, H_RAW, H_FIX, H_HINT2];
const NOTES_IDS: [i32; 6] = [N_HINT, N_BTN, N_STATUS, N_LIST, N_OPEN, N_FOLDER];
const HINTS: [i32; 4] = [H_HINT, H_HINT2, N_HINT, N_STATUS];
const WM_TRAY: u32 = WM_APP + 1;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF { COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16) }
const BG: COLORREF = rgb(0x18, 0x18, 0x1d);
const FIELD: COLORREF = rgb(0x24, 0x24, 0x2b);
const FG: COLORREF = rgb(0xec, 0xec, 0xf1);
const HINT: COLORREF = rgb(0x9a, 0x9a, 0xa6);
const ACCENT: COLORREF = rgb(0x7c, 0x5c, 0xff);
const GREY: COLORREF = rgb(0x3b, 0x3b, 0x47);
const RED: COLORREF = rgb(0xd6, 0x40, 0x3a);

// ---------- state shared with worker threads ----------

#[derive(Clone)]
struct Entry { time: String, text: String, raw: String }

#[derive(Default)]
struct Shared {
    model: Mutex<Option<WhisperContext>>, // locked while transcribing: dictation and notes share one GPU model
    ready: AtomicBool,
    failed: AtomicBool,
    recording: AtomicBool,
    chunks: Mutex<Vec<f32>>,
    notes_mic: Mutex<Option<Vec<f32>>>, // Some while taking notes
    jobs: AtomicUsize,                   // running transcriptions
    queue: Mutex<Vec<Box<dyn FnOnce() + Send>>>, // work for the UI thread
    history: Mutex<Vec<Entry>>,
}
static S: LazyLock<Shared> = LazyLock::new(Shared::default);

/// Runs `f` on the UI thread at the next tick.
fn post(f: impl FnOnce() + Send + 'static) { S.queue.lock().unwrap().push(Box::new(f)); }

struct Job;
impl Job { fn new() -> Self { S.jobs.fetch_add(1, SeqCst); Job } }
impl Drop for Job { fn drop(&mut self) { S.jobs.fetch_sub(1, SeqCst); } }

// ---------- state owned by the UI thread ----------

struct Notes { started: DateTime<Local>, t0: Instant, stop: Arc<AtomicBool>, spk: Arc<Mutex<Vec<f32>>>, thread: JoinHandle<()> }

#[derive(Default)]
struct Ui {
    last_tap: Option<(Instant, u8)>, // when, and which combo
    keys: (u8, u8), // held modifier bits, the combo (CTRL_WIN, ALT_WIN or SHIFT_WIN) that was down together, or 0
    mode: u8, // the combo that started the current recording: what it is for
    flash: Option<(String, COLORREF, Instant)>, // message on the pill until then
    ctx: Option<mpsc::Receiver<Ctx>>,
    notes: Option<Notes>,
    note_files: Vec<PathBuf>,
    pill: Option<(String, COLORREF)>,
}

thread_local! {
    static MAIN: Cell<HWND> = Cell::new(HWND::default());
    static PILL: Cell<HWND> = Cell::new(HWND::default());
    static TAB: Cell<i32> = Cell::new(TAB_H);
    static GDI: Cell<(HFONT, HFONT, HBRUSH, HBRUSH, HICON)> = Cell::new(Default::default()); // font, bold, bg, field, icon
    static UI: RefCell<Ui> = RefCell::new(Ui::default());
}
// UI is only borrowed briefly and never across a Win32 call that can re-enter a window procedure.
fn ui<R>(f: impl FnOnce(&mut Ui) -> R) -> R { UI.with(|u| f(&mut u.borrow_mut())) }

// ---------- small helpers ----------

fn h(s: &str) -> HSTRING { HSTRING::from(s) }
unsafe fn item(id: i32) -> HWND { GetDlgItem(MAIN.get(), id).unwrap_or_default() }
unsafe fn send(w: HWND, msg: u32, wp: usize, lp: isize) -> isize { SendMessageW(w, msg, WPARAM(wp), LPARAM(lp)).0 }
unsafe fn set_text(id: i32, s: &str) { let _ = SetWindowTextW(item(id), &h(s)); }
unsafe fn get_text(w: HWND) -> String {
    let mut buf = vec![0u16; GetWindowTextLengthW(w) as usize + 1];
    let n = GetWindowTextW(w, &mut buf);
    String::from_utf16_lossy(&buf[..n as usize])
}
unsafe fn scale(v: i32) -> i32 { v * GetDpiForWindow(MAIN.get()).max(96) as i32 / 96 }
fn copy(text: &str) { if let Ok(mut c) = arboard::Clipboard::new() { let _ = c.set_text(text); } }
unsafe fn open(path: &std::path::Path) { ShellExecuteW(None, w!("open"), &h(&path.to_string_lossy()), None, None, SW_SHOWNORMAL); }

fn load_history() -> Vec<Entry> {
    fs::read_to_string(data_dir().join("history.jsonl")).unwrap_or_default().lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .map(|v| Entry { time: v["time"].as_str().unwrap_or("").into(), text: v["text"].as_str().unwrap_or("").into(), raw: v["raw"].as_str().unwrap_or("").into() })
        .collect()
}

fn add_history(raw: &str, text: &str) -> Entry {
    let e = Entry { time: Local::now().format("%Y-%m-%dT%H:%M:%S").to_string(), text: text.into(), raw: raw.into() };
    flow::append_line("history.jsonl", &json!({"time": e.time, "text": e.text, "raw": e.raw}).to_string());
    e
}

// runs the "LocalFlow Startup" scheduled task (highest privileges, --hidden): an elevated app is needed to hear the
// hotkey and paste in admin windows, and the task elevates without a UAC prompt. Task is set up by hand (README).
fn startup_cmd() -> String { r#"schtasks.exe /run /tn "LocalFlow Startup""#.into() }

unsafe fn startup_value() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("LocalFlow"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut len)).ok().ok()?;
    Some(String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
}

unsafe fn set_startup(on: bool) {
    if on {
        let v: Vec<u16> = startup_cmd().encode_utf16().chain([0]).collect();
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("LocalFlow"), REG_SZ.0, Some(v.as_ptr() as _), (v.len() * 2) as u32);
    } else {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("LocalFlow"));
    }
}

/// The icon embedded by build.rs (resource 1), at `size` px.
unsafe fn load_icon(size: i32) -> HICON {
    let inst = GetModuleHandleW(None).unwrap();
    HICON(LoadImageW(inst, PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR).unwrap().0)
}

// ---------- window ----------

pub unsafe fn run(show: bool) {
    *S.history.lock().unwrap() = load_history();
    if startup_value().is_some_and(|v| v != startup_cmd()) { set_startup(true); } // e.g. still pointing at the Python version

    let inst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
    let dpi = GetDpiForSystem() as i32;
    let font = |weight: i32| CreateFontW(-10 * dpi / 72, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET.0 as u32, OUT_DEFAULT_PRECIS.0 as u32,
        CLIP_DEFAULT_PRECIS.0 as u32, CLEARTYPE_QUALITY.0 as u32, 0, w!("Segoe UI"));
    let (icon, big) = (load_icon(GetSystemMetrics(SM_CXSMICON)), load_icon(GetSystemMetrics(SM_CXICON)));
    GDI.set((font(400), font(700), CreateSolidBrush(BG), CreateSolidBrush(FIELD), icon));

    RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(main_proc), hInstance: inst, lpszClassName: w!("LocalFlow"),
        hbrBackground: GDI.get().2, hCursor: LoadCursorW(None, IDC_ARROW).unwrap(), hIcon: big, ..Default::default() });
    RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(pill_proc), hInstance: inst, lpszClassName: w!("LocalFlowPill"),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap(), ..Default::default() });

    let main = CreateWindowExW(WINDOW_EX_STYLE(0), w!("LocalFlow"), w!("Local Flow"), WS_OVERLAPPEDWINDOW,
        CW_USEDEFAULT, CW_USEDEFAULT, 720 * dpi / 96, 500 * dpi / 96, None, None, inst, None).unwrap();
    MAIN.set(main);
    let _ = DwmSetWindowAttribute(main, DWMWA_USE_IMMERSIVE_DARK_MODE, &TRUE as *const _ as _, 4);
    send(main, WM_SETICON, ICON_SMALL as usize, icon.0 as isize);
    send(main, WM_SETICON, ICON_BIG as usize, big.0 as isize);

    let child = |class: PCWSTR, text: &str, style: u32, id: i32| {
        let c = CreateWindowExW(WINDOW_EX_STYLE(0), class, &h(text), WINDOW_STYLE(WS_CHILD.0 | style), 0, 0, 0, 0,
            main, HMENU(id as isize as _), inst, None).unwrap();
        send(c, WM_SETFONT, GDI.get().0 .0 as usize, 1);
        let _ = SetWindowTheme(c, w!("DarkMode_Explorer"), None);
    };
    let (button, tab, list, edit) = (WS_TABSTOP.0, WS_TABSTOP.0 | 0xB, // BS_OWNERDRAW: drawn in tab_draw()
        WS_TABSTOP.0 | WS_VSCROLL.0 | 0x1 | 0x100, // LBS_NOTIFY | LBS_NOINTEGRALHEIGHT
        WS_TABSTOP.0 | WS_VSCROLL.0 | 0x4 | 0x40 | 0x1000); // ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN
    child(w!("BUTTON"), "History", tab | WS_VISIBLE.0, TAB_H);
    child(w!("BUTTON"), "Notes", tab | WS_VISIBLE.0, TAB_N);
    child(w!("STATIC"), "Tap Ctrl+Win twice to dictate, Alt+Win for homework, Shift+Win to change your schedule; once to finish.", 0, H_HINT);
    child(w!("LISTBOX"), "", list | WS_GROUP.0, H_LIST);
    child(w!("EDIT"), "", edit, H_TEXT);
    child(w!("BUTTON"), "Copy", button, H_COPY);
    child(w!("BUTTON"), "Copy raw transcript", button, H_RAW);
    child(w!("BUTTON"), "Save fix", button, H_FIX);
    child(w!("STATIC"), "Edit the text above the way it should have come out, then Save fix: Local Flow learns from it.", 0, H_HINT2);
    child(w!("STATIC"), "Records your mic as \"You\" and your speakers as \"Computer\", then saves a transcript + AI summary.", 0, N_HINT);
    child(w!("BUTTON"), "Start notes", button | WS_GROUP.0, N_BTN);
    child(w!("STATIC"), "", 0, N_STATUS);
    child(w!("LISTBOX"), "", list, N_LIST);
    child(w!("BUTTON"), "Open", button, N_OPEN);
    child(w!("BUTTON"), "Open folder", button, N_FOLDER);
    for e in S.history.lock().unwrap().clone() { insert_history(&e); }
    refresh_notes();
    show_tab(TAB_H);
    layout();

    let pill = CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_LAYERED, w!("LocalFlowPill"), w!(""),
        WS_POPUP, 0, 0, 0, 0, None, None, inst, None).unwrap();
    let _ = SetLayeredWindowAttributes(pill, COLORREF(0), 237, LWA_ALPHA);
    let _ = DwmSetWindowAttribute(pill, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND as *const _ as _, 4);
    PILL.set(pill);

    tray(NIM_ADD, None);
    let _hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), inst, 0);
    audio::start_mic(|buf| {
        if S.recording.load(SeqCst) { S.chunks.lock().unwrap().extend_from_slice(buf); }
        if let Some(m) = S.notes_mic.lock().unwrap().as_mut() { m.extend_from_slice(buf); }
    });
    thread::spawn(|| match stt::load() {
        Ok(m) => { *S.model.lock().unwrap() = Some(m); S.ready.store(true, SeqCst); log("Speech model loaded."); }
        Err(e) => {
            log(&format!("Speech model failed to load: {e}"));
            S.failed.store(true, SeqCst);
            post(move || unsafe { MessageBoxW(MAIN.get(), &h(&format!("Speech model failed to load:\n{e}")), w!("Local Flow"), MB_ICONERROR); });
        }
    });
    thread::spawn(|| loop { homework::flush(show_homework); thread::sleep(Duration::from_secs(600)); }); // retry notes that failed
    SetTimer(main, 1, 100, None);
    if show { show_main(); }

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        if !IsDialogMessageW(main, &msg).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn show_main() {
    let _ = ShowWindow(MAIN.get(), SW_SHOW);
    let _ = ShowWindow(MAIN.get(), SW_RESTORE);
    let _ = SetForegroundWindow(MAIN.get());
}

unsafe fn show_tab(id: i32) {
    for (ids, on) in [(&HISTORY_IDS[..], id == TAB_H), (&NOTES_IDS[..], id == TAB_N)] {
        for &c in ids { let _ = ShowWindow(item(c), if on { SW_SHOW } else { SW_HIDE }); }
    }
    TAB.set(id);
    for t in [TAB_H, TAB_N] { let _ = InvalidateRect(item(t), None, true); }
}

/// Tab buttons: accent when selected, like the Python version's tabs.
unsafe fn tab_draw(d: &DRAWITEMSTRUCT) {
    let selected = d.CtlID as i32 == TAB.get();
    let brush = CreateSolidBrush(if selected { ACCENT } else { rgb(0x2e, 0x2e, 0x37) });
    FillRect(d.hDC, &d.rcItem, brush);
    let _ = DeleteObject(brush);
    SetBkMode(d.hDC, TRANSPARENT);
    SetTextColor(d.hDC, FG);
    let mut text: Vec<u16> = get_text(d.hwndItem).encode_utf16().collect();
    let mut rc = d.rcItem;
    DrawTextW(d.hDC, &mut text, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    if d.itemState.0 & ODS_FOCUS.0 != 0 { let mut f = d.rcItem; let _ = InflateRect(&mut f, -3, -3); let _ = DrawFocusRect(d.hDC, &f); }
}

unsafe fn layout() {
    let mut rc = RECT::default();
    let _ = GetClientRect(MAIN.get(), &mut rc);
    let (w, hgt) = (rc.right, rc.bottom);
    let s = |v| scale(v);
    let mv = |id, x, y, cw: i32, ch: i32| { let _ = MoveWindow(item(id), x, y, cw.max(0), ch.max(0), true); };
    let (p, bh, y0) = (s(10), s(30), s(52));
    let by = hgt - p - bh;
    mv(TAB_H, p, p, s(100), bh);
    mv(TAB_N, p + s(106), p, s(100), bh);
    // History
    let (ly, th) = (y0 + s(24), s(110));
    let lh = by - s(6) - th - s(6) - ly;
    mv(H_HINT, p, y0, w - 2 * p, s(20));
    mv(H_LIST, p, ly, w - 2 * p, lh);
    mv(H_TEXT, p, ly + lh + s(6), w - 2 * p, th);
    mv(H_COPY, p, by, s(70), bh);
    mv(H_RAW, p + s(76), by, s(160), bh);
    mv(H_FIX, p + s(242), by, s(90), bh);
    mv(H_HINT2, p + s(342), by - s(3), w - 2 * p - s(342), s(36));
    // Notes
    mv(N_HINT, p, y0, w - 2 * p, s(36));
    mv(N_BTN, p, y0 + s(40), s(110), bh);
    mv(N_STATUS, p + s(122), y0 + s(46), w - 2 * p - s(122), s(20));
    let nly = y0 + s(40) + bh + s(6);
    mv(N_LIST, p, nly, w - 2 * p, by - s(6) - nly);
    mv(N_OPEN, p, by, s(70), bh);
    mv(N_FOLDER, p + s(76), by, s(110), bh);
}

unsafe extern "system" fn main_proc(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    static TASKBAR_CREATED: LazyLock<u32> = LazyLock::new(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) });
    match msg {
        WM_SIZE => layout(),
        WM_CLOSE => { let _ = ShowWindow(hw, SW_HIDE); return LRESULT(0); } // closing hides to tray
        WM_TIMER if wp.0 == 1 => tick(),
        WM_TIMER if wp.0 == 2 => { let _ = KillTimer(hw, 2); set_text(H_FIX, "Save fix"); }
        WM_COMMAND => command((wp.0 & 0xffff) as i32, (wp.0 >> 16) as u32),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let dc = HDC(wp.0 as _);
            let id = GetDlgCtrlID(HWND(lp.0 as _));
            let field = msg != WM_CTLCOLORSTATIC;
            SetTextColor(dc, if HINTS.contains(&id) { HINT } else { FG });
            SetBkColor(dc, if field { FIELD } else { BG });
            let g = GDI.get();
            return LRESULT((if field { g.3 } else { g.2 }).0 as isize);
        }
        WM_DRAWITEM => { tab_draw(&*(lp.0 as *const DRAWITEMSTRUCT)); return LRESULT(1); }
        WM_TRAY => match (lp.0 & 0xffff) as u32 {
            WM_LBUTTONUP => show_main(),
            WM_RBUTTONUP => tray_menu(),
            _ => {}
        },
        m if m == *TASKBAR_CREATED => tray(NIM_ADD, None), // Explorer restarted: put the icon back
        _ => {}
    }
    DefWindowProcW(hw, msg, wp, lp)
}

unsafe fn command(id: i32, code: u32) {
    match (id, code) {
        (2, _) => { let _ = ShowWindow(MAIN.get(), SW_HIDE); } // Esc
        (TAB_H | TAB_N, _) => show_tab(id),
        (H_LIST, 1) => show_entry(), // LBN_SELCHANGE
        (H_COPY, _) => if let Some(e) = selected_entry() { copy(&e.text) },
        (H_RAW, _) => if let Some(e) = selected_entry() { copy(&e.raw) },
        (H_FIX, _) => save_fix(),
        (N_BTN, _) => toggle_notes(),
        (N_LIST, 2) | (N_OPEN, _) => open_note(), // LBN_DBLCLK
        (N_FOLDER, _) => open(&data_dir().join("notes")),
        _ => match id as usize {
            M_OPEN => show_main(),
            M_NOTES => toggle_notes(),
            M_COPY => if let Some(e) = S.history.lock().unwrap().last() { copy(&e.text) },
            M_STARTUP => set_startup(startup_value().as_deref() != Some(&startup_cmd())),
            M_QUIT => { tray(NIM_DELETE, None); std::process::exit(0); } // hook and audio threads need no graceful stop
            _ => {}
        },
    }
}

// ----- history -----

unsafe fn insert_history(e: &Entry) {
    let when = e.time.get(5..16).unwrap_or("").replace('T', "  ");
    let text: String = e.text.chars().take(90).map(|c| if c == '\n' { ' ' } else { c }).collect();
    let line: Vec<u16> = format!("{when}   {text}").encode_utf16().chain([0]).collect();
    send(item(H_LIST), LB_INSERTSTRING, 0, line.as_ptr() as isize);
}

unsafe fn selected_entry() -> Option<Entry> {
    let i = send(item(H_LIST), LB_GETCURSEL, 0, 0);
    let hist = S.history.lock().unwrap();
    (i >= 0).then(|| hist.get(hist.len().wrapping_sub(1 + i as usize)).cloned()).flatten()
}

unsafe fn show_entry() {
    if let Some(e) = selected_entry() { set_text(H_TEXT, &e.text.replace('\n', "\r\n")); }
}

unsafe fn save_fix() {
    let text = get_text(item(H_TEXT)).replace("\r\n", "\n").trim().to_string();
    if let Some(e) = selected_entry() {
        if !text.is_empty() && text != e.text {
            flow::save_fix(&e.raw, &text);
            set_text(H_FIX, "Saved ✓");
            SetTimer(MAIN.get(), 2, 1500, None);
        }
    }
}

// ----- notes list -----

unsafe fn refresh_notes() {
    let mut files: Vec<PathBuf> = fs::read_dir(data_dir().join("notes")).map(|d| d.filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "md")).collect()).unwrap_or_default();
    files.sort_by(|a, b| b.cmp(a));
    let list = item(N_LIST);
    send(list, LB_RESETCONTENT, 0, 0);
    for p in &files {
        let name: Vec<u16> = p.file_stem().unwrap().to_string_lossy().replace('_', "   ").encode_utf16().chain([0]).collect();
        send(list, LB_ADDSTRING, 0, name.as_ptr() as isize);
    }
    ui(|u| u.note_files = files);
}

unsafe fn open_note() {
    let i = send(item(N_LIST), LB_GETCURSEL, 0, 0);
    if let Some(p) = ui(|u| u.note_files.get(i as usize).cloned()).filter(|_| i >= 0) { open(&p); }
}

// ----- tray -----

unsafe fn tray(op: NOTIFY_ICON_MESSAGE, info: Option<&str>) {
    let mut d = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: MAIN.get(), uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP, uCallbackMessage: WM_TRAY, hIcon: GDI.get().4, ..Default::default() };
    let put = |dst: &mut [u16], s: &str| { let n = dst.len() - 1; for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(n)) { *d = c; } };
    put(&mut d.szTip, "Local Flow");
    if let Some(t) = info {
        d.uFlags |= NIF_INFO;
        put(&mut d.szInfo, t);
        put(&mut d.szInfoTitle, "Local Flow");
    }
    let _ = Shell_NotifyIconW(op, &d);
}

unsafe fn tray_menu() {
    let m = CreatePopupMenu().unwrap();
    let notes = ui(|u| u.notes.is_some());
    let _ = AppendMenuW(m, MF_STRING, M_OPEN, w!("Open Local Flow"));
    let _ = AppendMenuW(m, MF_STRING, M_NOTES, if notes { w!("Stop notes") } else { w!("Start notes") });
    let _ = AppendMenuW(m, MF_STRING, M_COPY, w!("Copy last dictation"));
    let on = startup_value().as_deref() == Some(&startup_cmd());
    let _ = AppendMenuW(m, MF_STRING | if on { MF_CHECKED } else { MF_UNCHECKED }, M_STARTUP, w!("Start with Windows"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(m, MF_STRING, M_QUIT, w!("Quit"));
    let _ = SetMenuDefaultItem(m, M_OPEN as u32, 0);
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(MAIN.get()); // otherwise the menu won't close when you click elsewhere
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, MAIN.get(), None);
    let _ = DestroyMenu(m);
    if cmd.0 != 0 { command(cmd.0, 0); }
}

// ----- pill: small status bar near the bottom of the screen -----

unsafe fn tick() {
    let work = std::mem::take(&mut *S.queue.lock().unwrap());
    for f in work { f(); }
    let notes_t0 = ui(|u| u.notes.as_ref().map(|n| n.t0));
    let state = if S.recording.load(SeqCst) {
        Some((match ui(|u| u.mode) {
            ALT_WIN => "●  Homework   ·   Alt+Win to finish",
            SHIFT_WIN => "●  Schedule change   ·   Shift+Win to finish",
            _ => "●  Listening   ·   Ctrl+Win to finish",
        }.to_string(), RED))
    } else if S.jobs.load(SeqCst) > 0 {
        Some(("Processing…".into(), GREY))
    } else if let Some((text, color, _)) = ui(|u| u.flash.clone().filter(|f| Instant::now() < f.2)) {
        Some((text, color))
    } else if let Some(t0) = notes_t0 {
        let secs = t0.elapsed().as_secs();
        Some((format!("●  Taking notes  {:02}:{:02}", secs / 60, secs % 60), ACCENT))
    } else if !S.ready.load(SeqCst) && !S.failed.load(SeqCst) {
        Some(("Loading speech model…".into(), GREY))
    } else { None };
    if ui(|u| u.pill == state) { return; }
    ui(|u| u.pill = state.clone());
    let pill = PILL.get();
    let Some((text, _)) = state else { let _ = ShowWindow(pill, SW_HIDE); return; };
    let dc = GetDC(pill);
    let old = SelectObject(dc, GDI.get().1);
    let mut size = SIZE::default();
    let wide: Vec<u16> = text.encode_utf16().collect();
    let _ = GetTextExtentPoint32W(dc, &wide, &mut size);
    SelectObject(dc, old);
    ReleaseDC(pill, dc);
    let (w, hgt) = (size.cx + scale(32), size.cy + scale(14));
    let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    let _ = SetWindowPos(pill, HWND_TOPMOST, (sw - w) / 2, sh - hgt - scale(70), w, hgt, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    let _ = InvalidateRect(pill, None, true);
}

unsafe extern "system" fn pill_proc(hw: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize), // never take focus, or the paste lands here
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hw, &mut ps);
            if let Some((text, color)) = ui(|u| u.pill.clone()) {
                let mut rc = RECT::default();
                let _ = GetClientRect(hw, &mut rc);
                let brush = CreateSolidBrush(color);
                FillRect(dc, &rc, brush);
                let _ = DeleteObject(brush);
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, rgb(255, 255, 255));
                let old = SelectObject(dc, GDI.get().1);
                let mut wide: Vec<u16> = text.encode_utf16().collect();
                DrawTextW(dc, &mut wide, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                SelectObject(dc, old);
            }
            let _ = EndPaint(hw, &ps);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hw, msg, wp, lp)
}

// ----- dictation -----

unsafe extern "system" fn kb_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if k.flags.0 & LLKHF_INJECTED.0 == 0 { // our own Ctrl+V paste isn't a tap
            tap_event(VIRTUAL_KEY(k.vkCode as u16), matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN));
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// Calls on_combo() each time Ctrl+Win, Alt+Win or Shift+Win is pressed together and then fully released.
unsafe fn tap_event(vk: VIRTUAL_KEY, down: bool) {
    // only the left Alt: the right one is AltGr on some layouts
    let bit = match vk { VK_LCONTROL | VK_RCONTROL | VK_CONTROL => CTRL, VK_LWIN | VK_RWIN => WIN, VK_LMENU => ALT,
        VK_LSHIFT | VK_RSHIFT | VK_SHIFT => SHIFT, _ => 0 };
    // a release is never seen if the lock screen took it; a stuck Alt or Shift would block the other combos
    let up = |b: u8, vk: VIRTUAL_KEY| if bit != b && GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000 == 0 { b } else { 0 };
    let stale = up(ALT, VK_LMENU) | up(SHIFT, VK_SHIFT);
    let (fired, combo) = ui(|u| {
        if down { u.keys.0 &= !stale; }
        let before = u.keys.1;
        let fired = tap(&mut u.keys, bit, down);
        (fired, if u.keys.1 != before { u.keys.1 } else { 0 })
    });
    if matches!(combo, ALT_WIN | SHIFT_WIN) { flow::mask_key(); } // otherwise letting go opens the Start menu or the window's menu bar
    if fired != 0 { on_combo(fired); }
}

/// One modifier event; returns the combo that was just completed, or 0.
fn tap((held, combo): &mut (u8, u8), bit: u8, down: bool) -> u8 {
    if bit == 0 { *combo = 0; return 0; } // Ctrl+Win+<other key> is a different shortcut, not a tap
    if down {
        *held |= bit;
        if matches!(*held, CTRL_WIN | ALT_WIN | SHIFT_WIN) { *combo = *held; } else if held.count_ones() > 2 { *combo = 0; }
        return 0;
    }
    *held &= !bit;
    if *held == 0 { std::mem::take(combo) } else { 0 }
}

/// Runs on the UI thread (the keyboard hook): keep it quick, heavy work goes to a thread.
unsafe fn on_combo(combo: u8) {
    let now = Instant::now();
    if S.recording.swap(false, SeqCst) { // any combo finishes
        audio::tone(&[880.0, 587.0]);
        let audio = std::mem::take(&mut *S.chunks.lock().unwrap());
        let (mode, ctx) = ui(|u| { u.last_tap = Some((now, combo)); (u.mode, u.ctx.take()) });
        if audio.len() < RATE * 3 / 10 { return; } // ignore accidental taps
        if mode == ALT_WIN { thread::spawn(move || process_homework(audio)); }
        else if mode == SHIFT_WIN { thread::spawn(move || process_schedule(audio)); }
        else if let Some(ctx) = ctx { thread::spawn(move || process(audio, ctx)); }
    } else if ui(|u| u.last_tap.is_some_and(|(t, c)| c == combo && now - t < DOUBLE_TAP)) && S.ready.load(SeqCst) {
        S.chunks.lock().unwrap().clear();
        let ctx = (combo == CTRL_WIN).then(|| {
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || { let _ = tx.send(context::grab()); }); // read the screen while you talk
            rx
        });
        ui(|u| { u.ctx = ctx; u.mode = combo; u.last_tap = None; }); // so the finishing tap can't count as half of a new double-tap
        S.recording.store(true, SeqCst);
        audio::tone(&[587.0, 880.0]);
    } else {
        ui(|u| u.last_tap = Some((now, combo)));
    }
}

/// Shows a message on the pill for a while.
fn flash(text: String, color: COLORREF, secs: u64) {
    post(move || ui(|u| u.flash = Some((text, color, Instant::now() + Duration::from_secs(secs)))));
}

fn show_homework(o: homework::Outcome) {
    match o {
        homework::Outcome::Saved(s) => flash(format!("✓  {s}"), ACCENT, 6),
        homework::Outcome::NotHomework => flash("No homework heard, nothing saved".into(), GREY, 5),
        homework::Outcome::Failed(_) => flash("Homework kept on this PC, will retry".into(), RED, 6),
    }
}

/// The words of a homework note or schedule change; None (and a message on the pill) if there are none.
fn heard(audio: &[f32]) -> Option<String> {
    let _job = Job::new();
    match transcribe(audio, &flow::words().join(", ")) {
        Ok(segs) => {
            let text = segs.into_iter().map(|(_, t)| t).collect::<Vec<_>>().join(" ").trim().to_string();
            if text.is_empty() { flash("Didn't hear anything".into(), GREY, 4); None } else { Some(text) }
        }
        Err(e) => { log(&format!("Voice note failed: {e}")); flash("Couldn't transcribe that".into(), RED, 5); None }
    }
}

fn process_schedule(audio: Vec<f32>) {
    let Some(text) = heard(&audio) else { return };
    flash("Changing schedule…".into(), GREY, 130);
    match schedule::change(&text) {
        schedule::Outcome::Changed(s) => flash(format!("✓  {s}"), ACCENT, 8),
        schedule::Outcome::NotChanged(s) => flash(s, GREY, 8),
        schedule::Outcome::Failed(e) => flash(e, RED, 10),
    }
}

fn process_homework(audio: Vec<f32>) {
    let Some(text) = heard(&audio) else { return };
    if let Err(e) = homework::add(&text) { log(&format!("Homework note not written ({e}): {text}")); return flash("Couldn't save the note".into(), RED, 6); }
    flash("Saving homework…".into(), GREY, 120);
    homework::flush(show_homework);
}

fn transcribe(audio: &[f32], prompt: &str) -> std::result::Result<Vec<(f32, String)>, String> {
    let model = S.model.lock().unwrap();
    stt::transcribe_segments(model.as_ref().ok_or("speech model not loaded")?, audio, prompt)
}

/// Last 2 dictations from the past 15 minutes: context for what you're saying now.
fn recent() -> Vec<String> {
    let cutoff = (Local::now() - chrono::Duration::minutes(15)).format("%Y-%m-%dT%H:%M:%S").to_string();
    let h = S.history.lock().unwrap();
    h[h.len().saturating_sub(2)..].iter().filter(|e| e.time >= cutoff).map(|e| e.text.clone()).collect()
}

fn process(audio: Vec<f32>, ctx: mpsc::Receiver<Ctx>) {
    let _job = Job::new();
    let ctx = ctx.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
    let recent = recent();
    let raw = match transcribe(&audio, &flow::whisper_prompt(&recent, &ctx)) {
        Ok(segs) => segs.into_iter().map(|(_, t)| t).collect::<Vec<_>>().join(" "),
        Err(e) => return log(&format!("Dictation failed: {e}")),
    };
    let text = flow::clean(&raw, &recent, &ctx);
    if !text.is_empty() {
        let e = add_history(&raw, &text); // saved before pasting, so a failed paste loses nothing
        let shown = e.clone();
        post(move || unsafe { S.history.lock().unwrap().push(shown.clone()); insert_history(&shown); });
        flow::paste(&text);
    }
}

// ----- notes -----

unsafe fn toggle_notes() {
    match ui(|u| u.notes.take()) {
        None => {
            if !S.ready.load(SeqCst) { return; }
            *S.notes_mic.lock().unwrap() = Some(Vec::new());
            let (stop, spk, t0) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())), Instant::now());
            let thread = thread::spawn({ let (stop, spk) = (stop.clone(), spk.clone()); move || audio::record_speaker(stop, spk, t0) });
            ui(|u| u.notes = Some(Notes { started: Local::now(), t0, stop, spk, thread }));
            audio::tone(&[523.0, 659.0, 784.0]);
            set_text(N_BTN, "Stop notes");
            set_text(N_STATUS, "Recording…");
        }
        Some(n) => {
            audio::tone(&[784.0, 659.0, 523.0]);
            set_text(N_BTN, "Start notes");
            set_text(N_STATUS, "Transcribing and summarising…");
            let mic = S.notes_mic.lock().unwrap().take().unwrap_or_default();
            n.stop.store(true, SeqCst);
            thread::spawn(move || {
                let _job = Job::new();
                let _ = n.thread.join();
                let spk = std::mem::take(&mut *n.spk.lock().unwrap());
                match build_notes(&mic, &spk, n.started) {
                    Ok(path) => {
                        let name = path.file_name().unwrap().to_string_lossy().into_owned();
                        post(move || unsafe {
                            refresh_notes();
                            set_text(N_STATUS, &format!("Saved {name}"));
                            tray(NIM_MODIFY, Some(&format!("Notes saved: {name}")));
                        });
                    }
                    Err(e) => {
                        log(&format!("Notes failed: {e}"));
                        post(move || unsafe { set_text(N_STATUS, &format!("Failed, audio kept in notes folder ({e})")) });
                    }
                }
            });
        }
    }
}

/// Transcribe both sides, merge by time, add an AI summary, save markdown. Returns the path.
fn build_notes(mic: &[f32], spk: &[f32], started: DateTime<Local>) -> std::result::Result<PathBuf, String> {
    let dir = data_dir().join("notes");
    let stamp = started.format("%Y-%m-%d_%H%M%S").to_string();
    let wavs = [dir.join(format!("{stamp}_you.wav")), dir.join(format!("{stamp}_computer.wav"))];
    for (p, a) in wavs.iter().zip([mic, spk]) { // keep the audio until the transcript is safely written
        audio::write_wav(p, a).map_err(|e| e.to_string())?;
    }
    let mut lines = Vec::new();
    for (who, a) in [("You", mic), ("Computer", spk)] {
        if a.len() > RATE / 2 { lines.extend(transcribe(a, "")?.into_iter().map(|(s, t)| (s, who, t))); }
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)).then(a.2.cmp(&b.2)));
    let transcript = lines.iter().map(|(s, who, t)| format!("`{:02}:{:02}` **{who}:** {t}", *s as u32 / 60, *s as u32 % 60))
        .collect::<Vec<_>>().join("\n\n");
    let summary = if transcript.is_empty() { None } else { flow::ask(SUMMARY_PROMPT, &transcript, 90) };
    let path = dir.join(format!("{stamp}.md"));
    fs::write(&path, format!("# Notes {}\n\n## Summary\n\n{}\n\n## Transcript\n\n{}\n", started.format("%Y-%m-%d %H:%M"),
        summary.unwrap_or_else(|| "_No summary (nothing heard, or Claude unavailable)._".into()),
        if transcript.is_empty() { "_Nothing heard._".into() } else { transcript })).map_err(|e| e.to_string())?;
    for p in &wavs { let _ = fs::remove_file(p); }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        let run = |events: &[(u8, bool)]| { let mut k = (0, 0); events.iter().map(|&(b, d)| tap(&mut k, b, d)).filter(|&c| c != 0).collect::<Vec<_>>() };
        assert_eq!(run(&[(CTRL, true), (WIN, true), (WIN, false), (CTRL, false)]), [CTRL_WIN]);
        assert_eq!(run(&[(WIN, true), (ALT, true), (WIN, false), (ALT, false)]), [ALT_WIN]);
        assert_eq!(run(&[(SHIFT, true), (WIN, true), (SHIFT, false), (WIN, false)]), [SHIFT_WIN]);
        assert!(run(&[(WIN, true), (SHIFT, true), (0, true), (0, false), (SHIFT, false), (WIN, false)]).is_empty()); // Win+Shift+S
        assert!(run(&[(ALT, true), (WIN, true), (0, true), (0, false), (WIN, false), (ALT, false)]).is_empty()); // Alt+Win+key
        assert!(run(&[(CTRL, true), (ALT, true), (WIN, true), (WIN, false), (ALT, false), (CTRL, false)]).is_empty());
        assert!(run(&[(ALT, true), (ALT, false), (WIN, true), (WIN, false)]).is_empty());
    }
}
