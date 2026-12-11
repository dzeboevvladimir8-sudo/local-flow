"""Local Flow desktop app: tray icon, listening pill + sounds, dictation history, note-taker.
Dictation: tap Ctrl+Win twice to start, once to finish. Notes: start/stop from the tray or window."""
import ctypes, datetime, json, os, queue, sys, threading, time, wave, winreg
from pathlib import Path

HERE = Path(__file__).resolve().parent
DATA = HERE / "data"
NOTES = DATA / "notes"
HISTORY = DATA / "history.jsonl"
ICON = DATA / "icon.ico"
NOTES.mkdir(parents=True, exist_ok=True)
if sys.stdout is None:  # pythonw has no console: keep prints in a log instead of crashing
    sys.stdout = sys.stderr = open(DATA / "log.txt", "a", encoding="utf-8", buffering=1)
# own taskbar identity, so Windows shows our window icon instead of grouping us under pythonw's Python logo
ctypes.windll.shell32.SetCurrentProcessExplicitAppUserModelID("LocalFlow.App")

import context, flow  # flow also puts the CUDA DLLs on PATH
import keyboard, numpy as np, pyperclip, pystray, soundcard as sc, sounddevice as sd, tkinter as tk
from tkinter import ttk
from PIL import Image, ImageDraw

RATE = flow.RATE
BG, FG, ACCENT = "#18181d", "#ececf1", "#7c5cff"
SUMMARY_PROMPT = """Summarise this transcript of a session between "You" (the user's microphone) and
"Computer" (audio the computer played: an AI assistant, a call, a video). Markdown only:
a 2-3 sentence overview, then "### Key points" bullets, then "### To-dos" bullets (or "None").
Use only what is in the transcript."""
RUN_KEY = r"Software\Microsoft\Windows\CurrentVersion\Run"
STARTUP_CMD = f'"{Path(sys.executable).with_name("pythonw.exe")}" "{HERE / "app.py"}" --hidden'


# ---------- small helpers ----------

class Context:
    """Screen context read in the background; get() waits briefly for it, then gives up."""
    def __init__(self):
        self.value = {}
        self.thread = threading.Thread(target=lambda: setattr(self, "value", context.grab()), daemon=True)
        self.thread.start()

    def get(self):
        self.thread.join(timeout=3)
        return self.value

def make_icon():
    img = Image.new("RGBA", (64, 64), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle((2, 2, 62, 62), 14, fill=ACCENT)
    for i, h in enumerate((14, 30, 42, 30, 14)):  # sound-wave bars
        x = 9 + i * 10
        d.rounded_rectangle((x, 32 - h // 2, x + 6, 32 + h // 2), 3, fill="white")
    return img


def tone(freqs, vol=0.12):
    t = np.arange(int(RATE * 0.06)) / RATE
    w = np.concatenate([np.sin(2 * np.pi * f * t) * np.hanning(len(t)) for f in freqs]) * vol
    sd.play(w.astype(np.float32), RATE)


def add_history(raw, text):
    entry = {"time": datetime.datetime.now().isoformat(timespec="seconds"), "text": text, "raw": raw}
    with HISTORY.open("a", encoding="utf-8") as f:
        f.write(json.dumps(entry, ensure_ascii=False) + "\n")
    return entry


def load_history():
    if not HISTORY.exists():
        return []
    return [json.loads(l) for l in HISTORY.read_text(encoding="utf-8").splitlines() if l.strip()]


def write_wav(path, audio):
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(RATE)
        w.writeframes((np.clip(audio, -1, 1) * 32767).astype(np.int16).tobytes())


def build_notes(transcribe, mic, spk, started):
    """Transcribe both sides, merge by time, add an AI summary, save markdown. Returns the path."""
    stamp = started.strftime("%Y-%m-%d_%H%M%S")
    wavs = [NOTES / f"{stamp}_{who}.wav" for who in ("you", "computer")]
    for p, a in zip(wavs, (mic, spk)):  # keep the audio until the transcript is safely written
        write_wav(p, a)
    lines = []
    for who, audio in (("You", mic), ("Computer", spk)):
        if len(audio) > RATE // 2:
            lines += [(s, who, t) for s, t in transcribe(audio)]
    lines.sort()
    transcript = "\n\n".join(f"`{int(s // 60):02d}:{int(s % 60):02d}` **{who}:** {t}" for s, who, t in lines)
    summary = flow.ask(SUMMARY_PROMPT, transcript, timeout=90) if transcript else None
    path = NOTES / f"{stamp}.md"
    path.write_text(f"# Notes {started:%Y-%m-%d %H:%M}\n\n## Summary\n\n"
                    f"{summary or '_No summary (nothing heard, or OpenRouter unavailable)._'}\n\n"
                    f"## Transcript\n\n{transcript or '_Nothing heard._'}\n", encoding="utf-8")
    for p in wavs:
        p.unlink()
    return path


def startup_enabled():
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY) as k:
            return winreg.QueryValueEx(k, "LocalFlow")[0] == STARTUP_CMD
    except OSError:
        return False


def set_startup(on):
    with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN_KEY, 0, winreg.KEY_SET_VALUE) as k:
        if on:
            winreg.SetValueEx(k, "LocalFlow", 0, winreg.REG_SZ, STARTUP_CMD)
        else:
            try:
                winreg.DeleteValue(k, "LocalFlow")
            except OSError:
                pass


# ---------- note-taker ----------

class NoteSession:
    """Mic chunks are fed in by the app's shared mic stream; speaker audio is captured here."""

    def __init__(self):
        self.started = datetime.datetime.now()
        self.t0 = time.time()
        self.mic, self.spk = [], []
        self.stopping = threading.Event()
        self.thread = threading.Thread(target=self._loopback, daemon=True)
        self.thread.start()

    def _loopback(self):
        ctypes.windll.ole32.CoInitializeEx(None, 0)  # soundcard needs COM on this thread
        try:
            speaker = sc.get_microphone(id=str(sc.default_speaker().name), include_loopback=True)
            # shortcut: assumes loopback delivers audio in real time (it does on WASAPI, even in
            # silence); if You/Computer lines drift out of order, timestamp each chunk instead.
            with speaker.recorder(samplerate=RATE, channels=1) as r:
                while not self.stopping.is_set():
                    self.spk.append(r.record(numframes=RATE // 4)[:, 0].astype(np.float32))
        except Exception as e:
            print(f"Speaker capture failed ({e}); notes will only have your mic.")

    def stop(self):
        self.stopping.set()
        self.thread.join(timeout=2)
        cat = lambda c: np.concatenate(c).flatten() if c else np.zeros(0, np.float32)
        return cat(self.mic), cat(self.spk)


# ---------- the app ----------

class App:
    def __init__(self):
        self.q = queue.Queue()  # work for the Tk thread, posted from hook/audio/tray threads
        self.model, self.model_lock = None, threading.Lock()
        self.recording = threading.Event()
        self.chunks, self.last_tap = [], 0.0
        self.jobs = set()  # running transcriptions; set add/discard are thread-safe, a += counter is not
        self.notes = None
        self.history = load_history()

        self.root = tk.Tk()
        self.root.title("Local Flow")
        self.root.geometry("720x500")
        self.root.configure(bg=BG)
        if not ICON.exists():
            make_icon().save(ICON, sizes=[(16, 16), (32, 32), (48, 48), (64, 64)])
        self.root.iconbitmap(str(ICON))
        self.root.protocol("WM_DELETE_WINDOW", self.root.withdraw)  # closing hides to tray
        self._build_window()
        self._build_pill()
        self._build_tray()

        threading.Thread(target=self._load_model, daemon=True).start()
        keyboard.hook(flow.tap_detector(self.on_combo))
        self.mic_stream = sd.InputStream(samplerate=RATE, channels=1, dtype="float32", callback=self.on_audio)
        self.mic_stream.start()
        self.root.after(100, self.tick)

    # ----- window -----
    def _build_window(self):
        s = ttk.Style(self.root)
        s.theme_use("clam")
        s.configure(".", background=BG, foreground=FG, fieldbackground="#24242b", font=("Segoe UI", 10))
        s.configure("TNotebook", background=BG, borderwidth=0)
        s.configure("TNotebook.Tab", background="#24242b", foreground=FG, padding=(16, 6))
        s.map("TNotebook.Tab", background=[("selected", ACCENT)])
        s.configure("TButton", background="#2e2e37", foreground=FG, borderwidth=0, padding=(12, 6))
        s.map("TButton", background=[("active", ACCENT)])
        s.configure("Hint.TLabel", foreground="#9a9aa6")

        tabs = ttk.Notebook(self.root)
        tabs.pack(fill="both", expand=True, padx=10, pady=10)
        lb = dict(bg="#24242b", fg=FG, selectbackground=ACCENT, borderwidth=0, highlightthickness=0,
                  font=("Segoe UI", 10), activestyle="none")

        # History tab
        h = ttk.Frame(tabs, padding=10)
        tabs.add(h, text="History")
        ttk.Label(h, text="Tap Ctrl+Win twice to dictate, once to finish. Newest first.",
                  style="Hint.TLabel").pack(anchor="w")
        self.hist_list = tk.Listbox(h, height=10, **lb)
        self.hist_list.pack(fill="both", expand=True, pady=6)
        self.hist_list.bind("<<ListboxSelect>>", lambda _: self._show_entry())
        self.hist_text = tk.Text(h, height=6, wrap="word", bg="#24242b", fg=FG, borderwidth=0,
                                 insertbackground=FG, font=("Segoe UI", 10), padx=8, pady=6)
        self.hist_text.pack(fill="x")
        hb = ttk.Frame(h)
        hb.pack(fill="x", pady=(6, 0))
        ttk.Button(hb, text="Copy", command=self.copy_selected).pack(side="left")
        ttk.Button(hb, text="Copy raw transcript", command=lambda: self.copy_selected("raw")).pack(side="left", padx=6)
        self.fix_btn = ttk.Button(hb, text="Save fix", command=self.save_fix)
        self.fix_btn.pack(side="left")
        ttk.Label(hb, text="Edit the text above the way it should have come out, then Save fix: "
                           "Local Flow learns from it.", style="Hint.TLabel").pack(side="left", padx=10)
        for e in self.history:
            self._insert_history(e)

        # Notes tab
        n = ttk.Frame(tabs, padding=10)
        tabs.add(n, text="Notes")
        ttk.Label(n, text="Records your mic as \"You\" and your speakers as \"Computer\", then saves a "
                          "transcript + AI summary.", style="Hint.TLabel", wraplength=660).pack(anchor="w")
        nb = ttk.Frame(n)
        nb.pack(fill="x", pady=6)
        self.notes_btn = ttk.Button(nb, text="Start notes", command=self.toggle_notes)
        self.notes_btn.pack(side="left")
        self.notes_status = ttk.Label(nb, text="", style="Hint.TLabel")
        self.notes_status.pack(side="left", padx=10)
        self.notes_list = tk.Listbox(n, **lb)
        self.notes_list.pack(fill="both", expand=True)
        self.notes_list.bind("<Double-Button-1>", lambda _: self.open_note())
        nb2 = ttk.Frame(n)
        nb2.pack(fill="x", pady=(6, 0))
        ttk.Button(nb2, text="Open", command=self.open_note).pack(side="left")
        ttk.Button(nb2, text="Open folder", command=lambda: os.startfile(NOTES)).pack(side="left", padx=6)
        self._refresh_notes()

    def _insert_history(self, e):
        self.hist_list.insert(0, f"{e['time'][5:16].replace('T', '  ')}   {e['text'][:90]}")

    def _selected_entry(self):
        sel = self.hist_list.curselection()
        return self.history[len(self.history) - 1 - sel[0]] if sel else None

    def _show_entry(self):
        e = self._selected_entry()
        if e:
            self.hist_text.delete("1.0", "end")
            self.hist_text.insert("1.0", e["text"])

    def copy_selected(self, field="text"):
        e = self._selected_entry()
        if e:
            pyperclip.copy(e[field])

    def save_fix(self):
        e, text = self._selected_entry(), self.hist_text.get("1.0", "end").strip()
        if e and text and text != e["text"]:
            flow.save_fix(e["raw"], text)
            self.fix_btn.config(text="Saved ✓")
            self.root.after(1500, lambda: self.fix_btn.config(text="Save fix"))

    def copy_last(self):
        if self.history:
            pyperclip.copy(self.history[-1]["text"])

    def _refresh_notes(self):
        self.note_files = sorted(NOTES.glob("*.md"), reverse=True)
        self.notes_list.delete(0, "end")
        for p in self.note_files:
            self.notes_list.insert("end", p.stem.replace("_", "   "))

    def open_note(self):
        sel = self.notes_list.curselection()
        if sel:
            os.startfile(self.note_files[sel[0]])

    def show(self):
        self.root.deiconify()
        self.root.lift()
        self.root.focus_force()

    # ----- pill: small status bar near the bottom of the screen -----
    def _build_pill(self):
        p = self.pill = tk.Toplevel(self.root)
        p.overrideredirect(True)
        p.attributes("-topmost", True, "-alpha", 0.93)
        self.pill_label = tk.Label(p, font=("Segoe UI", 10, "bold"), fg="white", padx=16, pady=7)
        self.pill_label.pack()
        p.update_idletasks()
        # never take focus, or the paste would land in the pill instead of your app
        u32 = ctypes.windll.user32
        hwnd = u32.GetParent(p.winfo_id())
        u32.SetWindowLongW(hwnd, -20, u32.GetWindowLongW(hwnd, -20) | 0x08000000 | 0x80)  # NOACTIVATE|TOOLWINDOW
        self.pill_state = None
        self._hide_pill()

    def _hide_pill(self):
        self.pill.geometry("+-3000+-3000")  # moved off-screen rather than withdrawn: re-showing can steal focus

    def _update_pill(self):
        if self.recording.is_set():
            state = ("●  Listening   ·   Ctrl+Win to finish", "#d6403a")
        elif self.jobs:
            state = ("Processing…", "#3b3b47")
        elif self.notes:
            secs = int(time.time() - self.notes.t0)
            state = (f"●  Taking notes  {secs // 60:02d}:{secs % 60:02d}", ACCENT)
        elif self.model is None:
            state = ("Loading speech model…", "#3b3b47")
        else:
            state = None
        if state == self.pill_state:
            return
        self.pill_state = state
        if state is None:
            return self._hide_pill()
        self.pill_label.configure(text=state[0], bg=state[1])
        self.pill.configure(bg=state[1])
        self.pill.update_idletasks()
        w, h = self.pill.winfo_reqwidth(), self.pill.winfo_reqheight()
        self.pill.geometry(f"+{(self.pill.winfo_screenwidth() - w) // 2}+{self.pill.winfo_screenheight() - h - 70}")

    # ----- tray -----
    def _build_tray(self):
        post = lambda fn: (lambda: self.q.put(fn))
        self.tray = pystray.Icon("LocalFlow", make_icon(), "Local Flow", pystray.Menu(
            pystray.MenuItem("Open Local Flow", post(self.show), default=True),
            pystray.MenuItem(lambda _: "Stop notes" if self.notes else "Start notes", post(self.toggle_notes)),
            pystray.MenuItem("Copy last dictation", post(self.copy_last)),
            pystray.MenuItem("Start with Windows", post(lambda: set_startup(not startup_enabled())),
                             checked=lambda _: startup_enabled()),
            pystray.MenuItem("Quit", post(self.quit))))
        self.tray.run_detached()

    # ----- the loop on the Tk thread -----
    def tick(self):
        while not self.q.empty():
            self.q.get_nowait()()
        self._update_pill()
        self.root.after(100, self.tick)

    def quit(self):
        self.tray.stop()
        os._exit(0)  # keyboard hook and audio threads don't need a graceful shutdown

    # ----- dictation -----
    def _load_model(self):
        self.model = flow.load_whisper()
        print("Speech model loaded.")

    def on_audio(self, data, *_):
        if self.recording.is_set():
            self.chunks.append(data.copy())
        if self.notes:
            self.notes.mic.append(data[:, 0].copy())

    def on_combo(self):  # runs on the keyboard hook thread
        now = time.time()
        if self.recording.is_set():
            self.recording.clear()
            tone((880, 587))
            audio = np.concatenate(self.chunks).flatten() if self.chunks else np.zeros(0, np.float32)
            if len(audio) >= RATE * 0.3:  # ignore accidental taps
                threading.Thread(target=self.process, args=(audio, self.ctx), daemon=True).start()
        elif now - self.last_tap < flow.DOUBLE_TAP and self.model is not None:
            self.chunks = []
            self.ctx = Context()  # read the screen while you talk, off the hook thread
            self.recording.set()
            tone((587, 880))
            now = 0.0  # so the finishing tap can't count as half of a new double-tap
        self.last_tap = now

    def transcribe(self, audio, prompt=None):
        with self.model_lock:  # dictation and notes share one GPU model
            return flow.transcribe_segments(self.model, audio, prompt)

    def recent(self, minutes=15):
        """Last 2 dictations from the past few minutes: context for what you're saying now."""
        cutoff = (datetime.datetime.now() - datetime.timedelta(minutes=minutes)).isoformat(timespec="seconds")
        return [e["text"] for e in self.history[-2:] if e["time"] >= cutoff]

    def process(self, audio, ctx):
        job = object(); self.jobs.add(job)
        try:
            ctx, recent = ctx.get(), self.recent()
            raw = " ".join(t for _, t in self.transcribe(audio, flow.whisper_prompt(recent, ctx)))
            text = flow.clean(raw, recent, ctx)
            if text:
                entry = add_history(raw, text)  # saved before pasting, so a failed paste loses nothing
                self.q.put(lambda: (self.history.append(entry), self._insert_history(entry)))
                flow.paste(text)
        except Exception as e:
            print(f"Dictation failed: {e}")
        finally:
            self.jobs.discard(job)

    # ----- notes -----
    def toggle_notes(self):
        if self.notes is None:
            if self.model is None:
                return
            self.notes = NoteSession()
            tone((523, 659, 784))
            self.notes_btn.configure(text="Stop notes")
            self.notes_status.configure(text="Recording…")
            return
        session, self.notes = self.notes, None
        tone((784, 659, 523))
        self.notes_btn.configure(text="Start notes")
        self.notes_status.configure(text="Transcribing and summarising…")
        mic, spk = session.stop()

        def work():
            job = object(); self.jobs.add(job)
            try:
                path = build_notes(self.transcribe, mic, spk, session.started)
                self.q.put(lambda: (self._refresh_notes(), self.notes_status.configure(text=f"Saved {path.name}")))
                try:
                    self.tray.notify(f"Notes saved: {path.name}", "Local Flow")
                except Exception:
                    pass  # the toast is optional; the note is already saved
            except Exception as e:
                print(f"Notes failed: {e}")
                self.q.put(lambda: self.notes_status.configure(text=f"Failed, audio kept in notes folder ({e})"))
            finally:
                self.jobs.discard(job)
        threading.Thread(target=work, daemon=True).start()


def main():
    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    mutex = k32.CreateMutexW(None, False, "LocalFlowSingleInstance")
    if ctypes.get_last_error() == 183:  # already running: two keyboard hooks would paste twice
        return
    app = App()
    if "--hidden" not in sys.argv:
        app.show()
    app.root.mainloop()
    del mutex


if __name__ == "__main__":
    main()
